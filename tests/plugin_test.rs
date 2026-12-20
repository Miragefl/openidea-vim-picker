//! 集成测试：用 SDK 的 MockHost 驱动 VimPicker（覆盖派发包验收 1–13）。
//!
//! grep 数据经 `MockHost::on_search` 注入；files 候选来自 `add_file`（mock
//! 对 `find_files("**/*")` 做真实 glob 匹配）；断言用 `view_messages()` /
//! `revealed_views()` / `opened_locations()` / `storage()` 快照。
//!
//! 整个文件只在 host 目标编译：MockHost 不是 wasm API，wasm32 下
//! `clippy --all-targets` 会把本文件当空 crate 跳过。
#![cfg(not(target_arch = "wasm32"))]

use std::cell::RefCell;
use std::rc::Rc;

use openidea_plugin::mock::MockHost;
use openidea_plugin::views::{ViewEvent, Viewport, Views};
use openidea_plugin::{Error, Location, LogLevel, Plugin, Position, Range, TextMatch, TextQuery, TextSearch};
use openidea_vim_picker::proto::{Inbound, Item, Mode, Outbound, PreviewHl, Scope};
use openidea_vim_picker::settings::{CaseMode, Settings};
use openidea_vim_picker::VimPicker;

/// 构造一条 TextMatch：绝对路径固定挂在 mock 默认根 `/project` 下。
/// - `path`: 项目相对路径
/// - `line`: 0-based 行号
/// - `col`: 0-based UTF-16 列（匹配起点）
/// - `text`: 命中行文本
fn m(path: &str, line: u32, col: u32, text: &str) -> TextMatch {
    TextMatch {
        location: Location {
            path: format!("/project/{path}"),
            range: Range::new(Position::new(line, col), Position::new(line, col + 3)),
        },
        line: text.into(),
    }
}

/// 记录每次 on_search 的 (pattern, case_sensitive)。
type SearchCalls = Rc<RefCell<Vec<(String, bool)>>>;

/// 注册一个记录调用并返回固定结果的 on_search。
/// - `mock`: mock 宿主
/// - `calls`: 记录桶
/// - `matches`: 固定返回的命中（(相对路径, 行, 列, 行文本)）
/// - `limit_hit`: 固定返回的 limit_hit
fn on_search_fixture(
    mock: &MockHost,
    calls: &SearchCalls,
    matches: Vec<(&str, u32, u32, &str)>,
    limit_hit: bool,
) {
    let bucket = calls.clone();
    let matches: Vec<TextMatch> = matches.into_iter().map(|(p, l, c, t)| m(p, l, c, t)).collect();
    mock.on_search(move |_q: &TextQuery, _limit| {
        bucket.borrow_mut().push((_q.pattern.clone(), _q.case_sensitive));
        Ok(TextSearch { matches: matches.clone(), limit_hit })
    });
}

/// 以插件身份发一条页面消息。
fn send(plugin: &mut VimPicker, mock: &MockHost, json: &str) {
    plugin.handle("picker", ViewEvent::Message(json.to_string()), &mock.invocation()).unwrap();
}

/// run_command 建会话并模拟页面 ready。
fn open_with(plugin: &mut VimPicker, mock: &MockHost, command: &str) {
    plugin.run_command(command, &mock.invocation(), None).unwrap();
    send(plugin, mock, r#"{"t":"ready"}"#);
}

/// 弹窗收到的出站消息（按发送顺序，JSON 已解码）。
fn picker_msgs(mock: &MockHost) -> Vec<Outbound> {
    mock.view_messages()
        .iter()
        .filter(|(v, _)| v == "picker")
        .map(|(_, msg)| serde_json::from_str::<Outbound>(msg).unwrap())
        .collect()
}

/// 取最后一条 results（seq, items, more）。
fn last_results(mock: &MockHost) -> (u64, Vec<Item>, bool) {
    let msgs = picker_msgs(mock);
    let Some(Outbound::Results { seq, items, more, .. }) =
        msgs.iter().rev().find(|m| matches!(m, Outbound::Results { .. }))
    else {
        panic!("没有 results 消息，实际 {msgs:?}");
    };
    (*seq, items.clone(), *more)
}

/// 取最后一条 preview（id, line, first, lines, hl, big）。
fn last_preview(
    mock: &MockHost,
) -> (String, u32, u32, Vec<String>, Vec<PreviewHl>, bool) {
    let msgs = picker_msgs(mock);
    let Some(Outbound::Preview { id, line, first, lines, hl, big, .. }) =
        msgs.iter().rev().find(|m| matches!(m, Outbound::Preview { .. }))
    else {
        panic!("没有 preview 消息，实际 {msgs:?}");
    };
    (id.clone(), *line, *first, lines.clone(), hl.clone(), *big)
}

/// 空搜索记录桶。
fn calls() -> SearchCalls {
    Rc::new(RefCell::new(Vec::new()))
}

// ---- 验收 1：设置默认值 / 覆盖 / 越界钳制 ----

#[test]
fn settings_defaults_and_overrides() {
    let _mock = MockHost::install();
    let s = Settings::load();
    assert!(!s.show_hidden, "showHidden 默认 false");
    assert_eq!(s.case_mode, CaseMode::Smart, "caseMode 默认 smart");
    assert_eq!(s.max_results, 200, "maxResults 默认 200");
    assert!(!s.exclude.is_match("dist/a.js"), "filesExclude 默认空");

    let mock = MockHost::install();
    mock.set_setting("showHidden", "true");
    mock.set_setting("caseMode", "\"sensitive\"");
    mock.set_setting("maxResults", "1000");
    mock.set_setting("filesExclude", "[\"dist/**\"]");
    let s = Settings::load();
    assert!(s.show_hidden);
    assert_eq!(s.case_mode, CaseMode::Sensitive);
    assert_eq!(s.max_results, 1000);
    assert!(s.exclude.is_match("dist/a.js"));
    assert!(!s.exclude.is_match("src/a.js"), "literal_separator：* 不跨目录段");
}

#[test]
fn settings_clamps_max_results_to_schema_range() {
    let mock = MockHost::install();
    mock.set_setting("maxResults", "10");
    assert_eq!(Settings::load().max_results, 50, "低于 50 钳到 50");
    mock.set_setting("maxResults", "99999");
    assert_eq!(Settings::load().max_results, 2000, "高于 2000 钳到 2000");
}

// ---- 验收 2：caseMode → case_sensitive ----

#[test]
fn case_mode_resolves_case_sensitive() {
    // (设置, 查询, 期望 case_sensitive)：smart 全小写不敏感、smart 含大写敏感、
    // sensitive 总敏感、insensitive 总不敏感
    let cases =
        [("smart", "foo", false), ("smart", "Foo", true), ("sensitive", "foo", true), ("insensitive", "FOO", false)];
    for (setting, q, expected) in cases {
        let mock = MockHost::install();
        mock.set_setting("caseMode", &format!("\"{setting}\""));
        let calls = calls();
        on_search_fixture(&mock, &calls, vec![("a.rs", 0, 0, "foo")], false);
        let mut plugin = VimPicker::default();
        open_with(&mut plugin, &mock, "grep");
        send(&mut plugin, &mock, &format!(r#"{{"t":"query","q":"{q}","seq":1}}"#));
        assert_eq!(
            calls.borrow().last().map(|(_, cs)| *cs),
            Some(expected),
            "caseMode={setting} q={q} 应得 case_sensitive={expected}"
        );
    }
}

// ---- 验收 3：非法正则 → error 且不调宿主 ----

#[test]
fn invalid_regex_errors_without_host_call() {
    let mock = MockHost::install();
    let calls = calls();
    on_search_fixture(&mock, &calls, vec![], false);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"(","seq":1}"#);
    assert!(calls.borrow().is_empty(), "正则错误不得调宿主，实际 {:?}", calls.borrow());
    let msgs = picker_msgs(&mock);
    let Some(msg) = msgs.iter().rev().find_map(|m| match m {
        Outbound::Error { msg } => Some(msg.clone()),
        _ => None,
    }) else {
        panic!("应发 error，实际 {msgs:?}");
    };
    assert!(msg.contains("正则错误"), "错误应说明正则问题，实际 {msg:?}");
}

// ---- 验收 4：grep 过滤（allowlist / dotfile / filesExclude）----

#[test]
fn grep_filters_allowlist_hidden_and_exclude() {
    let mock = MockHost::install();
    // find_files 候选 = allowed/a.rs + .env + dist/a.js：ghost/b.rs 不在其中（allowlist 过滤）
    mock.add_file("allowed/a.rs", "foo\n");
    mock.add_file(".env", "foo\n");
    mock.add_file("dist/a.js", "foo\n");
    mock.set_setting("filesExclude", "[\"dist/**\"]");
    let calls = calls();
    on_search_fixture(
        &mock,
        &calls,
        vec![
            ("allowed/a.rs", 0, 0, "foo"),
            ("ghost/b.rs", 0, 0, "foo"),
            (".env", 0, 0, "foo"),
            ("dist/a.js", 0, 0, "foo"),
        ],
        false,
    );
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"foo","seq":1}"#);
    let (_, items, more) = last_results(&mock);
    let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
    assert_eq!(paths, vec!["allowed/a.rs"], "只保留 allowlist 内的非隐藏、未排除命中");
    assert!(!more);

    // <C-g> 开隐藏：重过滤缓存、不调宿主、按原 seq 重发
    let msgs_before = mock.view_messages().len();
    send(&mut plugin, &mock, r#"{"t":"hidden","on":true}"#);
    assert_eq!(calls.borrow().len(), 1, "hidden 切换不得再调宿主");
    let (seq, items, _) = last_results(&mock);
    assert_eq!(seq, 1, "hidden 重发按原 seq");
    let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
    assert_eq!(paths, vec!["allowed/a.rs", ".env"], "开隐藏后保留 .env，其余过滤不变");
    assert_eq!(
        picker_msgs(&mock).iter().rev().find(|m| matches!(m, Outbound::Hidden { .. })),
        Some(&Outbound::Hidden { on: true }),
        "hidden 状态要回显"
    );
    assert!(mock.view_messages().len() > msgs_before);
    // 关回隐藏：.env 再次消失
    send(&mut plugin, &mock, r#"{"t":"hidden","on":false}"#);
    let (_, items, _) = last_results(&mock);
    assert_eq!(items.len(), 1);
}

// ---- 验收 5：more 标志 ----

#[test]
fn more_flag_on_limit_hit() {
    let mock = MockHost::install();
    mock.add_file("a.rs", "x\n");
    let calls = calls();
    on_search_fixture(&mock, &calls, vec![("a.rs", 0, 0, "x")], true);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"x","seq":1}"#);
    let (_, items, more) = last_results(&mock);
    assert!(more, "limit_hit=true 时 more 必须为 true");
    assert_eq!(items.len(), 1);
}

#[test]
fn more_flag_on_post_filter_truncation() {
    let mock = MockHost::install();
    mock.set_setting("maxResults", "50");
    for i in 0..60 {
        mock.add_file(&format!("f{i:02}.rs"), "x\n");
    }
    // owned String 构造匹配行，避免泄漏内存
    let matches: Vec<TextMatch> =
        (0..60u32).map(|i| m(&format!("f{i:02}.rs"), 0, 0, "x")).collect();
    mock.on_search(move |_q: &TextQuery, _limit| Ok(TextSearch { matches: matches.clone(), limit_hit: false }));
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"x","seq":1}"#);
    let (_, items, more) = last_results(&mock);
    assert_eq!(items.len(), 50, "过滤后超过 maxResults 要截断");
    assert!(more, "截断发生时 more 必须为 true");
}

// ---- 验收 6：hl 的 UTF-16 偏移（中文 / emoji）----

#[test]
fn grep_hl_uses_utf16_offsets() {
    let mock = MockHost::install();
    mock.add_file("cn.rs", "");
    let calls = calls();
    // 「中文foo中文」：foo 起于 UTF-16 偏移 2（两个汉字各 1 个 code unit）
    // 「😀ab」：😀 占 2 个 code unit，ab 起于偏移 2
    on_search_fixture(&mock, &calls, vec![("cn.rs", 0, 0, "中文foo中文"), ("cn.rs", 1, 0, "😀ab")], false);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"foo","seq":1}"#);
    let (_, items, _) = last_results(&mock);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].hl, vec![(2, 5)], "中文后 foo 的 UTF-16 区间应为 [2,5)");
    send(&mut plugin, &mock, r#"{"t":"query","q":"ab","seq":2}"#);
    let (_, items, _) = last_results(&mock);
    assert_eq!(items[1].hl, vec![(2, 4)], "emoji(2 code units) 后 ab 的区间应为 [2,4)");
}

// ---- 验收 7：files 排序 / 空查询 / 截断 / dotfile ----

#[test]
fn files_fuzzy_ranking_and_hl() {
    let mock = MockHost::install();
    mock.add_file("src/lib.rs", "");
    mock.add_file("srcx/lib.rs", "");
    mock.add_file("docs/readme.md", "");
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "files");
    // ready 后：空查询按字母序
    let msgs = picker_msgs(&mock);
    let Some(Outbound::Init { mode, show_hidden, split, .. }) = msgs.first() else {
        panic!("首条应是 init，实际 {msgs:?}");
    };
    assert_eq!((*mode, *show_hidden, *split), (Mode::Files, false, 0.4));
    let (_, items, more) = last_results(&mock);
    let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
    assert_eq!(paths, vec!["docs/readme.md", "src/lib.rs", "srcx/lib.rs"], "空查询字母序");
    assert!(items.iter().all(|i| i.hl.is_empty()), "空查询无高亮");
    assert!(!more);

    // srclib → src/lib.rs 首位，hl 覆盖 s r c l i b
    send(&mut plugin, &mock, r#"{"t":"query","q":"srclib","seq":1}"#);
    let (_, items, _) = last_results(&mock);
    assert_eq!(items[0].path, "src/lib.rs");
    assert_eq!(items[0].hl, vec![(0, 1), (1, 2), (2, 3), (4, 5), (5, 6), (6, 7)], "s r c 跳过 / 后 l i b");
}

#[test]
fn files_max_results_truncates() {
    let mock = MockHost::install();
    mock.set_setting("maxResults", "50");
    for i in 0..60 {
        mock.add_file(&format!("d/f{i:02}.txt"), "");
    }
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "files");
    let (_, items, more) = last_results(&mock);
    assert_eq!(items.len(), 50, "空查询也按 maxResults 截断");
    assert!(more, "候选多于上限时 more 为 true");
}

#[test]
fn files_dotfile_follows_show_hidden() {
    let mock = MockHost::install();
    mock.add_file("a.rs", "");
    mock.add_file(".env", "");
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "files");
    let (_, items, _) = last_results(&mock);
    assert_eq!(items.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(), vec!["a.rs"], "默认隐藏 .env");
    send(&mut plugin, &mock, r#"{"t":"hidden","on":true}"#);
    let (_, items, _) = last_results(&mock);
    assert_eq!(
        items.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(),
        vec![".env", "a.rs"],
        "开隐藏后 dotfile 候选出现（字母序 .env 在前）"
    );
}

// ---- 验收 8：预览开窗 ----

/// 生成 n 行、每行约 200 字节的文本（>200 KB 当 n=1200）。
fn big_text(n: usize) -> String {
    (0..n).map(|i| format!("L{i:05} {}", "x".repeat(190))).collect::<Vec<_>>().join("\n")
}

#[test]
fn preview_windowing_small_and_big() {
    let mock = MockHost::install();
    // 装上 mock 编辑器（与磁盘一致）：grep cursor 的 document(rel) 在 mock 下
    // 无编辑器会 panic（mock 怪癖），装后未打开的文件返回 NotFound 走回落
    mock.open_editor("/project/big.rs", "rust", &big_text(1200), &[]);
    mock.add_file("big.rs", &big_text(1200));
    mock.add_file("small.rs", "line0\nline1\n");
    let calls = calls();
    on_search_fixture(
        &mock,
        &calls,
        vec![("big.rs", 1000, 0, "L01000"), ("big.rs", 10, 0, "L00010"), ("small.rs", 1, 0, "line1")],
        false,
    );
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"L0","seq":1}"#);
    let (_, items, _) = last_results(&mock);
    assert_eq!(items.len(), 3);

    // 大文件 line=1000：first=700、行数 ≤601、big=true
    send(&mut plugin, &mock, &format!(r#"{{"t":"cursor","id":"{}"}}"#, items[0].id));
    let (_, line, first, lines, _, big) = last_preview(&mock);
    assert_eq!(line, 1000);
    assert_eq!(first, 700);
    assert!(lines.len() <= 601, "窗口不超过 601 行，实际 {}", lines.len());
    assert!(big, "大文件 big=true");

    // 大文件 line=10：first=0
    send(&mut plugin, &mock, &format!(r#"{{"t":"cursor","id":"{}"}}"#, items[1].id));
    let (_, line, first, _, _, big) = last_preview(&mock);
    assert_eq!(line, 10);
    assert_eq!(first, 0);
    assert!(big);

    // 小文件：全文、first=0、big=false
    send(&mut plugin, &mock, &format!(r#"{{"t":"cursor","id":"{}"}}"#, items[2].id));
    let (_, line, first, lines, _, big) = last_preview(&mock);
    assert_eq!(line, 1);
    assert_eq!(first, 0);
    assert_eq!(lines, vec!["line0", "line1"], "小文件全文（结尾换行不产生空行）");
    assert!(!big);
}

// ---- 验收 9：预览高亮 / 二进制 / 未知 id ----

#[test]
fn preview_hl_binary_and_unknown_id() {
    let mock = MockHost::install();
    // mock 编辑器同磁盘（cn.rs 的 document 命中；bin.rs 未打开走回落）
    mock.open_editor("/project/cn.rs", "rust", "fn a() {}\n中文foo中文\n", &[]);
    mock.add_file("cn.rs", "fn a() {}\n中文foo中文\n");
    mock.add_file("bin.rs", "a\0b\n");
    let calls = calls();
    on_search_fixture(&mock, &calls, vec![("cn.rs", 1, 2, "中文foo中文"), ("bin.rs", 0, 1, "a\0b")], false);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"foo|b","seq":1}"#);
    let (_, items, _) = last_results(&mock);
    assert_eq!(items.len(), 2);

    // 中文行的预览高亮 {line, col, len}
    send(&mut plugin, &mock, &format!(r#"{{"t":"cursor","id":"{}"}}"#, items[0].id));
    let (_, _, _, _, hl, _) = last_preview(&mock);
    assert!(
        hl.contains(&PreviewHl { line: 1, col: 2, len: 3 }),
        "预览高亮应含 (line=1, col=2, len=3)，实际 {hl:?}"
    );

    // NUL → previewError("二进制文件")
    send(&mut plugin, &mock, &format!(r#"{{"t":"cursor","id":"{}"}}"#, items[1].id));
    let msgs = picker_msgs(&mock);
    let Some((id, msg)) = msgs.iter().rev().find_map(|m| match m {
        Outbound::PreviewError { id, msg } => Some((id.clone(), msg.clone())),
        _ => None,
    }) else {
        panic!("应发 previewError，实际 {msgs:?}");
    };
    assert_eq!(id, items[1].id);
    assert!(msg.contains("二进制"), "NUL 文件应报二进制，实际 {msg:?}");

    // 未知 id → 静默忽略（迟到的旧 id 不产生任何出站消息）
    let before = mock.view_messages().len();
    send(&mut plugin, &mock, r#"{"t":"cursor","id":"no-such-id"}"#);
    assert_eq!(mock.view_messages().len(), before, "未知 id 静默，不报错不预览");
}

// ---- 验收 10：协议流转（ready/query/hidden/mode/cursor/open/closed/seq）----

#[test]
fn protocol_flow_end_to_end() {
    let mock = MockHost::install();
    // mock 编辑器同磁盘：cursor 的 document(rel) 需要 mock 有编辑器
    mock.open_editor("/project/a.rs", "rust", "foo\nbar\n", &[]);
    mock.add_file("a.rs", "foo\nbar\n");
    let calls = calls();
    on_search_fixture(&mock, &calls, vec![("a.rs", 0, 0, "foo")], false);
    let mut plugin = VimPicker::default();

    // run_command 建会话并 reveal
    plugin.run_command("grep", &mock.invocation(), None).unwrap();
    assert!(mock.revealed_views().contains(&"picker".to_string()));

    // ready → 只有 init（grep 空查询不发 results）
    send(&mut plugin, &mock, r#"{"t":"ready"}"#);
    let msgs = picker_msgs(&mock);
    assert_eq!(msgs.len(), 1);
    assert!(matches!(&msgs[0], Outbound::Init { mode: Mode::Grep, .. }));

    // query → results 回显 seq
    send(&mut plugin, &mock, r#"{"t":"query","q":"foo","seq":7}"#);
    let (seq, items, _) = last_results(&mock);
    assert_eq!(seq, 7);
    assert_eq!(items[0].id, "/project/a.rs:0", "grep id = 绝对路径:行（同行多匹配已去重）");
    assert_eq!(calls.borrow().len(), 1);

    // seq 过期：丢弃不响应
    let before = mock.view_messages().len();
    send(&mut plugin, &mock, r#"{"t":"query","q":"bar","seq":3}"#);
    assert_eq!(mock.view_messages().len(), before, "过期 seq 应被丢弃");

    // mode 切 files：用当前 q 在新模式下重算（seq 不变）；q="foo" 模糊不命中
    // 候选 a.rs，故 results 为空——这正是「切换后重算」的设计行为
    send(&mut plugin, &mock, r#"{"t":"mode","mode":"files"}"#);
    let (seq, items, _) = last_results(&mock);
    assert_eq!(seq, 7, "mode 切换 seq 不变");
    assert!(items.is_empty(), "q=foo 不模糊命中候选 a.rs，实际 {items:?}");
    assert_eq!(calls.borrow().len(), 1, "mode 切换不调宿主");

    // files 模式下输入 q=a：结果来自候选
    send(&mut plugin, &mock, r#"{"t":"query","q":"a","seq":8}"#);
    let (_, items, _) = last_results(&mock);
    assert_eq!(items.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(), vec!["a.rs"]);

    // cursor → preview
    send(&mut plugin, &mock, &format!(r#"{{"t":"cursor","id":"{}"}}"#, items[0].id));
    let (pid, line, first, lines, _, big) = last_preview(&mock);
    assert_eq!(pid, items[0].id);
    assert_eq!((line, first, big), (0, 0, false));
    assert_eq!(lines, vec!["foo", "bar"]);
    // files 模式预览无 hl
    assert!(last_preview(&mock).4.is_empty());

    // open → open_location(path, line, 0) + opened
    send(&mut plugin, &mock, &format!(r#"{{"t":"open","id":"{}"}}"#, items[0].id));
    assert_eq!(mock.opened_locations(), vec![("/project/a.rs".to_string(), 0, 0)]);
    assert!(picker_msgs(&mock).iter().any(|m| matches!(m, Outbound::Opened)));

    // closed → 会话丢弃；再发消息被忽略
    plugin.handle("picker", ViewEvent::Other { kind: "closed".into(), data: "{}".into() }, &mock.invocation()).unwrap();
    let before = mock.view_messages().len();
    send(&mut plugin, &mock, r#"{"t":"query","q":"zzz","seq":9}"#);
    assert_eq!(mock.view_messages().len(), before, "closed 后消息应被忽略");
    assert_eq!(calls.borrow().len(), 1, "closed 后消息不触发宿主");

    // run_command 重建会话：ready 再次得到 init
    open_with(&mut plugin, &mock, "grep");
    assert!(matches!(picker_msgs(&mock).last(), Some(Outbound::Init { .. })));
    send(&mut plugin, &mock, r#"{"t":"query","q":"foo","seq":1}"#);
    let (seq, _, _) = last_results(&mock);
    assert_eq!(seq, 1, "重建后 seq 从头计数");
    assert_eq!(calls.borrow().len(), 2, "新会话缓存为空，重新调宿主");
}

#[test]
fn render_is_not_found_for_web_dialog() {
    let mock = MockHost::install();
    let mut plugin = VimPicker::default();
    let result = plugin.render("picker", Some(Viewport { first_row: 0, rows: 10 }), &mock.invocation());
    assert!(matches!(result, Err(Error::NotFound(_))));
}

// ---- 验收 11：split 比例 ----

#[test]
fn split_ratio_is_stored_and_clamped() {
    let mock = MockHost::install();
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "files");
    send(&mut plugin, &mock, r#"{"t":"split","ratio":0.5}"#);
    assert_eq!(mock.storage().get("splitRatio").map(String::as_str), Some("0.5"));
    send(&mut plugin, &mock, r#"{"t":"split","ratio":0.9}"#);
    assert_eq!(mock.storage().get("splitRatio").map(String::as_str), Some("0.6"), "写时钳到 0.6");

    // 预置非法值：下一次 init 读到 0.4
    // （storage 无 mock 直写入口，非法值回落由 session.rs 的脱宿主单测覆盖）
    send(&mut plugin, &mock, r#"{"t":"split","ratio":0.3}"#);
    assert_eq!(mock.storage().get("splitRatio").map(String::as_str), Some("0.3"));
    plugin.run_command("files", &mock.invocation(), None).unwrap();
    send(&mut plugin, &mock, r#"{"t":"ready"}"#);
    let msgs = picker_msgs(&mock);
    let Some(Outbound::Init { split, .. }) = msgs.iter().rev().find(|m| matches!(m, Outbound::Init { .. })) else {
        panic!("应再次发 init，实际 {msgs:?}");
    };
    assert_eq!(*split, 0.3, "init 读 storage 记忆值");
}

// ---- 验收 12：命令入口 ----

#[test]
fn commands_reveal_picker_or_error_without_project() {
    let mock = MockHost::install();
    let mut plugin = VimPicker::default();
    plugin.run_command("grep", &mock.invocation(), None).unwrap();
    plugin.run_command("files", &mock.invocation(), None).unwrap();
    assert!(mock.revealed_views().iter().rev().take(2).all(|v| v == "picker"), "两条命令都 reveal picker");

    mock.set_project_root(None);
    let err = plugin.run_command("grep", &mock.invocation(), None).unwrap_err();
    assert!(err.to_string().contains("没有打开的项目"), "无项目应报中文错误，实际 {err:?}");

    assert!(matches!(
        plugin.run_command("no-such", &mock.invocation(), None),
        Err(Error::NotFound(_))
    ));
}

// ---- 验收 13：协议 serde 往返 ----

#[test]
fn protocol_serde_roundtrip() {
    // 入站：每条都能解析且字段正确
    assert_eq!(Inbound::decode(r#"{"t":"ready"}"#), Some(Inbound::Ready { mode: None }));
    assert_eq!(
        Inbound::decode(r#"{"t":"ready","mode":"files"}"#),
        Some(Inbound::Ready { mode: Some(Mode::Files) })
    );
    assert_eq!(
        Inbound::decode(r#"{"t":"query","q":"foo","seq":3}"#),
        Some(Inbound::Query { q: "foo".into(), seq: 3 })
    );
    assert_eq!(Inbound::decode(r#"{"t":"mode","mode":"files"}"#), Some(Inbound::Mode { mode: Mode::Files }));
    assert_eq!(Inbound::decode(r#"{"t":"cursor","id":"a.rs"}"#), Some(Inbound::Cursor { id: "a.rs".into() }));
    assert_eq!(Inbound::decode(r#"{"t":"open","id":"a.rs"}"#), Some(Inbound::Open { id: "a.rs".into() }));
    assert_eq!(Inbound::decode(r#"{"t":"hidden","on":true}"#), Some(Inbound::Hidden { on: true }));
    assert_eq!(Inbound::decode(r#"{"t":"split","ratio":0.4}"#), Some(Inbound::Split { ratio: 0.4 }));
    assert_eq!(Inbound::decode("not json"), None, "非 JSON 忽略");
    assert_eq!(Inbound::decode(r#"{"t":"unknown"}"#), None, "未知 t 忽略");

    // 出站：每条可序列化且含正确的 "t"
    let tags: Vec<(Outbound, &str)> = vec![
        (Outbound::Init { mode: Mode::Grep, scope: Scope::Project, show_hidden: false, split: 0.4, files_truncated: false, q: None, whole_word: false, history: Vec::new(), resume: false, active: None }, "init"),
        (Outbound::Busy { on: true }, "busy"),
        (
            Outbound::Results {
                seq: 1,
                mode: Mode::Files,
                items: vec![Item { id: "a".into(), path: "a.rs".into(), line: None, text: None, hl: vec![(0, 1)], col: None, flag: None, kind: None, tone: None }],
                more: false,
                note: None,
            },
            "results",
        ),
        (
            Outbound::Preview {
                id: "a".into(),
                path: "a.rs".into(),
                line: 0,
                first: 0,
                lines: vec!["x".into()],
                hl: vec![PreviewHl { line: 0, col: 0, len: 1 }],
                big: false,
            },
            "preview",
        ),
        (Outbound::PreviewError { id: "a".into(), msg: "二进制文件".into() }, "previewError"),
        (Outbound::Error { msg: "boom".into() }, "error"),
        (Outbound::Hidden { on: false }, "hidden"),
        (Outbound::Opened, "opened"),
    ];
    for (msg, tag) in tags {
        let json = Outbound::encode(&msg);
        assert!(json.contains(&format!(r#""t":"{tag}""#)), "{tag} 应出现在 {json}");
    }
    // 字段名 camelCase：showHidden / filesTruncated
    let json = Outbound::encode(&Outbound::Init {
        mode: Mode::Grep,
        scope: Scope::Project,
        show_hidden: true,
        split: 0.4,
        files_truncated: true,
        q: None,
        whole_word: false,
        history: Vec::new(),
        resume: false,
        active: None,
    });
    assert!(json.contains("\"showHidden\":true"), "init 用 showHidden 字段名，实际 {json}");
    assert!(json.contains("\"filesTruncated\":true"), "init 用 filesTruncated 字段名，实际 {json}");
}

// ---- 审查修正批次新增 ----

/// 同一行两个 occurrence：去重为一条、id 只到行、open 定位到首个匹配列（F7）。
#[test]
fn same_line_matches_dedup_and_open_first_col() {
    let mock = MockHost::install();
    mock.add_file("a.rs", "foo and foo\n");
    let calls = calls();
    on_search_fixture(
        &mock,
        &calls,
        vec![("a.rs", 0, 0, "foo and foo"), ("a.rs", 0, 8, "foo and foo")],
        false,
    );
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"foo","seq":1}"#);
    let (_, items, _) = last_results(&mock);
    assert_eq!(items.len(), 1, "同行两个 occurrence 去重为一条");
    assert_eq!(items[0].id, "/project/a.rs:0", "id 只到行");
    assert_eq!(items[0].hl, vec![(0, 3), (8, 11)], "hl 覆盖整行两个匹配");
    send(&mut plugin, &mock, &format!(r#"{{"t":"open","id":"{}"}}"#, items[0].id));
    assert_eq!(
        mock.opened_locations(),
        vec![("/project/a.rs".to_string(), 0, 0)],
        "定位到首个匹配列 col=0"
    );
}

/// 弹窗已打开时再运行命令：不再次 reveal，直接推第二条 init（mode=files）+ 首批 results（F11）。
#[test]
fn rerun_command_while_open_posts_init_without_reveal() {
    let mock = MockHost::install();
    mock.add_file("a.rs", "foo\n");
    let calls = calls();
    on_search_fixture(&mock, &calls, vec![("a.rs", 0, 0, "foo")], false);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    assert_eq!(
        mock.revealed_views().iter().filter(|v| **v == "picker").count(),
        1,
        "首次命令 reveal 一次"
    );
    // 弹窗未关：再次运行命令（files）
    plugin.run_command("files", &mock.invocation(), None).unwrap();
    assert_eq!(
        mock.revealed_views().iter().filter(|v| **v == "picker").count(),
        1,
        "弹窗仍开：不再次 reveal"
    );
    // 页面收到第二条 init 且 mode == files，随后直接是 files 首批 results（无需 ready）
    let msgs = picker_msgs(&mock);
    let inits: Vec<&Outbound> = msgs.iter().filter(|m| matches!(m, Outbound::Init { .. })).collect();
    assert_eq!(inits.len(), 2, "重入应直接推第二条 init，实际 {msgs:?}");
    assert!(matches!(inits[1], Outbound::Init { mode: Mode::Files, .. }));
    assert!(msgs.iter().rposition(|m| matches!(m, Outbound::Init { .. })).unwrap()
        < msgs.iter().rposition(|m| matches!(m, Outbound::Results { mode: Mode::Files, .. })).unwrap(),
        "第二条 init 之后跟 files 首批 results");
}

/// 大文件的预览高亮只算窗口内行（F12）：匹配落在窗口外时不产生窗口外的 hl。
#[test]
fn preview_hl_only_for_window_lines() {
    let mock = MockHost::install();
    // mock 编辑器同磁盘：cursor 的 document(rel) 需要 mock 有编辑器
    mock.open_editor("/project/big.rs", "rust", &big_text(1200), &[]);
    mock.add_file("big.rs", &big_text(1200));
    // 匹配行 1000（窗口内）与行 3（窗口外，first=700 之后窗口不含 3）
    let calls = calls();
    on_search_fixture(
        &mock,
        &calls,
        vec![("big.rs", 1000, 0, "L01000"), ("big.rs", 3, 0, "L00003")],
        false,
    );
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"L0","seq":1}"#);
    let (_, items, _) = last_results(&mock);
    assert_eq!(items.len(), 2);
    send(&mut plugin, &mock, &format!(r#"{{"t":"cursor","id":"{}"}}"#, items[0].id));
    let (_, line, first, lines, hl, big) = last_preview(&mock);
    assert_eq!((line, first, big), (1000, 700, true), "大文件窗口居中行 1000");
    assert!(!hl.is_empty(), "窗口内每行都命中 L0");
    assert!(
        hl.iter().all(|h| h.line >= first && h.line < first + lines.len() as u32),
        "hl 只含窗口内行（文件行号），实际范围 {}..{}，hl {:?}",
        first,
        first + lines.len() as u32,
        hl.iter().map(|h| h.line).collect::<Vec<_>>()
    );
}

// ---- 真机验收第二轮修正批次（N2–N5） ----

/// 无会话时页面 ready（看门狗重连 / 插件实例重启后重连）：按 ready.mode 重建
/// 会话、不再 reveal，重建的会话可正常响应查询（N2）。
#[test]
fn ready_without_session_rebuilds_session_without_reveal() {
    let mock = MockHost::install();
    mock.add_file("a.rs", "foo\n");
    let calls = calls();
    on_search_fixture(&mock, &calls, vec![("a.rs", 0, 0, "foo")], false);
    let mut plugin = VimPicker::default();
    // 无会话 + ready 缺省 mode：按 Grep 重建（缺省视为 grep）
    let reveals_before = mock.revealed_views().len();
    send(&mut plugin, &mock, r#"{"t":"ready"}"#);
    assert!(
        matches!(picker_msgs(&mock).last(), Some(Outbound::Init { mode: Mode::Grep, .. })),
        "无会话 ready 应回 init(grep)，实际 {:?}",
        picker_msgs(&mock)
    );
    assert_eq!(mock.revealed_views().len(), reveals_before, "ready 重建会话不再 reveal");
    // 关闭弹窗 → 无会话；ready{mode:"files"}：按 Files 重建
    plugin
        .handle("picker", ViewEvent::Other { kind: "closed".into(), data: "{}".into() }, &mock.invocation())
        .unwrap();
    send(&mut plugin, &mock, r#"{"t":"ready","mode":"files"}"#);
    let msgs = picker_msgs(&mock);
    assert!(
        matches!(msgs.last(), Some(Outbound::Results { mode: Mode::Files, .. })),
        "ready{{mode:files}} 应回 init(files) + files 首批 results，实际 {msgs:?}"
    );
    assert!(
        matches!(
            msgs.iter().rev().find(|m| matches!(m, Outbound::Init { .. })),
            Some(Outbound::Init { mode: Mode::Files, .. })
        ),
        "最后一条 init 应为 files，实际 {msgs:?}"
    );
    assert_eq!(mock.revealed_views().len(), reveals_before, "重建仍不 reveal");
    // 重建的会话可用：query 正常响应
    send(&mut plugin, &mock, r#"{"t":"query","q":"a","seq":1}"#);
    let (_, items, _) = last_results(&mock);
    assert_eq!(items.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(), vec!["a.rs"]);
}

/// 有会话时 ready 不重建：只多一条 init，宿主与 find_files 都不重调（N2）。
#[test]
fn ready_with_session_reuses_session() {
    let mock = MockHost::install();
    mock.add_file("a.rs", "foo\n");
    let calls = calls();
    on_search_fixture(&mock, &calls, vec![("a.rs", 0, 0, "foo")], false);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"foo","seq":1}"#);
    assert_eq!(calls.borrow().len(), 1);
    let before = mock.view_messages().len();
    send(&mut plugin, &mock, r#"{"t":"ready"}"#);
    assert_eq!(mock.view_messages().len(), before + 1, "有会话时 ready 只回一条 init");
    assert!(matches!(picker_msgs(&mock).last(), Some(Outbound::Init { .. })));
    // 会话保留：同 q 再查走缓存，宿主不再调
    send(&mut plugin, &mock, r#"{"t":"query","q":"foo","seq":2}"#);
    assert_eq!(calls.borrow().len(), 1, "ready 未重建会话（grep 缓存仍在）");
    // find_files 未重调：中途新增的文件不出现在候选里（候选来自建会话时的一次 find_files）
    mock.add_file("late.rs", "");
    send(&mut plugin, &mock, r#"{"t":"mode","mode":"files"}"#);
    let (_, items, _) = last_results(&mock);
    assert!(!items.iter().any(|i| i.path == "late.rs"), "候选未刷新 = find_files 未重调");
}

/// diag 消息：写 host::log（Info），不回任何消息（N3）。
#[test]
fn diag_logs_and_stays_silent() {
    let mock = MockHost::install();
    mock.add_file("a.rs", "foo\n");
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    let before_msgs = mock.view_messages().len();
    send(&mut plugin, &mock, r#"{"t":"diag","x":1}"#);
    assert_eq!(mock.view_messages().len(), before_msgs, "diag 不回消息");
    assert!(
        mock.logs().iter().any(|(level, msg)| *level == LogLevel::Info && msg.contains("picker diag")),
        "diag 应写 Info 日志，实际 {:?}",
        mock.logs()
    );
}

/// N5：宿主放大倍数 ×4 → ×2，search_text 收到 limit == maxResults * 2。
#[test]
fn search_limit_is_max_results_times_two() {
    let mock = MockHost::install();
    mock.add_file("a.rs", "x\n");
    let limits: Rc<RefCell<Vec<u32>>> = Rc::new(RefCell::new(Vec::new()));
    let bucket = limits.clone();
    mock.on_search(move |_q: &TextQuery, limit| {
        bucket.borrow_mut().push(limit);
        Ok(TextSearch { matches: Vec::new(), limit_hit: false })
    });
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"x","seq":1}"#);
    assert_eq!(limits.borrow().as_slice(), &[400], "maxResults=200 → limit=400");
}

// ---- Task 2：resume 命令（lib.rs） ----

/// resume：closed 暂存会话 + 记历史；run_command("resume") 恢复并重放
/// init(resume=true) + 上次 results；无会话时通知且不 reveal。
#[test]
fn resume_command_restores_last_session() {
    let mock = MockHost::install();
    // mock 编辑器同磁盘：cursor 的 document(rel) 需要 mock 有编辑器
    mock.open_editor("/project/a.rs", "rust", "foo\nbar\n", &[]);
    mock.add_file("a.rs", "foo\nbar\n");
    let calls = calls();
    on_search_fixture(&mock, &calls, vec![("a.rs", 0, 0, "foo")], false);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"foo","seq":1}"#);
    send(&mut plugin, &mock, r#"{"t":"cursor","id":"/project/a.rs:0"}"#);
    // 无会话时先试 resume：通知、不 reveal（暂无可恢复会话）
    let reveals_before = mock.revealed_views().len();
    plugin.run_command("resume", &mock.invocation(), None).unwrap();
    assert_eq!(mock.revealed_views().len(), reveals_before, "无可恢复会话不 reveal");
    assert!(
        mock.notifications().iter().any(|n| n.body.contains("没有可恢复的会话")),
        "应发通知，实际 {:?}",
        mock.notifications()
    );

    // 关闭弹窗：会话暂存 + 记历史（history.grep）
    plugin
        .handle("picker", ViewEvent::Other { kind: "closed".into(), data: "{}".into() }, &mock.invocation())
        .unwrap();
    assert_eq!(
        mock.storage()
            .get("history.grep")
            .map(|raw| openidea_vim_picker::history::parse(Some(raw.clone()))),
        Some(vec!["foo".to_string()]),
        "closed 时记录查询历史"
    );

    // resume：reveal + 页面 ready 后收到 init(resume=true, q, active) + 上次 results
    plugin.run_command("resume", &mock.invocation(), None).unwrap();
    assert!(
        mock.revealed_views().len() > reveals_before,
        "resume 应 reveal 弹窗"
    );
    send(&mut plugin, &mock, r#"{"t":"ready"}"#);
    let msgs = picker_msgs(&mock);
    let Some(Outbound::Init { resume, q, active, history, .. }) =
        msgs.iter().rev().find(|m| matches!(m, Outbound::Init { .. }))
    else {
        panic!("应有 resume 的 init，实际 {msgs:?}");
    };
    assert!(*resume);
    assert_eq!(q.as_deref(), Some("foo"), "恢复上次查询");
    assert_eq!(*active, Some(0), "恢复活动行下标");
    assert_eq!(history.as_slice(), &["foo".to_string()], "init 下发历史");
    let results: Vec<&Outbound> = msgs.iter().rev().filter(|m| matches!(m, Outbound::Results { .. })).collect();
    let Some(Outbound::Results { items, more, note, mode, .. }) = results.first().copied() else {
        panic!("init 前应重放 results，实际 {msgs:?}");
    };
    assert_eq!((*mode, *more, note.as_deref()), (Mode::Grep, false, None));
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].id, "/project/a.rs:0", "results 与上次相同");
    // resume 不重调宿主：整个流程只调过一次搜索
    assert_eq!(calls.borrow().len(), 1, "resume 不重算不调宿主");
    // 恢复后的会话可继续响应查询（fixture 不按查询过滤：结果仍是固定那条）
    send(&mut plugin, &mock, r#"{"t":"query","q":"bar","seq":2}"#);
    let (_, items, _) = last_results(&mock);
    assert_eq!(items[0].id, "/project/a.rs:0", "新查询正常返回 results");
    assert_eq!(calls.borrow().len(), 2, "新查询正常调宿主");
}

/// N4：每次宿主搜索写耗时日志（字面量 / 毫秒 / 命中数 / limit_hit）。
#[test]
fn search_logs_timing_info() {
    let mock = MockHost::install();
    mock.add_file("a.rs", "x\n");
    let calls = calls();
    on_search_fixture(&mock, &calls, vec![("a.rs", 0, 0, "x")], true);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"x","seq":1}"#);
    assert!(
        mock.logs().iter().any(|(level, msg)| *level == LogLevel::Info
            && msg.contains("picker search: literal=true")
            && msg.contains("hits=1 limit_hit=true")),
        "耗时日志应含 literal/ms/hits/limit_hit，实际 {:?}",
        mock.logs()
    );
    // 缓存命中不重写日志（未调宿主）
    let logs_before = mock.logs().len();
    send(&mut plugin, &mock, r#"{"t":"query","q":"x","seq":2}"#);
    assert_eq!(mock.logs().len(), logs_before, "缓存命中不产生搜索日志");
}

// ---- Task 3：命令入口、权限、清单与版本 ----

/// 记录每次 on_search 的 (pattern, regex, whole_word)：grep-word 预填链路断言用。
type WordCalls = Rc<RefCell<Vec<(String, bool, bool)>>>;

/// grep-word：单点光标落在词中 → init 预填光标词并打开整词开关；随后 query
/// 使 on_search 收到 whole_word=true 且字面量快路径（regex=false）。
#[test]
fn grep_word_prefills_caret_word_with_whole_word() {
    let mock = MockHost::install();
    mock.open_editor("/project/src/a.rs", "rust", "fn foo_bar() {}", &[(0, 6, 0, 6)]);
    mock.add_file("src/a.rs", "fn foo_bar() {}\n");
    let calls: WordCalls = Rc::new(RefCell::new(Vec::new()));
    let bucket = calls.clone();
    mock.on_search(move |q: &TextQuery, _limit| {
        bucket.borrow_mut().push((q.pattern.clone(), q.regex, q.whole_word));
        Ok(TextSearch { matches: vec![m("src/a.rs", 0, 3, "fn foo_bar() {}")], limit_hit: false })
    });
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep-word");
    let msgs = picker_msgs(&mock);
    let Some(Outbound::Init { q, whole_word, mode, .. }) = msgs.first() else {
        panic!("首条应是 init，实际 {msgs:?}");
    };
    assert_eq!(*mode, Mode::Grep, "grep-word 复用 grep 模式");
    assert_eq!(q.as_deref(), Some("foo_bar"), "init 预填光标词");
    assert!(*whole_word, "光标词预填同时打开整词开关");
    // 页面按预填查询：整词透传宿主，无元字符走字面量快路径
    send(&mut plugin, &mock, r#"{"t":"query","q":"foo_bar","seq":1}"#);
    assert_eq!(
        calls.borrow().as_slice(),
        &[("foo_bar".to_string(), false, true)],
        "on_search 收到 pattern=foo_bar, regex=false, whole_word=true"
    );
}

/// grep-word：非空选区 → 预填选区文本且不打开整词。
#[test]
fn grep_word_selection_prefills_without_whole_word() {
    // 非空选区（0,3)-(0,10)：选中文本 "foo_bar"
    let mock = MockHost::install();
    mock.open_editor("/project/src/a.rs", "rust", "fn foo_bar() {}", &[(0, 3, 0, 10)]);
    mock.add_file("src/a.rs", "fn foo_bar() {}\n");
    let calls = calls();
    on_search_fixture(&mock, &calls, vec![("src/a.rs", 0, 3, "fn foo_bar() {}")], false);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep-word");
    let msgs = picker_msgs(&mock);
    let Some(Outbound::Init { q, whole_word, .. }) = msgs.first() else {
        panic!("应有 init，实际 {msgs:?}");
    };
    assert_eq!(q.as_deref(), Some("foo_bar"), "init 预填选区文本");
    assert!(!*whole_word, "选区预填不开整词");
}

/// grep-word：光标落在空白上 → 不预填、不整词。
#[test]
fn grep_word_caret_on_whitespace_skips_prefill() {
    let mock = MockHost::install();
    mock.open_editor("/project/src/a.rs", "rust", "a  b", &[(0, 2, 0, 2)]);
    mock.add_file("src/a.rs", "a  b\n");
    let calls = calls();
    on_search_fixture(&mock, &calls, vec![], false);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep-word");
    let msgs = picker_msgs(&mock);
    let Some(Outbound::Init { q, whole_word, .. }) = msgs.first() else {
        panic!("应有 init，实际 {msgs:?}");
    };
    assert_eq!(q.as_deref(), None, "空白上不预填");
    assert!(!*whole_word);
}

/// buffers 命令：mock 编辑器出现在首批 results（flag 标「当前」）；Enter 走
/// open_editor 并回 opened。
#[test]
fn buffers_command_lists_open_editor_and_opens_on_enter() {
    let mock = MockHost::install();
    mock.open_editor("/project/a.rs", "rust", "fn a() {}\n", &[]);
    mock.add_file("a.rs", "fn a() {}\n");
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "buffers");
    let (_, items, more) = last_results(&mock);
    assert!(!more);
    assert_eq!(items.len(), 1, "首批 results 含打开的编辑器");
    assert_eq!(items[0].path, "a.rs");
    assert_eq!(items[0].flag.as_deref(), Some("当前"), "mock 编辑器 active=true 未编辑 → flag 当前");
    assert_eq!(items[0].line, None, "buffers 无行语义");
    // Enter → open_editor + opened
    send(&mut plugin, &mock, &format!(r#"{{"t":"open","id":"{}"}}"#, items[0].id));
    assert!(picker_msgs(&mock).iter().any(|m| matches!(m, Outbound::Opened)), "Enter 应回 opened");
}

/// lines 命令：查询命中行带 hl 与行号；Enter 用 open_location 定位 (line, col)。
#[test]
fn lines_command_queries_and_opens_location() {
    let mock = MockHost::install();
    mock.open_editor("/project/a.rs", "rust", "fn main() {}\nlet foo = 1;\n", &[]);
    mock.add_file("a.rs", "fn main() {}\nlet foo = 1;\n");
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "lines");
    // init 只有 init（lines 查询驱动，不带首批）
    assert!(matches!(picker_msgs(&mock).last(), Some(Outbound::Init { mode: Mode::Lines, .. })));
    send(&mut plugin, &mock, r#"{"t":"query","q":"foo","seq":1}"#);
    let (_, items, _) = last_results(&mock);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].line, Some(1), "命中第 2 行（0-based 1）");
    assert_eq!(items[0].path, "a.rs");
    assert!(!items[0].hl.is_empty(), "命中行 hl 非空");
    assert_eq!(items[0].col, Some(4), "col = 首个命中起点");
    // Enter → open_location(path, line, col)
    send(&mut plugin, &mock, &format!(r#"{{"t":"open","id":"{}"}}"#, items[0].id));
    assert_eq!(
        mock.opened_locations(),
        vec![("/project/a.rs".to_string(), 1, 4)],
        "Enter 定位 (path, line, col)"
    );
}

/// diagnostics 两入口：工作区入口 error → warning → info（同档按路径行号）；
/// 文件入口只剩当前编辑器文件；Enter 用 open_location 定位。
#[test]
fn diagnostics_workspace_and_file_entries() {
    use openidea_plugin::{Diagnostic, Severity};
    let mock = MockHost::install();
    // 两个文件三种 severity：b.rs [error@5, warning@2]、a.rs [warning@9, info@3]
    openidea_plugin::host::publish_diagnostics(
        "/project/b.rs",
        &[
            Diagnostic::new(Range::new(Position::new(5, 0), Position::new(5, 1)), Severity::Error, "err b"),
            Diagnostic::new(Range::new(Position::new(2, 0), Position::new(2, 1)), Severity::Warning, "warn b"),
        ],
    )
    .unwrap();
    openidea_plugin::host::publish_diagnostics(
        "/project/a.rs",
        &[
            Diagnostic::new(Range::new(Position::new(9, 0), Position::new(9, 1)), Severity::Warning, "warn a"),
            Diagnostic::new(Range::new(Position::new(3, 0), Position::new(3, 1)), Severity::Info, "info a"),
        ],
    )
    .unwrap();
    mock.add_file("a.rs", "x\n");
    mock.add_file("b.rs", "x\n");
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "diagnostics");
    let (_, items, _) = last_results(&mock);
    assert_eq!(
        items.iter().map(|i| i.text.as_deref()).collect::<Vec<_>>(),
        vec![Some("err b"), Some("warn a"), Some("warn b"), Some("info a")],
        "severity 档位在前，warning 同档按路径行号（a.rs 先于 b.rs）"
    );
    // Enter 定位到 (line, col)
    send(&mut plugin, &mock, &format!(r#"{{"t":"open","id":"{}"}}"#, items[0].id));
    assert_eq!(
        mock.opened_locations(),
        vec![("/project/b.rs".to_string(), 5, 0)],
        "Enter 定位到诊断起点"
    );

    // 文件入口（焦点编辑器在 a.rs）：只剩 a.rs 的两条
    let mock = MockHost::install();
    openidea_plugin::host::publish_diagnostics(
        "/project/b.rs",
        &[Diagnostic::new(Range::new(Position::new(5, 0), Position::new(5, 1)), Severity::Error, "err b")],
    )
    .unwrap();
    openidea_plugin::host::publish_diagnostics(
        "/project/a.rs",
        &[
            Diagnostic::new(Range::new(Position::new(9, 0), Position::new(9, 1)), Severity::Warning, "warn a"),
            Diagnostic::new(Range::new(Position::new(3, 0), Position::new(3, 1)), Severity::Info, "info a"),
        ],
    )
    .unwrap();
    mock.open_editor("/project/a.rs", "rust", "x\n", &[]);
    mock.add_file("a.rs", "x\n");
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "diagnostics-file");
    let (_, items, _) = last_results(&mock);
    assert_eq!(
        items.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(),
        vec!["a.rs", "a.rs"],
        "文件入口只剩当前编辑器文件"
    );
    assert_eq!(
        items.iter().map(|i| i.text.as_deref()).collect::<Vec<_>>(),
        vec![Some("warn a"), Some("info a")],
        "文件入口按 severity 排序"
    );
}

/// init.scope 贯通：diagnostics-file → File（含无焦点编辑器早退）；
/// diagnostics → Project 且 JSON 不含 scope 键；无会话 ready 重建 → Project；
/// resume 一个 diagnostics-file 会话 → init 仍带 File。
#[test]
fn init_scope_tracks_diagnostics_entry_and_survives_resume() {
    use openidea_vim_picker::proto::Scope;
    // 文件入口：init.scope == File
    let mock = MockHost::install();
    mock.open_editor("/project/a.rs", "rust", "x\n", &[]);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "diagnostics-file");
    let msgs = picker_msgs(&mock);
    assert!(
        matches!(msgs.first(), Some(Outbound::Init { scope: Scope::File, .. })),
        "diagnostics-file 的 init.scope 应为 file，实际 {msgs:?}"
    );

    // 工作区入口：scope == Project，且 wire 上不出现 scope 键
    let mock = MockHost::install();
    mock.add_file("a.rs", "x\n");
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "diagnostics");
    let msgs = picker_msgs(&mock);
    assert!(
        matches!(msgs.first(), Some(Outbound::Init { scope: Scope::Project, .. })),
        "diagnostics 的 init.scope 应为 project，实际 {msgs:?}"
    );
    assert!(
        !mock
            .view_messages()
            .iter()
            .find(|(v, _)| v == "picker")
            .map(|(_, msg)| msg.contains("scope"))
            .unwrap_or(true),
        "scope=project 不序列化，实际 {:?}",
        mock.view_messages()
    );

    // 无会话 ready{mode:"diagnostics"} 重建（看门狗重连）：退化为工作区入口 → Project
    plugin
        .handle("picker", ViewEvent::Other { kind: "closed".into(), data: "{}".into() }, &mock.invocation())
        .unwrap();
    send(&mut plugin, &mock, r#"{"t":"ready","mode":"diagnostics"}"#);
    let msgs = picker_msgs(&mock);
    assert!(
        matches!(
            msgs.iter().rev().find(|m| matches!(m, Outbound::Init { .. })),
            Some(Outbound::Init { scope: Scope::Project, .. })
        ),
        "ready 重建的 init.scope 应为 project，实际 {msgs:?}"
    );

    // 无焦点编辑器早退（Init + Error）：init 也带 scope == File
    let mock = MockHost::install();
    mock.add_file("a.rs", "x\n");
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "diagnostics-file");
    let msgs = picker_msgs(&mock);
    assert_eq!(msgs.len(), 2, "无焦点编辑器出 Init + Error，实际 {msgs:?}");
    assert!(
        matches!(&msgs[0], Outbound::Init { scope: Scope::File, .. }),
        "早退分支的 init 也应带 scope=file，实际 {msgs:?}"
    );

    // resume 一个 diagnostics-file 会话：init 仍带 scope == File
    let mock = MockHost::install();
    mock.open_editor("/project/a.rs", "rust", "x\n", &[]);
    mock.add_file("a.rs", "x\n");
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "diagnostics-file");
    plugin
        .handle("picker", ViewEvent::Other { kind: "closed".into(), data: "{}".into() }, &mock.invocation())
        .unwrap();
    plugin.run_command("resume", &mock.invocation(), None).unwrap();
    send(&mut plugin, &mock, r#"{"t":"ready"}"#);
    let msgs = picker_msgs(&mock);
    assert!(
        matches!(
            msgs.iter().rev().find(|m| matches!(m, Outbound::Init { .. })),
            Some(Outbound::Init { resume: true, scope: Scope::File, .. })
        ),
        "resume 的 init 仍带 scope=file，实际 {msgs:?}"
    );
}

/// symbols 命令：查询出结果且 kind 透传；空查询回空 results 且不触宿主
///（MockHost 无 symbols 调用计数，Busy 只在调宿主前发出 → 以「无 busy」
/// 断言「未调宿主」）。
#[test]
fn symbols_command_passes_kind_and_skips_empty_query() {
    let mock = MockHost::install();
    mock.add_file("a.rs", "fn main() {}\n");
    mock.set_symbols(
        "/project",
        vec![openidea_plugin::SymbolInfo {
            name: "main".into(),
            kind: "function".into(),
            container: None,
            location: Location {
                path: "/project/a.rs".into(),
                range: Range::new(Position::new(0, 3), Position::new(0, 7)),
            },
        }],
    );
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "symbols");
    // R11/L7：先真的发一条空查询再断言（未发查询时断言无 busy 属空断言）
    send(&mut plugin, &mock, r#"{"t":"query","q":"","seq":1}"#);
    let msgs = picker_msgs(&mock);
    assert!(!msgs.iter().any(|m| matches!(m, Outbound::Busy { .. })), "空查询不调宿主（无 busy）");
    assert!(
        msgs.iter().rev().all(|m| !matches!(m, Outbound::Results { items, .. } if !items.is_empty())),
        "空查询不出非空 results，实际 {msgs:?}"
    );
    send(&mut plugin, &mock, r#"{"t":"query","q":"ma","seq":1}"#);
    let msgs = picker_msgs(&mock);
    let Some(Outbound::Results { items, .. }) =
        msgs.iter().rev().find(|m| matches!(m, Outbound::Results { .. }))
    else {
        panic!("应有 results，实际 {msgs:?}");
    };
    assert_eq!(items.len(), 1, "mock 按子串过滤出 main");
    assert_eq!(items[0].text.as_deref(), Some("main"));
    assert_eq!(items[0].kind.as_deref(), Some("function"), "kind 透传");
    assert_eq!(items[0].path, "a.rs");
    assert_eq!(items[0].line, Some(0));
}

/// grep 查询后关闭弹窗：查询记入 history.grep（closed 路径的 record_history）。
#[test]
fn grep_close_records_history() {
    let mock = MockHost::install();
    mock.add_file("a.rs", "foo\n");
    let calls = calls();
    on_search_fixture(&mock, &calls, vec![("a.rs", 0, 0, "foo")], false);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"foo","seq":1}"#);
    plugin
        .handle("picker", ViewEvent::Other { kind: "closed".into(), data: "{}".into() }, &mock.invocation())
        .unwrap();
    assert_eq!(
        mock.storage().get("history.grep").map(|raw| openidea_vim_picker::history::parse(Some(raw.clone()))),
        Some(vec!["foo".to_string()]),
        "closed 时查询记入 history.grep"
    );
}

/// 撤掉 editor.read 的降级：buffers 建会话报授权指引（Init + Error，无首批
/// results）；grep 入口不受影响；diagnostics-file 只取 path 仍能列出诊断。
#[test]
fn denied_editor_read_degrades_with_init_error() {
    // buffers：open_editors 需要 editor.read → init_error 授权指引
    let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
    mock.add_file("a.rs", "foo\n");
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "buffers");
    let msgs = picker_msgs(&mock);
    assert_eq!(msgs.len(), 2, "Init + Error，无首批 results，实际 {msgs:?}");
    assert!(matches!(msgs[0], Outbound::Init { mode: Mode::Buffers, .. }));
    assert!(
        matches!(&msgs[1], Outbound::Error { msg } if msg.contains("需要授权 editor.read")),
        "应报授权指引，实际 {msgs:?}"
    );

    // grep：不触编辑器，正常出首批（init），无 error
    let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
    mock.add_file("a.rs", "foo\n");
    let calls = calls();
    on_search_fixture(&mock, &calls, vec![("a.rs", 0, 0, "foo")], false);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    let msgs = picker_msgs(&mock);
    assert!(matches!(msgs.first(), Some(Outbound::Init { mode: Mode::Grep, .. })), "grep 正常出 init");
    assert!(!msgs.iter().any(|m| matches!(m, Outbound::Error { .. })), "grep 无 error");
    send(&mut plugin, &mock, r#"{"t":"query","q":"foo","seq":1}"#);
    let (_, items, _) = last_results(&mock);
    assert_eq!(items.len(), 1, "grep 查询照常出结果");

    // diagnostics-file：只取 path（不读文本），无 editor.read 仍能列出当前文件诊断
    let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
    openidea_plugin::host::publish_diagnostics(
        "/project/a.rs",
        &[openidea_plugin::Diagnostic::new(
            Range::new(Position::new(2, 0), Position::new(2, 1)),
            openidea_plugin::Severity::Error,
            "err a",
        )],
    )
    .unwrap();
    mock.open_editor("/project/a.rs", "rust", "x\n", &[]);
    mock.add_file("a.rs", "x\n");
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "diagnostics-file");
    let (_, items, _) = last_results(&mock);
    assert_eq!(items.len(), 1, "无 editor.read 仍列出当前文件诊断");
    assert_eq!(items[0].text.as_deref(), Some("err a"));
}

/// 无会话时页面 ready{mode:"buffers"}（看门狗重连）：重建 buffers 会话并出
/// [Init, Results]，不 reveal。
#[test]
fn ready_without_session_rebuilds_buffers_session() {
    let mock = MockHost::install();
    mock.open_editor("/project/a.rs", "rust", "fn a() {}\n", &[]);
    mock.add_file("a.rs", "fn a() {}\n");
    let mut plugin = VimPicker::default();
    let reveals_before = mock.revealed_views().len();
    send(&mut plugin, &mock, r#"{"t":"ready","mode":"buffers"}"#);
    let msgs = picker_msgs(&mock);
    assert_eq!(msgs.len(), 2, "重建出 [Init, Results]，实际 {msgs:?}");
    assert!(matches!(&msgs[0], Outbound::Init { mode: Mode::Buffers, .. }));
    let Some(Outbound::Results { mode, items, .. }) = msgs.last() else {
        panic!("应有首批 results，实际 {msgs:?}");
    };
    assert_eq!(*mode, Mode::Buffers);
    assert_eq!(items.len(), 1, "重建的 buffers 会话照常出候选");
    assert_eq!(items[0].path, "a.rs");
    assert_eq!(mock.revealed_views().len(), reveals_before, "重建不 reveal");
}

// ---- 审查修正批次（2026-12-19）：R2 / R4 / R5 / R11 / R12 ----

/// R2/H2：buffers 撤权后每次查询都回 error（不得以空 results 盖掉授权指引）。
#[test]
fn buffers_init_error_repeats_on_query() {
    let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
    mock.add_file("a.rs", "foo\n");
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "buffers");
    let msgs = picker_msgs(&mock);
    assert_eq!(msgs.len(), 2, "Init + Error，无首批 results，实际 {msgs:?}");
    // 页面对 init 的自发空查询：Rust 回 error 而非空 results
    send(&mut plugin, &mock, r#"{"t":"query","q":"","seq":1}"#);
    let msgs = picker_msgs(&mock);
    assert!(
        matches!(msgs.last(), Some(Outbound::Error { msg }) if msg.contains("需要授权 editor.read")),
        "空查询应仍回 error，实际 {msgs:?}"
    );
    assert!(
        msgs[2..].iter().all(|m| !matches!(m, Outbound::Results { .. })),
        "不得回空 results 盖掉错误，实际 {msgs:?}"
    );
}

/// R2/H2：diagnostics-file 无焦点编辑器 → 每次查询回「需要先聚焦一个编辑器」。
#[test]
fn diagnostics_file_no_editor_repeats_error_on_query() {
    let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
    mock.add_file("a.rs", "x\n");
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "diagnostics-file"); // 无焦点编辑器 → NoEditor
    let msgs = picker_msgs(&mock);
    assert_eq!(msgs.len(), 2, "Init + Error，实际 {msgs:?}");
    assert!(
        matches!(&msgs[1], Outbound::Error { msg } if msg.contains("需要先聚焦一个编辑器")),
        "实际 {msgs:?}"
    );
    send(&mut plugin, &mock, r#"{"t":"query","q":"","seq":1}"#);
    let msgs = picker_msgs(&mock);
    assert!(
        matches!(msgs.last(), Some(Outbound::Error { msg }) if msg.contains("需要先聚焦一个编辑器")),
        "空查询应仍回 error，实际 {msgs:?}"
    );
    assert!(
        msgs[2..].iter().all(|m| !matches!(m, Outbound::Results { .. })),
        "不得回空 results 盖掉错误，实际 {msgs:?}"
    );
}

/// R4/M2：弹窗已开再运行命令 → 旧会话先退役（记历史、入 last_session），
/// 不静默丢弃；随后 closed / resume 链恢复的是最后退役的会话。
#[test]
fn reopened_command_retires_current_session() {
    let mock = MockHost::install();
    mock.add_file("a.rs", "foo\n");
    let calls = calls();
    on_search_fixture(&mock, &calls, vec![("a.rs", 0, 0, "foo")], false);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"foo","seq":1}"#);
    // 弹窗未关：直接运行 buffers 命令
    plugin.run_command("buffers", &mock.invocation(), None).unwrap();
    assert_eq!(
        mock.storage()
            .get("history.grep")
            .map(|raw| openidea_vim_picker::history::parse(Some(raw.clone()))),
        Some(vec!["foo".to_string()]),
        "重入时旧 grep 会话应记历史（M2）"
    );
    // 用户关闭弹窗：buffers 会话（q 为空）退役为 last_session
    plugin
        .handle("picker", ViewEvent::Other { kind: "closed".into(), data: "{}".into() }, &mock.invocation())
        .unwrap();
    // resume：恢复的是最后退役的 buffers 会话
    plugin.run_command("resume", &mock.invocation(), None).unwrap();
    send(&mut plugin, &mock, r#"{"t":"ready"}"#);
    let msgs = picker_msgs(&mock);
    let Some(Outbound::Init { mode, resume, .. }) = msgs.iter().rev().find(|m| matches!(m, Outbound::Init { .. }))
    else {
        panic!("应有 resume 的 init，实际 {msgs:?}");
    };
    assert_eq!(*mode, Mode::Buffers, "恢复的是最后退役的 buffers 会话");
    assert!(*resume);
}

/// R4/M2：弹窗已开时 resume → 当前会话先退役（记历史），resume 会话接管。
#[test]
fn resume_while_open_retires_current_session() {
    let mock = MockHost::install();
    mock.add_file("a.rs", "foo\nbar\n");
    let calls = calls();
    on_search_fixture(&mock, &calls, vec![("a.rs", 0, 0, "foo")], false);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"foo","seq":1}"#);
    // 关闭（S1 → last_session）→ 再开（S2，弹窗开着）→ 查询 bar
    plugin
        .handle("picker", ViewEvent::Other { kind: "closed".into(), data: "{}".into() }, &mock.invocation())
        .unwrap();
    open_with(&mut plugin, &mock, "grep");
    send(&mut plugin, &mock, r#"{"t":"query","q":"bar","seq":1}"#);
    // 弹窗已开时 resume S1：S2 先退役（q=bar 记入历史），S1 的 init + results 直发页面
    plugin.run_command("resume", &mock.invocation(), None).unwrap();
    let msgs = picker_msgs(&mock);
    let Some(Outbound::Init { resume, q, .. }) = msgs.iter().rev().find(|m| matches!(m, Outbound::Init { .. }))
    else {
        panic!("应有 resume 的 init，实际 {msgs:?}");
    };
    assert!(*resume);
    assert_eq!(q.as_deref(), Some("foo"), "恢复的是 S1 的查询");
    assert_eq!(
        mock.storage()
            .get("history.grep")
            .map(|raw| openidea_vim_picker::history::parse(Some(raw.clone()))),
        Some(vec!["foo".to_string(), "bar".to_string()]),
        "弹窗已开 resume 应先退役当前会话（S2 的 bar 记入历史）"
    );
    // 关闭（S1' → last_session）→ resume：链路仍然成立
    plugin
        .handle("picker", ViewEvent::Other { kind: "closed".into(), data: "{}".into() }, &mock.invocation())
        .unwrap();
    plugin.run_command("resume", &mock.invocation(), None).unwrap();
    send(&mut plugin, &mock, r#"{"t":"ready"}"#);
    let msgs = picker_msgs(&mock);
    let Some(Outbound::Init { resume, q, .. }) = msgs.iter().rev().find(|m| matches!(m, Outbound::Init { .. }))
    else {
        panic!("应有 resume 的 init，实际 {msgs:?}");
    };
    assert!(*resume && q.as_deref() == Some("foo"), "退役链路后 resume 仍恢复 S1 的查询，实际 {msgs:?}");
}

/// R5/L1：buffers 入口跳过 find_files——50k 文件（宿主必截断）下
/// init.filesTruncated 仍为 false（截断标志不再渗到这些模式）。
#[test]
fn buffers_command_skips_find_files() {
    let mock = MockHost::install();
    for i in 0..50_001 {
        mock.add_file(&format!("f{i:05}.rs"), "");
    }
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "buffers");
    let msgs = picker_msgs(&mock);
    let Some(Outbound::Init { files_truncated, .. }) = msgs.first() else {
        panic!("应有 init，实际 {msgs:?}");
    };
    assert!(!*files_truncated, "buffers 不建文件索引：filesTruncated 应为 false");
}

/// R12c：lines / grep-word 在 editor.read 撤权下取样失败 → init_error 授权
/// 指引（Init + Error，无首批 results）。
#[test]
fn lines_and_grep_word_denied_degrade_with_init_error() {
    for command in ["lines", "grep-word"] {
        let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
        mock.open_editor("/project/a.rs", "rust", "fn a() {}\n", &[]);
        mock.add_file("a.rs", "fn a() {}\n");
        let mut plugin = VimPicker::default();
        open_with(&mut plugin, &mock, command);
        let msgs = picker_msgs(&mock);
        assert_eq!(msgs.len(), 2, "{command}: Init + Error，实际 {msgs:?}");
        assert!(
            matches!(&msgs[1], Outbound::Error { msg } if msg.contains("需要授权 editor.read")),
            "{command} 实际 {msgs:?}"
        );
    }
}

/// R12d：无会话 ready{mode} 重建 lines / diagnostics / symbols / grep 各模式，
/// 出站形态正确（diagnostics 退化为工作区入口）。
#[test]
fn ready_without_session_rebuilds_lines_diagnostics_symbols_grep() {
    use openidea_plugin::{Diagnostic, Severity};
    let mock = MockHost::install();
    mock.open_editor("/project/a.rs", "rust", "fn a() {}\nlet foo = 1;\n", &[]);
    mock.add_file("a.rs", "fn a() {}\nlet foo = 1;\n");
    openidea_plugin::host::publish_diagnostics(
        "/project/a.rs",
        &[Diagnostic::new(
            Range::new(Position::new(1, 4), Position::new(1, 5)),
            Severity::Warning,
            "warn a",
        )],
    )
    .unwrap();
    let mut plugin = VimPicker::default();
    let mut seen = 0usize; // 已消费的消息数（picker_msgs 是累积快照，逐段切片断言）

    // lines：查询驱动，重建只出 init
    send(&mut plugin, &mock, r#"{"t":"ready","mode":"lines"}"#);
    let msgs: Vec<Outbound> = picker_msgs(&mock).split_off(seen);
    seen += msgs.len();
    assert!(matches!(msgs.last(), Some(Outbound::Init { mode: Mode::Lines, .. })), "lines 只出 init，实际 {msgs:?}");
    assert_eq!(msgs.len(), 1, "lines 重建只有一条 init，实际 {msgs:?}");
    plugin
        .handle("picker", ViewEvent::Other { kind: "closed".into(), data: "{}".into() }, &mock.invocation())
        .unwrap();

    // diagnostics：退化为工作区入口（init.mode 仍 diagnostics）+ 首批 results
    send(&mut plugin, &mock, r#"{"t":"ready","mode":"diagnostics"}"#);
    let msgs: Vec<Outbound> = picker_msgs(&mock).split_off(seen);
    seen += msgs.len();
    assert_eq!(msgs.len(), 2, "diagnostics 出 [Init, Results]，实际 {msgs:?}");
    assert!(matches!(&msgs[0], Outbound::Init { mode: Mode::Diagnostics, .. }));
    let Some(Outbound::Results { mode, items, .. }) = msgs.last() else {
        panic!("应有首批 results，实际 {msgs:?}");
    };
    assert_eq!(*mode, Mode::Diagnostics);
    assert_eq!(items.len(), 1, "工作区入口列出全部诊断");
    assert_eq!(items[0].text.as_deref(), Some("warn a"));
    plugin
        .handle("picker", ViewEvent::Other { kind: "closed".into(), data: "{}".into() }, &mock.invocation())
        .unwrap();

    // symbols：查询驱动，只出 init
    send(&mut plugin, &mock, r#"{"t":"ready","mode":"symbols"}"#);
    let msgs: Vec<Outbound> = picker_msgs(&mock).split_off(seen);
    seen += msgs.len();
    assert!(matches!(msgs.last(), Some(Outbound::Init { mode: Mode::Symbols, .. })));
    assert_eq!(msgs.len(), 1, "symbols 重建只有一条 init，实际 {msgs:?}");
    plugin
        .handle("picker", ViewEvent::Other { kind: "closed".into(), data: "{}".into() }, &mock.invocation())
        .unwrap();

    // grep：只出 init
    send(&mut plugin, &mock, r#"{"t":"ready","mode":"grep"}"#);
    let msgs: Vec<Outbound> = picker_msgs(&mock).split_off(seen);
    assert!(matches!(msgs.last(), Some(Outbound::Init { mode: Mode::Grep, .. })));
    assert_eq!(msgs.len(), 1, "grep 重建只有一条 init，实际 {msgs:?}");
}

// ---- 第二档：buffers MRU（editor-focused 事件 → storage） ----

/// 以插件身份投递一批宿主事件（宿主 → 插件的事件通道，handle_events）。
fn deliver(plugin: &mut VimPicker, mock: &MockHost, events: &[openidea_plugin::Event]) {
    plugin.handle_events(events, &mock.invocation());
}

#[test]
fn activate_subscribes_editor_focused() {
    let mock = MockHost::install();
    let mut plugin = VimPicker::default();
    plugin.activate(&mock.context("viscum.picker")).unwrap();
    assert!(
        mock.subscriptions().contains(&openidea_plugin::EventKind::EditorFocused),
        "activate 应订阅 editor-focused，实际 {:?}",
        mock.subscriptions()
    );
}

#[test]
fn activate_without_events_capability_still_succeeds() {
    // events 是可选权限：撤权时订阅失败静默，activate 仍成功（buffers 退回
    // 标签页顺序，不因可选权限未授权而挂掉插件）
    let mock = MockHost::install().with_capabilities(&["project.read", "storage"]);
    let mut plugin = VimPicker::default();
    plugin.activate(&mock.context("viscum.picker")).unwrap();
    assert!(!mock.subscriptions().contains(&openidea_plugin::EventKind::EditorFocused));
}

#[test]
fn editor_focus_events_record_mru_in_storage() {
    let mock = MockHost::install();
    let mut plugin = VimPicker::default();
    // 依次聚焦 a、b、c：MRU 最新在前
    deliver(&mut plugin, &mock, &[openidea_plugin::Event::EditorFocused(Some("/project/a.rs".into()))]);
    deliver(&mut plugin, &mock, &[openidea_plugin::Event::EditorFocused(Some("/project/b.rs".into()))]);
    deliver(&mut plugin, &mock, &[openidea_plugin::Event::EditorFocused(Some("/project/c.rs".into()))]);
    assert_eq!(mock.storage().get("mru").map(String::as_str), Some(r#"["/project/c.rs","/project/b.rs","/project/a.rs"]"#));
    // 再聚焦 a：移到最前
    deliver(&mut plugin, &mock, &[openidea_plugin::Event::EditorFocused(Some("/project/a.rs".into()))]);
    assert_eq!(mock.storage().get("mru").map(String::as_str), Some(r#"["/project/a.rs","/project/c.rs","/project/b.rs"]"#));
    // 无文件焦点（None）与未知事件：不进表
    deliver(&mut plugin, &mock, &[openidea_plugin::Event::EditorFocused(None)]);
    deliver(&mut plugin, &mock, &[openidea_plugin::Event::Timer("t".into())]);
    assert_eq!(
        mock.storage().get("mru").map(String::as_str),
        Some(r#"["/project/a.rs","/project/c.rs","/project/b.rs"]"#),
        "None 焦点与其他事件不改 MRU"
    );
}

#[test]
fn buffers_after_focus_events_still_lists_focused_editor() {
    // 聚焦 b、a 后当前编辑器为 a：mock 的 open_editors 只暴露聚焦编辑器，
    // 首批 results 应照常列出 a（flag 当前）；MRU 排序本身由 mru::sort_editors
    // 单测覆盖（mock 造不出多编辑器列表）
    let mock = MockHost::install();
    mock.add_file("a.rs", "x\n");
    let mut plugin = VimPicker::default();
    deliver(&mut plugin, &mock, &[
        openidea_plugin::Event::EditorFocused(Some("/project/b.rs".into())),
        openidea_plugin::Event::EditorFocused(Some("/project/a.rs".into())),
    ]);
    mock.open_editor("/project/a.rs", "rust", "x\n", &[]);
    open_with(&mut plugin, &mock, "buffers");
    let (_, items, _) = last_results(&mock);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].path, "a.rs");
    assert_eq!(items[0].flag.as_deref(), Some("当前"));
}

/// L1：storage 读取失败（撤 storage 能力 → storage_get Err）时事件批静默
/// 降级——不 panic、storage 无 mru 键（精确的「不回写」由 mru.rs 的
/// MemBridge 单测覆盖，Mock 无法注入能力正常时的 IO 错误）。
#[test]
fn focus_events_degrade_silently_when_storage_read_fails() {
    let mock = MockHost::install().with_capabilities(&["project.read"]);
    let mut plugin = VimPicker::default();
    deliver(&mut plugin, &mock, &[openidea_plugin::Event::EditorFocused(Some("/project/a.rs".into()))]);
    assert!(
        !mock.storage().contains_key("mru"),
        "读失败整批不写，实际 {:?}",
        mock.storage()
    );
}

/// L2 + 无项目：一批多条事件整批一次读一次写（storage 只留最后聚合结果）；
/// `ctx.project()` 为 None 时 storage 通道照常可用（host.wit 的 storage 无
/// 窗口要求）。
#[test]
fn focus_batch_writes_once_and_works_without_project() {
    let mock = MockHost::install();
    let mut plugin = VimPicker::default();
    // 先撤掉项目：invocation 无 project，storage 仍应可读写
    mock.set_project_root(None);
    deliver(&mut plugin, &mock, &[
        openidea_plugin::Event::EditorFocused(Some("/project/a.rs".into())),
        openidea_plugin::Event::EditorFocused(Some("/project/b.rs".into())),
        openidea_plugin::Event::EditorFocused(Some("/project/c.rs".into())),
    ]);
    assert_eq!(
        mock.storage().get("mru").map(String::as_str),
        Some(r#"["/project/c.rs","/project/b.rs","/project/a.rs"]"#),
        "无项目下一批 3 条仍按序入表"
    );
}

// ---- 第二档：文档符号（document-symbols 命令） ----

/// 构造一条 SymbolInfo（挂在 /project 下的绝对路径）。
fn sym(name: &str, kind: &str, path: &str, line: u32, col: u32) -> openidea_plugin::SymbolInfo {
    openidea_plugin::SymbolInfo {
        name: name.into(),
        kind: kind.into(),
        container: None,
        location: Location {
            path: format!("/project/{path}"),
            range: Range::new(Position::new(line, col), Position::new(line, col + 4)),
        },
    }
}

#[test]
fn document_symbols_command_lists_symbols_in_outline_order() {
    // document-symbols 命令：宿主返回乱序 → 首批 results 按 line 升序；
    // init.mode == "docsymbols"；kind 透传；Enter 走 open_location
    let mock = MockHost::install();
    mock.add_file("src/a.rs", "x\n");
    mock.open_editor("/project/src/a.rs", "rust", "struct App;\nfn main() {}\n", &[]);
    // 宿主序故意乱序（line 10, 2, 5），建会话应排成 2, 5, 10
    mock.set_lsp_document_symbols(
        "/project",
        "/project/src/a.rs",
        vec![
            sym("Helper", "class", "src/a.rs", 10, 0),
            sym("App", "struct", "src/a.rs", 2, 0),
            sym("main", "function", "src/a.rs", 5, 0),
        ],
    );
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "document-symbols");
    let msgs = picker_msgs(&mock);
    assert_eq!(msgs.len(), 2, "Init + 首批 results，实际 {msgs:?}");
    let Some(Outbound::Init { mode, .. }) = msgs.first() else {
        panic!("首条应是 init，实际 {msgs:?}");
    };
    assert_eq!(*mode, Mode::DocSymbols, "wire 为 docsymbols");
    let Some(Outbound::Results { items, more, .. }) = msgs.last() else {
        panic!("应有首批 results，实际 {msgs:?}");
    };
    let lines: Vec<u32> = items.iter().filter_map(|i| i.line).collect();
    assert_eq!(lines, vec![2, 5, 10], "按 line 升序（大纲顺序）");
    assert_eq!(items[0].text.as_deref(), Some("App"));
    assert_eq!(items[0].kind.as_deref(), Some("struct"));
    assert_eq!(items[0].path, "src/a.rs");
    assert_eq!(items[0].id, "/project/src/a.rs:2:0");
    assert!(!more);
    // Enter → open_location(path, line, col)
    send(&mut plugin, &mock, r#"{"t":"open","id":"/project/src/a.rs:5:0"}"#);
    assert_eq!(mock.opened_locations(), vec![("/project/src/a.rs".to_string(), 5, 0)]);
}

#[test]
fn document_symbols_without_focused_editor_errors() {
    // 无焦点编辑器：Init + Error「需要先聚焦一个编辑器」，无首批 results
    let mock = MockHost::install();
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "document-symbols");
    let msgs = picker_msgs(&mock);
    assert_eq!(msgs.len(), 2, "Init + Error，实际 {msgs:?}");
    assert!(matches!(&msgs[0], Outbound::Init { mode: Mode::DocSymbols, .. }));
    assert!(
        matches!(&msgs[1], Outbound::Error { msg } if msg.contains("需要先聚焦一个编辑器")),
        "实际 {msgs:?}"
    );
}

#[test]
fn document_symbols_denied_semantics_degrades_with_init_error() {
    // 撤掉 code.semantics：Init + Error 授权指引
    let mock = MockHost::install().with_capabilities(&["project.read", "storage", "editor.read"]);
    mock.open_editor("/project/a.rs", "rust", "fn a() {}\n", &[]);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "document-symbols");
    let msgs = picker_msgs(&mock);
    assert_eq!(msgs.len(), 2, "Init + Error，实际 {msgs:?}");
    assert!(
        matches!(&msgs[1], Outbound::Error { msg } if msg.contains("需要授权 code.semantics")),
        "实际 {msgs:?}"
    );
}

/// M1：受限模式（未信任项目）下文档符号报「受限模式」文案而非授权指引——
/// 宿主回 `Denied("project is not trusted")`（非能力 id 载荷），引导用户去
/// Settings 找不存在的权限是误导。
#[test]
fn document_symbols_in_restricted_mode_reports_trust_hint() {
    let mock = MockHost::install();
    mock.set_restricted(true);
    mock.open_editor("/project/a.rs", "rust", "fn a() {}\n", &[]);
    let mut plugin = VimPicker::default();
    open_with(&mut plugin, &mock, "document-symbols");
    let msgs = picker_msgs(&mock);
    assert_eq!(msgs.len(), 2, "Init + Error，实际 {msgs:?}");
    let Some(Outbound::Error { msg }) = msgs.last() else {
        panic!("应有 Error，实际 {msgs:?}");
    };
    assert!(msg.contains("受限模式"), "应提示受限模式，实际 {msg:?}");
    assert!(msg.contains("信任项目"), "应提示信任项目，实际 {msg:?}");
    assert!(!msg.contains("Settings › Plugins"), "受限模式不是权限问题，不得给授权指引，实际 {msg:?}");
}

#[test]
fn ready_without_session_rebuilds_doc_symbols_session() {
    // 无会话时页面 ready{mode:"docsymbols"}（看门狗重连）：重建会话并出 init + 首批
    let mock = MockHost::install();
    mock.add_file("a.rs", "x\n");
    mock.open_editor("/project/a.rs", "rust", "fn a() {}\n", &[]);
    mock.set_lsp_document_symbols("/project", "/project/a.rs", vec![sym("a", "function", "a.rs", 0, 0)]);
    let mut plugin = VimPicker::default();
    send(&mut plugin, &mock, r#"{"t":"ready","mode":"docsymbols"}"#);
    let msgs = picker_msgs(&mock);
    assert_eq!(msgs.len(), 2, "Init + 首批 results，实际 {msgs:?}");
    assert!(matches!(&msgs[0], Outbound::Init { mode: Mode::DocSymbols, .. }));
    let Some(Outbound::Results { items, .. }) = msgs.last() else {
        panic!("应有首批 results，实际 {msgs:?}");
    };
    assert_eq!(items.len(), 1, "重建的 docsymbols 会话照常出候选");
}
