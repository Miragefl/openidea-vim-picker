//! 插件设置（设计稿 §9）：`Settings::load()` 从宿主读 `showHidden` /
//! `caseMode` / `maxResults` / `filesExclude` 四项，未设置回落 schema 默认值。

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use openidea_plugin::host;

/// grep 大小写策略。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaseMode {
    /// 查询含大写才区分大小写（schema 默认）。
    #[default]
    Smart,
    /// 总是区分大小写。
    Sensitive,
    /// 从不区分大小写。
    Insensitive,
}

impl CaseMode {
    /// 按策略与当前查询解析出 `case_sensitive`。
    /// - smart：查询里出现任何大写字母才算敏感
    /// - sensitive / insensitive：固定敏感 / 不敏感
    pub fn resolve(self, query: &str) -> bool {
        match self {
            CaseMode::Sensitive => true,
            CaseMode::Insensitive => false,
            CaseMode::Smart => query.chars().any(char::is_uppercase),
        }
    }

    /// 解析设置字符串；非法值返回 `None`（调用方回落 Smart）。
    fn parse(value: &str) -> Option<CaseMode> {
        match value {
            "smart" => Some(CaseMode::Smart),
            "sensitive" => Some(CaseMode::Sensitive),
            "insensitive" => Some(CaseMode::Insensitive),
            _ => None,
        }
    }
}

/// 四项插件设置的解析结果。
#[derive(Clone, Debug)]
pub struct Settings {
    /// 是否包含隐藏文件（路径任一段以 `.` 开头）。
    pub show_hidden: bool,
    /// 大小写策略。
    pub case_mode: CaseMode,
    /// 结果条数上限（读入时钳制到 schema 范围 50–2000）。
    pub max_results: u32,
    /// `filesExclude` 编译出的 glob 集（匹配项目相对路径）。
    pub exclude: GlobSet,
}

impl Settings {
    /// 从宿主读全部设置；任何一项未设置或非法时用 schema 默认值。
    pub fn load() -> Self {
        let show_hidden = host::setting_bool("showHidden").unwrap_or(false);
        let case_mode = host::setting_string("caseMode")
            .and_then(|v| CaseMode::parse(&v))
            .unwrap_or_default();
        let max_results = host::setting_number("maxResults")
            // 四舍五入后钳到 schema 的 minimum / maximum
            .map(|n| n.round().clamp(50.0, 2000.0) as u32)
            .unwrap_or(200);
        let patterns = host::setting("filesExclude")
            .and_then(|v| serde_json::from_str::<Vec<String>>(&v).ok())
            .unwrap_or_default();
        Settings { show_hidden, case_mode, max_results, exclude: compile_exclude(&patterns) }
    }
}

/// 把 glob 模式数组编译为 [`GlobSet`]；`literal_separator(true)` 与宿主排除
/// 语义一致（单 `*` 不跨目录段，`**` 才跨）。非法模式忽略。
pub fn compile_exclude(patterns: &[String]) -> GlobSet {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        if let Ok(glob) = GlobBuilder::new(pattern).literal_separator(true).build() {
            builder.add(glob);
        }
    }
    builder.build().unwrap_or_else(|_| GlobSet::empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_mode_resolves_by_query_case() {
        // smart：小写查询不敏感，含大写敏感
        assert!(!CaseMode::Smart.resolve("foo"));
        assert!(CaseMode::Smart.resolve("Foo"));
        // sensitive / insensitive：与查询无关
        assert!(CaseMode::Sensitive.resolve("foo"));
        assert!(!CaseMode::Insensitive.resolve("FOO"));
    }

    #[test]
    fn case_mode_parse_rejects_unknown_value() {
        assert_eq!(CaseMode::parse("smart"), Some(CaseMode::Smart));
        assert_eq!(CaseMode::parse("SMART"), None, "只认小写枚举值");
    }

    #[test]
    fn exclude_set_literal_separator_and_invalid_patterns() {
        let set = compile_exclude(&["dist/**".into(), "a?c/".into(), "[".into()]);
        assert!(set.is_match("dist/a.js"), "** 跨目录段");
        assert!(set.is_match("dist/sub/b.js"));
        assert!(!set.is_match("distx/a.js"), "目录段前缀不误伤");
        assert!(set.is_match("abc/"), "? 单字符通配");
        assert_eq!(set.len(), 2, "dist/** 与 a?c/ 编译成功，非法模式 [ 被忽略");
    }
}
