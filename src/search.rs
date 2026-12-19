//! 搜索纯逻辑（设计稿 §5）：正则编译（smart-case）、grep 结果过滤与 hl、
//! files 候选过滤与 nucleo 打分排序、char/字节 → UTF-16 偏移换算。
//!
//! 全部函数不触宿主，输入输出都是纯数据，可脱宿主测试。

use std::collections::HashSet;

use globset::GlobSet;
use nucleo_matcher::{Config, Matcher as FuzzyMatcher, Utf32Str};
use openidea_plugin::{TextMatch, TextSearch};
use regex::{Regex, RegexBuilder};

/// grep 匹配器：本地正则 + 宿主查询是否走字面量快路径（设计稿 §5.1 第 3 步）。
#[derive(Debug)]
pub struct Matcher {
    /// 本地正则（字面量查询经 `regex::escape` 编译，语义与原文一致）；
    /// hl 求值与预览高亮共用这一份。
    pub regex: Regex,
    /// true：查询不含正则元字符，宿主 `TextQuery.regex = false` 走字面量快路径。
    pub literal: bool,
}

/// 查询不含任何正则元字符（``\ . + * ? ( ) [ ] { } | ^ $``）即为纯字面量：
/// 宿主 `search_text` 底层是 `grep-regex` 的 `fixed_strings(!is_regex)`，
/// 字面量走 SIMD 快路径，比 NFA 快得多。
pub fn is_plain_literal(q: &str) -> bool {
    !q.chars()
        .any(|c| matches!(c, '\\' | '.' | '+' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '^' | '$'))
}

/// 按大小写策略编译 grep 匹配器（供 `search_text` 与本地 hl 共用同一份语义）。
/// - 字面量：`Regex::new(&regex::escape(q))`，宿主侧 `regex = false`
/// - 否则按原样编译，宿主侧 `regex = true`（两种情况宿主语义一致：
///   `pattern = q` 原样传入）
/// - 返回：[`Matcher`]；非法正则报错（调用方发 `error`，不调宿主）
pub fn build_matcher(q: &str, case_sensitive: bool) -> Result<Matcher, regex::Error> {
    let literal = is_plain_literal(q);
    let pattern = if literal { regex::escape(q) } else { q.to_string() };
    let regex = RegexBuilder::new(&pattern).case_insensitive(!case_sensitive).build()?;
    Ok(Matcher { regex, literal })
}

/// 绝对路径剥掉项目根后的相对路径；不在根下返回 `None`。
/// - `path`: 绝对路径
/// - `root`: 项目根（容忍结尾 `/`）
///
/// 剩余部分必须为空或以 `/` 开头，否则视为不在根下（避免 `/projectx/a`
/// 撞上根 `/project` 的前缀误判）。Windows 分隔符：宿主 `to_ipc`
/// （`crates/ide-core/src/ipc_path.rs`）在 Windows 把 `\` 统一成 `/`
/// 并大写盘符，本插件按 `/` 处理是安全的。
pub fn rel_to_root<'a>(path: &'a str, root: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(root.trim_end_matches('/'))?;
    if rest.is_empty() || rest.starts_with('/') {
        Some(rest.trim_start_matches('/'))
    } else {
        None
    }
}

/// 任一路径段以 `.` 开头即视为隐藏（相对路径上的判定）。
pub fn is_hidden(rel: &str) -> bool {
    rel.split('/').any(|seg| seg.starts_with('.'))
}

/// 相对路径是否命中 `filesExclude`（globset，`literal_separator(true)`）。
pub fn is_excluded(rel: &str, exclude: &GlobSet) -> bool {
    exclude.is_match(rel)
}

/// grep 后过滤（设计稿 §5.1 第 4 步，保持宿主返回顺序）：
/// 1. `allowlist` 为 `Some` 时路径必须在其中（find_files 失败时为 `None`，退回宿主语义）
/// 2. `show_hidden = false` 时丢弃任一段以 `.` 开头的路径
/// 3. 命中 `filesExclude` 的相对路径丢弃
///
/// 不在项目根下的路径（workspace 成员根）**不丢弃**：展示键退回绝对路径，
/// 与 grep_items 的 `unwrap_or(path)` 对齐（设计 §5.1 第 10 步）。
pub fn filter_grep<'a>(
    search: &'a TextSearch,
    root: &str,
    allowlist: Option<&HashSet<String>>,
    show_hidden: bool,
    exclude: &GlobSet,
) -> Vec<&'a TextMatch> {
    search
        .matches
        .iter()
        .filter(|m| {
            // 根外路径退回绝对路径作过滤键（is_hidden / filesExclude 都按它判定）
            let rel = rel_to_root(&m.location.path, root).unwrap_or(m.location.path.as_str());
            if let Some(allow) = allowlist
                && !allow.contains(&m.location.path)
            {
                return false;
            }
            if !show_hidden && is_hidden(rel) {
                return false;
            }
            !is_excluded(rel, exclude)
        })
        .collect()
}

/// 正则在一行文本上的全部匹配，换算为 UTF-16 偏移区间 `[(start, end)]`。
pub fn regex_hl(regex: &Regex, line: &str) -> Vec<(u32, u32)> {
    regex
        .find_iter(line)
        .map(|m| (byte_to_utf16(line, m.start()) as u32, byte_to_utf16(line, m.end()) as u32))
        .collect()
}

/// 字节偏移 → UTF-16 偏移（`byte_idx` 必须落在字符边界上）。
pub fn byte_to_utf16(text: &str, byte_idx: usize) -> usize {
    text[..byte_idx].chars().map(char::len_utf16).sum()
}

/// char 下标 → UTF-16 偏移（该下标前所有字符的 `len_utf16` 之和）。
pub fn char_to_utf16(text: &str, char_idx: usize) -> usize {
    text.chars().take(char_idx).map(char::len_utf16).sum()
}

/// files 模式打分结果：候选下标（指向传入的候选切片）+ 高亮区间。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ranked {
    /// 全部命中的 `(候选下标, hl)`，已按分数降序、同分路径字母序排好。
    pub hits: Vec<(usize, Vec<(u32, u32)>)>,
    /// true：命中数超过 `limit`（调用方截断后据此置 `more`）。
    pub more: bool,
}

/// files 模式打分排序（设计稿 §5.2）：
/// - 先按 `show_hidden` 滤掉 dotfile（`filesExclude` 在建会话时已滤）
/// - 空查询：按字母序取前 `limit`，无高亮
/// - 非空查询：nucleo `fuzzy_indices` 打分，分数降序、同分字母序
/// - `candidates`: 项目相对路径候选（filesExclude 已滤）
/// - `query`: 当前输入
/// - `show_hidden`: 是否包含 dotfile 候选
/// - `limit`: maxResults，用于 more 判定
pub fn rank_files(candidates: &[String], query: &str, show_hidden: bool, limit: usize) -> Ranked {
    // 记录 (原始下标, 相对路径)：dotfile 按 show_hidden 滤；返回下标始终指向
    // 原始 candidates，调用方据此取路径
    let visible: Vec<(usize, &String)> =
        candidates.iter().enumerate().filter(|(_, c)| show_hidden || !is_hidden(c)).collect();
    let total = visible.len();
    if total == 0 {
        return Ranked { hits: Vec::new(), more: false };
    }
    if query.is_empty() {
        // 空查询：字母序取前 limit，hl 为空
        let mut order: Vec<usize> = (0..total).collect();
        order.sort_by(|a, b| visible[*a].1.cmp(visible[*b].1));
        let hits = order.into_iter().take(limit).map(|j| (visible[j].0, Vec::new())).collect();
        return Ranked { hits, more: total > limit };
    }
    // 非空查询：逐候选模糊匹配；char 下标 → UTF-16 偏移区间
    let mut matcher = FuzzyMatcher::new(Config::DEFAULT);
    let mut needle_buf = Vec::new();
    let mut hay_buf = Vec::new();
    let needle = Utf32Str::new(query, &mut needle_buf);
    let mut indices = Vec::new();
    /// 打分中间态：(nucleo 分数, visible 下标, hl)。
    type Scored = Vec<(u16, usize, Vec<(u32, u32)>)>;
    let mut scored: Scored = Vec::new();
    for (j, (_, cand)) in visible.iter().enumerate() {
        indices.clear();
        let hay = Utf32Str::new(cand, &mut hay_buf);
        let Some(score) = matcher.fuzzy_indices(hay, needle, &mut indices) else {
            continue;
        };
        // 命中下标升序去重后逐个换算成单字符区间
        indices.sort_unstable();
        indices.dedup();
        let hl: Vec<(u32, u32)> = indices
            .iter()
            .map(|&ci| {
                let start = char_to_utf16(cand, ci as usize) as u32;
                let width = cand.chars().nth(ci as usize).map_or(1, char::len_utf16) as u32;
                (start, start + width)
            })
            .collect();
        scored.push((score, j, hl));
    }
    // 分数降序、同分按候选字母序；此处保留全部命中，截断交给调用方
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| visible[a.1].1.cmp(visible[b.1].1)));
    let more = scored.len() > limit;
    let hits = scored.into_iter().take(limit).map(|(_, j, hl)| (visible[j].0, hl)).collect();
    Ranked { hits, more }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_plain_literal_detects_metacharacters() {
        // 纯字母数字：字面量（宿主 fixed_strings 走 SIMD 快路径）
        assert!(is_plain_literal("OutsideFlowApplication"));
        // 空串不含任何元字符，判定为字面量（空查询在 session 侧被拦截，不到这里）
        assert!(is_plain_literal(""));
        // 集合含 `(` 与 `)`：任一出现即非字面量
        assert!(!is_plain_literal("foo("));
        assert!(!is_plain_literal("a.b"));
        assert!(!is_plain_literal(r"a\db"));
        // 其余集合字符逐个覆盖
        assert!(!is_plain_literal("a+b"));
        assert!(!is_plain_literal("a*b"));
        assert!(!is_plain_literal("a?b"));
        assert!(!is_plain_literal("[a]"));
        assert!(!is_plain_literal("{2}"));
        assert!(!is_plain_literal("a|b"));
        assert!(!is_plain_literal("a^b"));
        assert!(!is_plain_literal("x$"));
    }

    #[test]
    fn build_matcher_literal_escapes_and_flags() {
        // 字面量：literal == true，正则经 escape 后按原文匹配（元字符无特殊含义）
        let m = build_matcher("foo", true).unwrap();
        assert!(m.literal);
        assert!(m.regex.is_match("abc foo abc"));
        assert!(!m.regex.is_match("abc f-o abc"));
        // 无元字符时 escape 是恒等，验证生成的模式与 escape 一致
        assert_eq!(m.regex.as_str(), regex::escape("foo"));
        // 大小写语义不变：不敏感命中小写、敏感不命中
        let m = build_matcher("FOO", false).unwrap();
        assert!(m.literal);
        assert!(m.regex.is_match("abc foo abc"));
        let m = build_matcher("FOO", true).unwrap();
        assert!(!m.regex.is_match("abc foo abc"));
    }

    #[test]
    fn build_matcher_regex_keeps_user_semantics() {
        // 含元字符：literal == false，按用户正则原意编译（a.b 匹配 axb）
        let m = build_matcher("a.b", true).unwrap();
        assert!(!m.literal);
        assert!(m.regex.is_match("axb"), "未 escape：. 应当任意字符");
        assert!(m.regex.is_match("a.b"), ". 也匹配字面点");
        // 非法正则报错（调用方发 error，不调宿主）
        assert!(build_matcher("(", true).is_err());
    }

    #[test]
    fn rel_to_root_strips_root_and_slash() {
        assert_eq!(rel_to_root("/project/src/a.rs", "/project"), Some("src/a.rs"));
        assert_eq!(rel_to_root("/project/a.rs", "/project/"), Some("a.rs"));
        assert_eq!(rel_to_root("/other/a.rs", "/project"), None);
    }

    #[test]
    fn rel_to_root_requires_proper_prefix_boundary() {
        // 前缀撞上同名字目录：/projectx 不应被当成根 /project 的相对路径
        assert_eq!(rel_to_root("/projectx/a", "/project"), None);
        // 恰好等于根：剩余为空
        assert_eq!(rel_to_root("/project", "/project"), Some(""));
        // Windows 盘符根：宿主 to_ipc（crates/ide-core/src/ipc_path.rs）在 Windows
        // 把 `\` 统一成 `/`，本插件按 `/` 处理是安全的
        assert_eq!(rel_to_root("C:/project/a", "C:/project"), Some("a"));
    }

    #[test]
    fn is_hidden_checks_every_segment() {
        assert!(is_hidden(".env"));
        assert!(is_hidden("src/.hidden/a.rs"));
        assert!(!is_hidden("src/a.rs"));
    }

    #[test]
    fn utf16_offsets_for_cjk_and_emoji() {
        // 中文各占 1 个 UTF-16 code unit：foo 在「中文foo中文」中为 [2,5)
        assert_eq!(byte_to_utf16("中文foo中文", 6), 2);
        let re = build_matcher("foo", true).unwrap().regex;
        assert_eq!(regex_hl(&re, "中文foo中文"), vec![(2, 5)]);
        // emoji 占 2 个 code unit：ab 在「😀ab」中为 [2,4)
        assert_eq!(byte_to_utf16("😀ab", 4), 2);
        let re = build_matcher("ab", true).unwrap().regex;
        assert_eq!(regex_hl(&re, "😀ab"), vec![(2, 4)]);
    }

    #[test]
    fn char_to_utf16_counts_prefix_units() {
        assert_eq!(char_to_utf16("中文foo", 2), 2);
        assert_eq!(char_to_utf16("😀ab", 1), 2, "第 1 个 char（emoji）宽 2");
        assert_eq!(char_to_utf16("😀ab", 2), 3);
    }

    #[test]
    fn filter_grep_applies_all_three_rules() {
        let search = TextSearch {
            matches: vec![
                TextMatch {
                    location: openidea_plugin::Location {
                        path: "/project/keep/a.rs".into(),
                        range: Default::default(),
                    },
                    line: "x".into(),
                },
                TextMatch {
                    location: openidea_plugin::Location {
                        path: "/project/ghost/b.rs".into(),
                        range: Default::default(),
                    },
                    line: "x".into(),
                },
                TextMatch {
                    location: openidea_plugin::Location {
                        path: "/project/.env".into(),
                        range: Default::default(),
                    },
                    line: "x".into(),
                },
                TextMatch {
                    location: openidea_plugin::Location {
                        path: "/project/dist/a.js".into(),
                        range: Default::default(),
                    },
                    line: "x".into(),
                },
            ],
            limit_hit: false,
        };
        let allowlist: HashSet<String> = ["/project/keep/a.rs".to_string(), "/project/.env".to_string()]
            .into_iter()
            .collect();
        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        // allowlist + 隐藏文件：只剩 keep/a.rs
        let kept = filter_grep(&search, "/project", Some(&allowlist), false, &exclude);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].location.path, "/project/keep/a.rs");
        // allowlist=None（find_files 失败）：退回宿主语义，只滤隐藏
        let kept = filter_grep(&search, "/project", None, false, &exclude);
        assert_eq!(kept.len(), 3, "ghost/b.rs 与 keep/a.rs 都保留");
        // show_hidden=true：.env 回来
        let kept = filter_grep(&search, "/project", Some(&allowlist), true, &exclude);
        assert_eq!(kept.len(), 2);
    }

    #[test]
    fn filter_grep_keeps_paths_outside_root() {
        // 不在根下的路径（workspace 成员根）：退回绝对路径作键，不丢弃（设计 §5.1 第 10 步）
        let search = TextSearch {
            matches: vec![TextMatch {
                location: openidea_plugin::Location {
                    path: "/other/a.rs".into(),
                    range: Default::default(),
                },
                line: "x".into(),
            }],
            limit_hit: false,
        };
        let exclude = globset::GlobSetBuilder::new().build().unwrap();
        let kept = filter_grep(&search, "/project", None, false, &exclude);
        assert_eq!(kept.len(), 1, "根外路径不因 rel_to_root=None 被丢弃");
        let kept = filter_grep(&search, "/project", None, true, &exclude);
        assert_eq!(kept.len(), 1);
    }

    #[test]
    fn rank_files_utf16_hl_for_cjk_and_emoji() {
        // 中文候选（BMP，每字 1 个 code unit）：a 起于 UTF-16 偏移 2、r 于 4
        let candidates = vec!["中文a.rs".to_string()];
        let ranked = rank_files(&candidates, "ar", false, 10);
        assert_eq!(ranked.hits.len(), 1);
        assert_eq!(ranked.hits[0].1, vec![(2, 3), (4, 5)]);
        // emoji 候选（ astral，占 2 code unit）：a 起于偏移 2、b 于 3
        let candidates = vec!["😀ab.txt".to_string()];
        let ranked = rank_files(&candidates, "ab", false, 10);
        assert_eq!(ranked.hits.len(), 1);
        assert_eq!(ranked.hits[0].1, vec![(2, 3), (3, 4)]);
    }

    #[test]
    fn rank_files_more_flag_on_nonempty_query() {
        let candidates: Vec<String> = (0..5).map(|i| format!("f{i}.rs")).collect();
        let ranked = rank_files(&candidates, "f", false, 3);
        assert_eq!(ranked.hits.len(), 3, "非空查询也截断到 limit");
        assert!(ranked.more, "命中 5 > limit 3 → more");
        let ranked = rank_files(&candidates, "f", false, 5);
        assert!(!ranked.more);
    }

    #[test]
    fn rank_files_scores_and_tiebreaks() {
        let candidates = vec![
            "srcx/lib.rs".to_string(),
            "src/lib.rs".to_string(),
            "docs/readme.md".to_string(),
        ];
        // srclib：src/lib.rs 连贯命中应排首位
        let ranked = rank_files(&candidates, "srclib", false, 10);
        assert_eq!(ranked.hits[0].0, 1, "src/lib.rs（下标 1）应排首位");
        assert_eq!(
            ranked.hits[0].1,
            vec![(0, 1), (1, 2), (2, 3), (4, 5), (5, 6), (6, 7)],
            "s r c 跳过 / 命中 l i b"
        );
        // 同分按字母序：查询 src 时 src/lib.rs 在 srcx/lib.rs 前
        let ranked = rank_files(&candidates, "src", false, 10);
        let first = candidates[ranked.hits[0].0].as_str();
        let second = candidates[ranked.hits[1].0].as_str();
        assert_eq!((first, second), ("src/lib.rs", "srcx/lib.rs"));
        // 空查询：字母序 + 无高亮 + more 判定
        let ranked = rank_files(&candidates, "", false, 2);
        let names: Vec<&str> = ranked.hits.iter().map(|(i, _)| candidates[*i].as_str()).collect();
        assert_eq!(names, vec!["docs/readme.md", "src/lib.rs"]);
        assert!(ranked.hits.iter().all(|(_, hl)| hl.is_empty()));
        assert!(ranked.more, "3 个候选超过 limit=2");
        // dotfile 按 show_hidden
        let with_dot = vec![".env".to_string(), "a.rs".to_string()];
        assert_eq!(rank_files(&with_dot, "", false, 10).hits.len(), 1);
        assert_eq!(rank_files(&with_dot, "", true, 10).hits.len(), 2);
    }
}
