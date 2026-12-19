//! Problems 视图诊断的扁平化（diagnostics 模式的数据准备）。
//!
//! 宿主 `problems` 按 (文件, source) 分组返回 `FileProblems`；本模块把它
//! 拆成一行一条的 [`FlatProblem`]，按 (severity, path, line, col) 排序——
//! 与 IDE Problems 视图的排序直觉一致（error 最前、同档按路径行号）。

/// 扁平化后的一条诊断（一行一条，diagnostics 模式的结果行数据源）。
pub struct FlatProblem {
    /// 文件绝对路径（来自 `FileProblems.path`）。
    pub path: String,
    /// 起 0-based 行号。
    pub line: u32,
    /// 起 0-based UTF-16 列。
    pub col: u32,
    /// 止 0-based 行号。
    pub end_line: u32,
    /// 严重级别（决定排序档位与页面着色）。
    pub severity: openidea_plugin::Severity,
    /// 诊断说明。
    pub message: String,
    /// 产生诊断的工具（`FileProblems.source`，如 `rustc` / `clippy`）。
    pub source: String,
}

/// severity 的排序档位：error 0、warning 1、info 2、hint 3（数值越小越靠前）。
pub fn severity_rank(s: &openidea_plugin::Severity) -> u8 {
    match s {
        openidea_plugin::Severity::Error => 0,
        openidea_plugin::Severity::Warning => 1,
        openidea_plugin::Severity::Info => 2,
        openidea_plugin::Severity::Hint => 3,
    }
}

/// 把按文件分组的诊断拆成一行一条并排序。
/// - `file_problems`: 宿主 `problems` 的原始分组结果
/// - `filter_abs`: 只保留该绝对路径的文件（`None`：全量）
/// - 返回：按 `(severity_rank, path 字母序, line, col)` 升序的扁平列表
pub fn flatten(file_problems: Vec<openidea_plugin::FileProblems>, filter_abs: Option<&str>) -> Vec<FlatProblem> {
    let mut flat: Vec<FlatProblem> = Vec::new();
    for group in file_problems {
        // filter_abs 指定时只保留目标文件的分组（路径精确匹配）
        if let Some(target) = filter_abs
            && group.path != target
        {
            continue;
        }
        for d in &group.diagnostics {
            flat.push(FlatProblem {
                path: group.path.clone(),
                line: d.range.start.line,
                col: d.range.start.character,
                end_line: d.range.end.line,
                severity: d.severity,
                message: d.message.clone(),
                source: group.source.clone(),
            });
        }
    }
    // Problems 视图直觉排序：error 最前，同档按路径、行号、列
    flat.sort_by(|a, b| {
        (
            severity_rank(&a.severity),
            a.path.as_str(),
            a.line,
            a.col,
        )
            .cmp(&(
                severity_rank(&b.severity),
                b.path.as_str(),
                b.line,
                b.col,
            ))
    });
    flat
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::{Diagnostic, Position, Range, Severity};

    /// 构造一条 FileProblems（一个文件、一个 source、若干诊断）。
    fn problems_of(path: &str, source: &str, items: &[(u32, u32, Severity, &str)]) -> openidea_plugin::FileProblems {
        openidea_plugin::FileProblems {
            path: path.into(),
            source: source.into(),
            diagnostics: items
                .iter()
                .map(|&(line, col, severity, msg)| {
                    Diagnostic::new(Range::new(Position::new(line, col), Position::new(line, col + 1)), severity, msg)
                })
                .collect(),
        }
    }

    #[test]
    fn severity_rank_orders_error_first() {
        assert_eq!(severity_rank(&Severity::Error), 0);
        assert_eq!(severity_rank(&Severity::Warning), 1);
        assert_eq!(severity_rank(&Severity::Info), 2);
        assert_eq!(severity_rank(&Severity::Hint), 3);
    }

    #[test]
    fn flatten_flats_all_sources_and_sorts_by_severity() {
        // 三种 severity 混排：error 在前，warning、info 依次
        let input = vec![
            problems_of("/p/b.rs", "rustc", &[(5, 0, Severity::Info, "info msg")]),
            problems_of("/p/a.rs", "clippy", &[(9, 2, Severity::Error, "err msg")]),
            problems_of("/p/a.rs", "rustc", &[(3, 1, Severity::Warning, "warn msg")]),
        ];
        let flat = flatten(input, None);
        assert_eq!(flat.len(), 3);
        assert_eq!(
            (flat[0].path.as_str(), flat[0].severity, flat[0].line),
            ("/p/a.rs", Severity::Error, 9),
            "error 最前"
        );
        assert_eq!((flat[1].path.as_str(), flat[1].severity), ("/p/a.rs", Severity::Warning));
        assert_eq!((flat[2].path.as_str(), flat[2].severity), ("/p/b.rs", Severity::Info));
        // 字段映射：line / col / end_line / message / source 来自 FileProblems.source
        assert_eq!((flat[0].col, flat[0].end_line, flat[0].message.as_str(), flat[0].source.as_str()), (2, 9, "err msg", "clippy"));
    }

    #[test]
    fn flatten_same_severity_sorts_by_path_then_line() {
        // 同 severity：先按路径字母序，同路径按行号
        let input = vec![
            problems_of("/p/z.rs", "s", &[(1, 0, Severity::Warning, "z1")]),
            problems_of("/p/a.rs", "s", &[(7, 0, Severity::Warning, "a7")]),
            problems_of("/p/a.rs", "s", &[(2, 0, Severity::Warning, "a2")]),
        ];
        let flat = flatten(input, None);
        let keys: Vec<(&str, u32)> = flat.iter().map(|f| (f.message.as_str(), f.line)).collect();
        assert_eq!(keys, vec![("a2", 2), ("a7", 7), ("z1", 1)]);
    }

    #[test]
    fn flatten_filter_keeps_only_target_file() {
        let input = vec![
            problems_of("/p/a.rs", "s", &[(1, 0, Severity::Error, "a")]),
            problems_of("/p/b.rs", "s", &[(2, 0, Severity::Error, "b")]),
        ];
        let flat = flatten(input, Some("/p/b.rs"));
        assert_eq!(flat.len(), 1, "filter_abs 只留目标文件");
        assert_eq!(flat[0].path, "/p/b.rs");
        assert_eq!(flat[0].message, "b");
    }

    #[test]
    fn flatten_empty_input_is_empty() {
        assert!(flatten(Vec::new(), None).is_empty());
        // 有分组但 diagnostics 为空：不产生条目
        let flat = flatten(vec![problems_of("/p/a.rs", "s", &[])], None);
        assert!(flat.is_empty());
    }
}
