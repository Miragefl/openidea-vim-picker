//! 预览纯逻辑（设计稿 §7）：行拆分、开窗（≤200 KB 全文 / 居中行 ±300 行）、
//! 全文匹配高亮、会话内 LRU 8 预览缓存（mtime 变化即失效）。
//!
//! 全部函数不触宿主；`read_file` / `stat` 由 session 经 HostBridge 调用。

use std::collections::{HashMap, VecDeque};

use regex::Regex;

use crate::proto::PreviewHl;
use crate::search::regex_hl;

/// 大文件阈值（字节）：不超过则全文预览。
pub const BIG_FILE_BYTES: usize = 200_000;
/// 大文件时居中行两侧各取的行数（窗口 ≤ 601 行）。
pub const CONTEXT_LINES: usize = 300;
/// 预览缓存容量（会话内按路径缓存，LRU 淘汰）。
pub const CACHE_CAPACITY: usize = 8;

/// 按 `\n` 拆行并去掉行尾 `\r`；空文件没有行；结尾换行不产生空行。
pub fn split_lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<String> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();
    if text.ends_with('\n') {
        lines.pop();
    }
    lines
}

/// 开窗结果：`first` 为窗口首行的文件行号，`big` 标记大文件模式。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    /// `lines[0]` 对应的文件行号（0-based）。
    pub first: u32,
    /// 窗口内的行。
    pub lines: Vec<String>,
    /// true：大文件，仅显示居中行附近。
    pub big: bool,
}

/// 开窗（设计稿 §7）：文件 ≤ [`BIG_FILE_BYTES`] 字节发全部行（first=0，
/// big=false）；否则发居中行 ±[`CONTEXT_LINES`] 行（首尾钳位，big=true）。
/// - `text`: 全文（字节长度用于大文件判定）
/// - `all_lines`: 已拆好的全部行
/// - `center`: 需居中的行号（越界时钳到最后一行）
pub fn window(text: &str, all_lines: &[String], center: u32) -> Window {
    if text.len() <= BIG_FILE_BYTES {
        return Window { first: 0, lines: all_lines.to_vec(), big: false };
    }
    let center = (center as usize).min(all_lines.len().saturating_sub(1));
    let first = center.saturating_sub(CONTEXT_LINES);
    let end = (center + CONTEXT_LINES + 1).min(all_lines.len());
    Window { first: first as u32, lines: all_lines[first..end].to_vec(), big: true }
}

/// grep 模式窗口高亮：用同一个本地正则**只对窗口内的行**逐行 `find_iter`
/// 算出全部 `{line, col, len}`（col 为 0-based UTF-16 偏移；行号加 `first`
/// 偏移还原为文件行号，不对全文跑——16 MiB 文件连续 ↓ 不反复全文扫描）。
/// - `regex`: 当前查询的本地正则
/// - `lines`: 窗口内的行（行号 = `first` + 下标）
/// - `first`: `lines[0]` 对应的文件 0-based 行号
pub fn highlight_all(regex: &Regex, lines: &[String], first: u32) -> Vec<PreviewHl> {
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        for (start, end) in regex_hl(regex, line) {
            out.push(PreviewHl { line: first + i as u32, col: start, len: end - start });
        }
    }
    out
}

/// 预览文本缓存：按绝对路径缓存 `(mtime, 全文)`，LRU 8；`stat` 的 mtime
/// 与缓存不一致即失效。
#[derive(Default)]
pub struct PreviewCache {
    entries: HashMap<String, (Option<u64>, String)>,
    /// 访问顺序：队首最旧、队尾最新。
    order: VecDeque<String>,
}

impl PreviewCache {
    /// 空缓存。
    pub fn new() -> Self {
        Self::default()
    }

    /// 取缓存的全文；`mtime` 与缓存不一致时失效并返回 `None`。
    /// - `path`: 绝对路径
    /// - `mtime`: 当前 `stat` 的修改时间（文件系统不报时为 `None`）
    pub fn get(&mut self, path: &str, mtime: Option<u64>) -> Option<&str> {
        let fresh = self.entries.get(path).is_some_and(|(m, _)| *m == mtime);
        if !fresh {
            // mtime 变了（或缓存中没有）：作废旧内容
            self.entries.remove(path);
            self.order.retain(|p| p != path);
            return None;
        }
        // 命中：挪到队尾（最新）
        self.order.retain(|p| p != path);
        self.order.push_back(path.to_string());
        self.entries.get(path).map(|(_, t)| t.as_str())
    }

    /// 写入缓存；超过 [`CACHE_CAPACITY`] 时淘汰最旧。
    pub fn insert(&mut self, path: String, mtime: Option<u64>, text: String) {
        self.entries.insert(path.clone(), (mtime, text));
        self.order.retain(|p| p != &path);
        self.order.push_back(path.clone());
        while self.order.len() > CACHE_CAPACITY {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_lines_handles_crlf_empty_and_trailing_newline() {
        assert!(split_lines("").is_empty(), "空文件没有行");
        assert_eq!(split_lines("a\nb\nc"), vec!["a", "b", "c"]);
        assert_eq!(split_lines("a\nb\n"), vec!["a", "b"], "结尾换行不产生空行");
        assert_eq!(split_lines("a\r\nb\r\n"), vec!["a", "b"], "行尾 \\r 去掉");
        assert_eq!(split_lines("\n"), vec![""], "单个换行是一行空行");
    }

    #[test]
    fn window_full_text_below_threshold() {
        let lines = split_lines("a\nb\nc");
        let w = window("abc", &lines, 1);
        assert_eq!(w, Window { first: 0, lines: vec!["a".into(), "b".into(), "c".into()], big: false });
    }

    #[test]
    fn window_big_file_center_and_clamps() {
        // 构造 > 200 KB 的 1200 行文本
        let text: String = (0..1200).map(|i| format!("L{i:05} {}", "x".repeat(190))).collect::<Vec<_>>().join("\n");
        assert!(text.len() > BIG_FILE_BYTES);
        let lines = split_lines(&text);
        // 居中行 1000：first = 700，窗口到文件尾钳位（700..1200 共 500 行）
        let w = window(&text, &lines, 1000);
        assert_eq!(w.first, 700);
        assert_eq!(w.lines.len(), 500, "尾端钳到文件最后一行");
        assert!(w.big);
        // 居中行 10：first = 0
        let w = window(&text, &lines, 10);
        assert_eq!(w.first, 0);
        assert_eq!(w.lines.len(), 311);
        assert!(w.big);
        // 居中行越界：钳到最后一行（1199）
        let w = window(&text, &lines, 999_999);
        assert_eq!(w.first, 899);
    }

    #[test]
    fn highlight_all_reports_line_col_len() {
        let re = Regex::new("foo").unwrap();
        let lines = split_lines("fn a() {}\n中文foo中文\nfoo foo");
        let hl = highlight_all(&re, &lines, 0);
        assert_eq!(hl[0], PreviewHl { line: 1, col: 2, len: 3 }, "中文行 foo 在 UTF-16 偏移 2");
        assert_eq!(hl[1], PreviewHl { line: 2, col: 0, len: 3 });
        assert_eq!(hl[2], PreviewHl { line: 2, col: 4, len: 3 });
    }

    #[test]
    fn highlight_all_offsets_lines_by_window_first() {
        // 只对窗口内行计算，行号加 first 偏移还原为文件行号（不对全文跑）
        let re = Regex::new("foo").unwrap();
        let lines = split_lines("pad\nfoo\nfoo bar");
        let hl = highlight_all(&re, &lines, 0);
        assert_eq!(
            hl,
            vec![PreviewHl { line: 1, col: 0, len: 3 }, PreviewHl { line: 2, col: 0, len: 3 }]
        );
        // 窗口从文件行 100 起：hl.line = 100 + 窗口内下标
        let hl = highlight_all(&re, &lines[1..], 100);
        assert_eq!(
            hl,
            vec![PreviewHl { line: 100, col: 0, len: 3 }, PreviewHl { line: 101, col: 0, len: 3 }]
        );
    }

    #[test]
    fn cache_miss_when_mtime_becomes_none() {
        // stat 失败时 mtime 从 Some 变 None：与缓存不一致即失效，重读由调用方完成
        let mut cache = PreviewCache::new();
        cache.insert("/p/a".into(), Some(7), "text".into());
        assert_eq!(cache.get("/p/a", Some(7)), Some("text"));
        assert_eq!(cache.get("/p/a", None), None, "mtime 变 None 即失效");
        cache.insert("/p/a".into(), None, "text2".into());
        assert_eq!(cache.get("/p/a", None), Some("text2"));
    }

    #[test]
    fn cache_is_lru8_and_invalidated_by_mtime() {
        let mut cache = PreviewCache::new();
        // 填 8 个
        for i in 0..CACHE_CAPACITY {
            cache.insert(format!("/p/{i}"), Some(1), format!("t{i}"));
        }
        // 旧条目仍命中
        assert_eq!(cache.get("/p/0", Some(1)), Some("t0"));
        // 第 9 个进来：最旧的 /p/1 被淘汰（/p/0 刚被摸过变最新）
        cache.insert("/p/8".into(), Some(1), "t8".into());
        assert_eq!(cache.get("/p/1", Some(1)), None, "LRU 淘汰最旧");
        assert_eq!(cache.get("/p/0", Some(1)), Some("t0"));
        // mtime 变化即失效
        assert_eq!(cache.get("/p/0", Some(2)), None, "mtime 变化作废");
        // 重新写入后按新 mtime 命中
        cache.insert("/p/0".into(), Some(2), "t0'".into());
        assert_eq!(cache.get("/p/0", Some(2)), Some("t0'"));
    }
}
