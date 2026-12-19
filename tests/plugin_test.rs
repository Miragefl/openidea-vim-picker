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
use openidea_vim_picker::proto::{Inbound, Item, Mode, Outbound, PreviewHl};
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
        (Outbound::Init { mode: Mode::Grep, show_hidden: false, split: 0.4, files_truncated: false, q: None, whole_word: false, history: Vec::new(), resume: false, active: None }, "init"),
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
