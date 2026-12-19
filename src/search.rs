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
/// - `whole_word`: true 时本地正则包一层 `\b`（`\b` + 编译目标 + `\b`）：
///   字面量仍经 `regex::escape`、正则仍按原样；[`Matcher::literal`] 保持
///   原值——宿主侧的整词语义由 `TextQuery.whole_word` 承担，本地侧由边界
///   正则承担，两侧一致
/// - 返回：[`Matcher`]；非法正则报错（调用方发 `error`，不调宿主）
pub fn build_matcher(q: &str, case_sensitive: bool, whole_word: bool) -> Result<Matcher, regex::Error> {
    let literal = is_plain_literal(q);
    let pattern = if literal { regex::escape(q) } else { q.to_string() };
    // 整词匹配：正则单词边界包住原编译目标（字面量已 escape，\b 不会被转义）
    let pattern = if whole_word { format!(r"\b{pattern}\b") } else { pattern };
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

/// 精确子序列预检（G1）：`needle` 是否为 `haystack` 的子序列。
/// - `fold_case = true`：双方按 ASCII 大小写折叠后比较（路径几乎全 ASCII，
///   非 ASCII 字符按原样比较）
/// - `fold_case = false`：区分大小写逐字符比较
///
/// 预检是精确子序列判断，nucleo 预过滤是启发式——nucleo 0.3.1 的
/// `should have been caught by prefilter` panic 触发条件正是「预过滤放行但
/// setup 判定不匹配」；子序列是 fuzzy match 的必要条件，故预检通过后 setup
/// 不可能失败、nucleo 必然正常返回，预检不通过的候选直接跳过 nucleo（该
/// 候选本就必然不匹配，与 nucleo 返回 None 等价，语义不变）。
fn is_subsequence(haystack: &str, needle: &str, fold_case: bool) -> bool {
    let fold = |c: char| if fold_case { c.to_ascii_lowercase() } else { c };
    let mut hay = haystack.chars().map(fold);
    // 双指针：needle 每个字符都在 haystack 剩余部分中按序找得到 → 是子序列
    for n in needle.chars().map(fold) {
        if !hay.any(|h| h == n) {
            return false;
        }
    }
    true
}

/// lines 模式的候选行数上限：超过则只打分前 [`RANK_LINES_CAP`] 行
/// （大文件逐行 nucleo 打分太慢，页面附「仅搜索前 N 行」提示）。
pub const RANK_LINES_CAP: usize = 50_000;

/// files 模式打分排序（设计稿 §5.2）：
/// - 先按 `show_hidden` 滤掉 dotfile（`filesExclude` 在建会话时已滤）
/// - 剩余候选按字母序排好后交给 [`rank_strings`]（打分 / 截断 / more 同核）
/// - `candidates`: 项目相对路径候选（filesExclude 已滤）
/// - `query`: 当前输入
/// - `show_hidden`: 是否包含 dotfile 候选
/// - `limit`: maxResults，用于 more 判定
pub fn rank_files(candidates: &[String], query: &str, show_hidden: bool, limit: usize) -> Ranked {
    // 记录 (原始下标, 相对路径引用)：dotfile 按 show_hidden 滤；返回下标始终
    // 指向原始 candidates，调用方据此取路径。排序 / 打分全程持引用（R6/L2：
    // 不再克隆候选字符串——50k 候选每次查询约省 2 MB 分配）
    let mut visible: Vec<(usize, &str)> = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| show_hidden || !is_hidden(c))
        .map(|(i, c)| (i, c.as_str()))
        .collect();
    if visible.is_empty() {
        return Ranked { hits: Vec::new(), more: false };
    }
    // 候选先按字母序排好（稳定排序）：空查询按此序返回，非空查询同分并列也依赖它
    visible.sort_by(|a, b| a.1.cmp(b.1));
    // 打分键引用切片：与传入顺序一一对应，下标经 visible 映射回原始 candidates
    let keys: Vec<&str> = visible.iter().map(|(_, k)| *k).collect();
    let ranked = rank_refs(&keys, query, limit);
    Ranked {
        hits: ranked.hits.into_iter().map(|(j, hl)| (visible[j].0, hl)).collect(),
        more: ranked.more,
    }
}

/// 通用字符串候选打分排序（buffers / diagnostics / symbols 等模式共用，也是
/// [`rank_files`] 的打分入口）：内部只收集 `&str` 引用视图（R6：零克隆），
/// 打分核心在 [`rank_refs`]。
/// - 空查询：保持传入顺序取前 `limit`，无高亮（调用方传入前已排好序，或顺序
///   本身有语义——buffers 的标签页序）
/// - 非空查询：nucleo `fuzzy_indices` 打分，分数降序、同分按候选字母序
/// - `more` = 命中数（空查询为候选总数）超过 `limit`
pub fn rank_strings(candidates: &[String], query: &str, limit: usize) -> Ranked {
    let keys: Vec<&str> = candidates.iter().map(String::as_str).collect();
    rank_refs(&keys, query, limit)
}

/// [`rank_strings`] / [`rank_files`] 的引用打分核心：候选以 `&str` 视图参与
/// 打分（零克隆），语义与旧实现完全一致。
/// - 空查询：保持传入顺序取前 `limit`，无高亮
/// - 非空查询：nucleo 打分，分数降序、同分按候选字母序（`keys` 传入前已排好）
/// - `more` = 命中数（空查询为候选总数）超过 `limit`
/// - `keys`: 候选键切片（空查询依赖传入顺序，非空查询的字母序并列也依赖它）
fn rank_refs(keys: &[&str], query: &str, limit: usize) -> Ranked {
    if keys.is_empty() {
        return Ranked { hits: Vec::new(), more: false };
    }
    if query.is_empty() {
        // 空查询：传入顺序截断，hl 为空
        let hits = (0..keys.len().min(limit)).map(|i| (i, Vec::new())).collect();
        return Ranked { hits, more: keys.len() > limit };
    }
    let mut scored = score_candidates(keys, query, true);
    // 分数降序、同分按候选字母序；保留全部命中，截断在下方统一做
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| keys[a.1].cmp(keys[b.1])));
    let more = scored.len() > limit;
    let hits = scored.into_iter().take(limit).map(|(_, j, hl)| (j, hl)).collect();
    Ranked { hits, more }
}

/// lines 模式打分排序：候选下标即 0-based 行号。
/// - 非空查询：nucleo 打分，分数降序、同分行号升序
/// - 行数超过 [`RANK_LINES_CAP`] 时只打分前 50_000 行（下标即真实行号，尾部
///   截断不影响命中下标的含义）
/// - 返回：([`Ranked`], true = 候选被截断，调用方据此置页脚 note)
pub fn rank_lines(lines: &[String], query: &str, limit: usize) -> (Ranked, bool) {
    let truncated = lines.len() > RANK_LINES_CAP;
    let scope = if truncated { &lines[..RANK_LINES_CAP] } else { lines };
    if query.is_empty() {
        // 空查询：行序截断（lines 模式空查询不走打分，此处为防御性支持）
        let hits = (0..scope.len().min(limit)).map(|i| (i, Vec::new())).collect();
        return (Ranked { hits, more: scope.len() > limit }, truncated);
    }
    // 引用视图交给打分核心（R6：打分期间不再克隆行文本；仅引用数组本身分配）
    let refs: Vec<&str> = scope.iter().map(String::as_str).collect();
    let mut scored = score_candidates(&refs, query, false);
    // 分数降序、同分行号升序（行号即候选下标；与文件行号语义一致）
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let more = scored.len() > limit;
    let hits = scored.into_iter().take(limit).map(|(_, j, hl)| (j, hl)).collect();
    (Ranked { hits, more }, truncated)
}

/// 打分中间态：(nucleo 分数, 候选下标, hl)。
type Scored = Vec<(u16, usize, Vec<(u32, u32)>)>;

/// nucleo 打分核心（[`rank_refs`] / [`rank_lines`] 共用）：对每个候选做
/// 子序列预检 + 模糊打分，返回按候选顺序的 `(score, 下标, hl)`；排序与截断
/// 交给调用方。
/// - `candidates`: 候选的引用视图（R6：调用方不再克隆字符串）
/// - `paths`: true 用 `match_paths` 配置（路径分隔符加分，files / buffers 的
///   路径键）；false 用默认配置（行文本、消息等非路径文本）
/// - `query`: 非空查询（空查询由调用方提前拦截）
fn score_candidates(candidates: &[&str], query: &str, paths: bool) -> Scored {
    // nucleo 0.3.1 崩溃规避（真机验收第二轮修正，IDE 日志 6 次 panic）：该版本
    // 在 Config::DEFAULT（ignore_case=true）下，含大写字母的 needle 遇「ASCII
    // 候选含该序列（大小写混合）」会触发 fuzzy_optimal.rs:37 的
    // `should have been caught by prefilter` 断言 → WASM 陷阱 → 插件实例重启、
    // 会话丢失、页面假死。本地探针穷举证明：ignore_case=false（原样 needle）
    // 与「needle 全小写 + ignore_case=true」均 0 panic，故 fzf smart-case 在此
    // 自己实现：查询含大写 → needle 原样 + 大小写敏感；查询全小写 → 不敏感
    // （needle 无大写，安全）。Config 含私有字段，struct-update 语法不可
    // 用，用 mut + 赋值改写 ignore_case。
    let mut cfg = if paths { Config::DEFAULT.match_paths() } else { Config::DEFAULT };
    if query.chars().any(char::is_uppercase) {
        cfg.ignore_case = false;
    }
    // G1 预检的折叠开关与 nucleo 的 ignore_case 同源；Config 随后 move 进
    // matcher，先取出留用
    let fold_case = cfg.ignore_case;
    let mut matcher = FuzzyMatcher::new(cfg);
    let mut needle_buf = Vec::new();
    let mut hay_buf = Vec::new();
    let needle = Utf32Str::new(query, &mut needle_buf);
    let mut indices = Vec::new();
    let mut scored: Scored = Vec::new();
    for (j, cand) in candidates.iter().enumerate() {
        // G1 预检（精确子序列，smart-case 规则与 nucleo ignore_case 一致：含
        // 大写敏感、全小写折叠）：预过滤放行但 setup 判定不匹配正是 nucleo
        // 0.3.1 prefilter panic 的触发条件，预检不通过直接跳过 nucleo（语义
        // 等价于返回 None）
        if !is_subsequence(cand, query, fold_case) {
            continue;
        }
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
    scored
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 确定性伪随机（G2）：64 位 LCG（Numerical Recipes 参数），固定种子可
    /// 复现；仅测试采样用，不新增依赖。
    struct Lcg(u64);

    impl Lcg {
        /// 推进状态并返回一个原始伪随机 u64（丢弃低 16 位：LCG 低位周期短）。
        fn next_u64(&mut self) -> u64 {
            self.0 =
                self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            self.0 >> 16
        }

        /// 返回 `[0, n)` 的伪随机数（`n > 0`）。
        fn below(&mut self, n: u64) -> u64 {
            self.next_u64() % n
        }
    }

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
        let m = build_matcher("foo", true, false).unwrap();
        assert!(m.literal);
        assert!(m.regex.is_match("abc foo abc"));
        assert!(!m.regex.is_match("abc f-o abc"));
        // 无元字符时 escape 是恒等，验证生成的模式与 escape 一致
        assert_eq!(m.regex.as_str(), regex::escape("foo"));
        // 大小写语义不变：不敏感命中小写、敏感不命中
        let m = build_matcher("FOO", false, false).unwrap();
        assert!(m.literal);
        assert!(m.regex.is_match("abc foo abc"));
        let m = build_matcher("FOO", true, false).unwrap();
        assert!(!m.regex.is_match("abc foo abc"));
    }

    #[test]
    fn build_matcher_regex_keeps_user_semantics() {
        // 含元字符：literal == false，按用户正则原意编译（a.b 匹配 axb）
        let m = build_matcher("a.b", true, false).unwrap();
        assert!(!m.literal);
        assert!(m.regex.is_match("axb"), "未 escape：. 应当任意字符");
        assert!(m.regex.is_match("a.b"), ". 也匹配字面点");
        // 非法正则报错（调用方发 error，不调宿主）
        assert!(build_matcher("(", true, false).is_err());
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
        let re = build_matcher("foo", true, false).unwrap().regex;
        assert_eq!(regex_hl(&re, "中文foo中文"), vec![(2, 5)]);
        // emoji 占 2 个 code unit：ab 在「😀ab」中为 [2,4)
        assert_eq!(byte_to_utf16("😀ab", 4), 2);
        let re = build_matcher("ab", true, false).unwrap().regex;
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

    #[test]
    fn rank_files_no_panic_on_uppercase_needles() {
        // N1 回归（真机验收第二轮）：nucleo 0.3.1 在 Config::DEFAULT
        // （ignore_case=true）下，含大写字母的 needle 遇「ASCII 候选含该序列
        // （大小写混合）」触发 fuzzy_optimal.rs:37 的 `should have been caught
        // by prefilter` 断言 panic——WASM 陷阱让插件实例重启、会话丢失、页面
        // 假死（IDE 日志 6 次崩溃）。本地探针穷举证明 ignore_case=false 与
        // 全小写 needle 均 0 panic。`aB` vs `baAB.txt`、`aa/B` vs `aa/bB.txt`
        // 是实测必 panic 组合；`aA`/`AA`/`OutsideFlowApplication`/`ofa` 为
        // 验收冒烟 needle（含中文路径候选一并覆盖）。
        let candidates = vec![
            "baAB.txt".to_string(),
            "aa/bB.txt".to_string(),
            "src/OutsideFlowApplication.java".to_string(),
            "src/aA/b.txt".to_string(),
            "docs/AA.md".to_string(),
            "src/中文aB.txt".to_string(),
        ];
        for q in ["aB", "aa/B", "aA", "AA", "OutsideFlowApplication", "ofa"] {
            // 旧配置在此 panic；修复后必须安全返回且结果合理（候选确含序列）
            let ranked = rank_files(&candidates, q, false, 10);
            assert!(!ranked.hits.is_empty(), "q={q} 应有命中（候选含该序列）");
        }
    }

    #[test]
    fn rank_files_random_pairs_never_panic() {
        // G2 随机回归（nucleo 0.3.1 prefilter panic）：确定性 LCG 生成 20000 组
        // (needle, haystack)，字母表 a b A B c C / . _ - 0 1 混合大小写与路径
        // 元字符，needle 长 1–12、haystack 长 0–60（多段拼成路径样）——混合
        // 大小写让含大写 needle（敏感分支）与全小写 needle（折叠分支）两条
        // smart-case 路径都被覆盖；断言 rank_files 对每组不 panic（panic 即测试
        // 失败）。G1 预检（精确子序列）在结构上保证 fuzzy_indices 不会再触发
        // 「预过滤放行但 setup 判定不匹配」断言。
        const ALPHABET: [char; 12] = ['a', 'b', 'A', 'B', 'c', 'C', '/', '.', '_', '-', '0', '1'];
        let mut rng = Lcg(0x9E37_79B9_7F4A_7C15);
        for _ in 0..20_000 {
            // needle：长 1–12
            let needle_len = 1 + rng.below(12) as usize;
            let needle: String = (0..needle_len)
                .map(|_| ALPHABET[rng.below(ALPHABET.len() as u64) as usize])
                .collect();
            // haystack：多段拼成路径样，总长 0–60（含空串边界）
            let mut hay = String::new();
            if rng.below(64) != 0 {
                loop {
                    let seg_len = 1 + rng.below(9) as usize;
                    for _ in 0..seg_len {
                        hay.push(ALPHABET[rng.below(ALPHABET.len() as u64) as usize]);
                    }
                    if hay.len() >= 60 || rng.below(3) == 0 {
                        break;
                    }
                    hay.push('/'); // 段间分隔
                }
                hay.truncate(60); // 兜底：字母表全 ASCII 单字节，字节截断安全
            }
            let show_hidden = rng.below(2) == 0;
            let _ = rank_files(std::slice::from_ref(&hay), &needle, show_hidden, 10);
        }
    }

    #[test]
    fn rank_files_directed_panic_pairs_safe() {
        // G2 定向回归：真机实测触发 prefilter panic 的组合（N1 靠 smart-case
        // 自实现规避，G1 预检后从结构上不可能再进 fuzzy_indices）；第三组为
        // 线上崩溃日志的真实路径形态。命中非空断言顺带锁定「候选确含精确
        // 子序列 → 预检放行 → 正常打分」路径
        let cases = [
            ("aB", "baAB"),
            ("aa/B", "aa/bB"),
            (
                "OutsideFlowApplication",
                "yd-cloud-parking-outside-flow/src/main/java/com/parking/OutsideFlowApplication.java",
            ),
        ];
        for (needle, hay) in cases {
            let ranked = rank_files(&[hay.to_string()], needle, false, 10);
            assert!(!ranked.hits.is_empty(), "needle={needle:?} 应命中（候选含精确子序列）");
        }
    }

    #[test]
    fn rank_strings_keeps_input_order_on_empty_query() {
        // 空查询：保持传入顺序（调用方已排好序，或顺序本身有语义——buffers 的标签页序）
        let candidates = vec!["b.txt".to_string(), "a.txt".to_string()];
        let ranked = rank_strings(&candidates, "", 10);
        let names: Vec<&str> = ranked.hits.iter().map(|(i, _)| candidates[*i].as_str()).collect();
        assert_eq!(names, vec!["b.txt", "a.txt"], "空查询不重排");
        assert!(ranked.hits.iter().all(|(_, hl)| hl.is_empty()), "空查询无高亮");
        assert!(!ranked.more);
        // more 判定：候选数超过 limit
        let ranked = rank_strings(&candidates, "", 1);
        assert_eq!(ranked.hits.len(), 1);
        assert!(ranked.more);
        // 空候选：空结果
        assert_eq!(rank_strings(&[], "x", 10), Ranked { hits: Vec::new(), more: false });
    }

    #[test]
    fn rank_strings_scores_and_tiebreaks_like_files() {
        // 非空查询与 rank_files 同核：nucleo 分数降序、同分按候选字母序、UTF-16 hl
        let candidates = vec!["src/lib.rs".to_string(), "srcx/lib.rs".to_string()];
        let ranked = rank_strings(&candidates, "srclib", 10);
        assert_eq!(ranked.hits[0].0, 0, "src/lib.rs 连贯命中排首位");
        assert_eq!(
            ranked.hits[0].1,
            vec![(0, 1), (1, 2), (2, 3), (4, 5), (5, 6), (6, 7)],
            "s r c 跳过 / 命中 l i b"
        );
        // 截断与 more：命中 2 > limit 1
        let ranked = rank_strings(&candidates, "s", 1);
        assert_eq!(ranked.hits.len(), 1);
        assert!(ranked.more);
    }

    #[test]
    fn rank_lines_tiebreaks_by_line_number() {
        // 三行同文本同分：按行号升序返回（稳定排序）
        let lines = vec!["zzfoo".to_string(), "zzfoo".to_string(), "zzfoo".to_string()];
        let (ranked, truncated) = rank_lines(&lines, "foo", 10);
        assert!(!truncated);
        assert_eq!(ranked.hits.iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![0, 1, 2], "同分行号升序");
        assert!(
            ranked.hits.iter().all(|(_, hl)| *hl == vec![(2, 3), (3, 4), (4, 5)]),
            "hl 落在行内命中处（逐字符区间）"
        );
    }

    #[test]
    fn rank_lines_scores_before_line_number() {
        // 分数优先于行号：更连贯的命中（行 1）排在更散的命中（行 0）前
        let lines = vec!["f-o-o".to_string(), "foo".to_string()];
        let (ranked, _) = rank_lines(&lines, "foo", 10);
        assert_eq!(ranked.hits[0].0, 1, "连贯命中 foo 排首位");
        // 截断到 limit：more 判定
        let (ranked, _) = rank_lines(&lines, "o", 1);
        assert_eq!(ranked.hits.len(), 1);
        assert!(ranked.more);
    }

    #[test]
    fn rank_lines_truncates_beyond_50k() {
        // 行数超过 50_000：只打分前 50_000 行并返回截断标志
        let mut lines = vec!["foo".to_string()];
        lines.extend(std::iter::repeat_n(String::new(), 50_000));
        assert_eq!(lines.len(), 50_001);
        let (ranked, truncated) = rank_lines(&lines, "foo", 10);
        assert!(truncated, "超过 50000 行报截断");
        assert_eq!(ranked.hits, vec![(0, vec![(0, 1), (1, 2), (2, 3)])], "只有前 50000 行参与打分");
        // 恰好 50000 行：不截断
        let lines: Vec<String> =
            (0..50_000).map(|i| if i == 0 { "foo".into() } else { String::new() }).collect();
        let (ranked, truncated) = rank_lines(&lines, "foo", 10);
        assert!(!truncated);
        assert_eq!(ranked.hits.len(), 1);
    }

    #[test]
    fn build_matcher_whole_word_wraps_boundaries() {
        // 整词：\bfoo\b 对 "foobar" 不命中、对 "foo bar" 与 "a foo b" 命中；
        // literal 快路径标志保持原值（宿主侧语义由 TextQuery.whole_word 承担）
        let m = build_matcher("foo", true, true).unwrap();
        assert!(m.literal);
        assert_eq!(regex_hl(&m.regex, "foobar"), Vec::new(), "词内前缀不高亮");
        assert_eq!(regex_hl(&m.regex, "foo bar"), vec![(0, 3)]);
        assert_eq!(regex_hl(&m.regex, "a foo b"), vec![(2, 5)]);
        // 正则查询同样只加边界、不 escape（用户正则语义保持）
        let m = build_matcher("a.b", true, true).unwrap();
        assert!(!m.literal);
        assert!(m.regex.is_match("axb"));
        // 关闭整词：与原行为一致（foobar 内的 foo 也命中）
        let m = build_matcher("foo", true, false).unwrap();
        assert_eq!(regex_hl(&m.regex, "foobar"), vec![(0, 3)]);
        // 非法正则仍报错
        assert!(build_matcher("(", true, true).is_err());
    }

    #[test]
    fn rank_files_smart_case_matches_fzf_semantics() {
        // 含大写查询：大小写敏感；全小写查询：不敏感（fzf smart-case 自实现）
        let candidates =
            vec!["src/OutsideFlowApplication.java".to_string(), "src/ofa/util.rs".to_string()];
        // "OFA" 敏感：OutsideFlowApplication 含精确子序列 O-F-A → 命中该候选
        let ranked = rank_files(&candidates, "OFA", false, 10);
        assert_eq!(
            ranked.hits.iter().map(|(i, _)| candidates[*i].as_str()).collect::<Vec<_>>(),
            vec!["src/OutsideFlowApplication.java"],
            "OFA 不命中全小写候选 src/ofa/util.rs（敏感）"
        );
        // 敏感查询无精确子序列 → 0 命中（穷举证明该配置 0 panic）
        assert!(rank_files(&candidates, "Xyz", false, 10).hits.is_empty());
        // "ofa" 全小写：不敏感，两个候选都命中
        assert_eq!(rank_files(&candidates, "ofa", false, 10).hits.len(), 2);
    }
}
