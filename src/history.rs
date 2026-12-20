//! 查询历史（按模式分键存储在插件私有 storage，供 init 下发与 resume 用）。
//!
//! 每个模式一条 storage 键（`history.<mode>`），值为 JSON 字符串数组；
//! 超过 [`MAX`] 条丢最旧。读写都经 [`HostBridge`] 的 storage 通道，
//! save 失败静默（历史丢失不影响弹窗主流程）。

use crate::proto::Mode;
use crate::session::HostBridge;

/// storage 键前缀（`history.grep` / `history.files` / …）。
pub const PREFIX: &str = "history.";
/// 单模式历史条数上限（超过丢最旧）。
pub const MAX: usize = 50;

/// 某模式的历史 storage 键（`"history.grep"` 等；模式名与 wire 上的小写一致）。
pub fn key(mode: Mode) -> String {
    // 显式逐变体：与 Mode 枚举同步演进，新增变体时编译器强制补这里
    let name = match mode {
        Mode::Grep => "grep",
        Mode::Files => "files",
        Mode::Buffers => "buffers",
        Mode::Lines => "lines",
        Mode::Diagnostics => "diagnostics",
        Mode::Symbols => "symbols",
        Mode::DocSymbols => "docsymbols",
    };
    format!("{PREFIX}{name}")
}

/// 解析 storage 里存的历史（JSON 字符串数组）。
/// - `raw`: `storage_get` 读到的原文（`None`：键不存在）
/// - 返回：查询列表；非 JSON / 非数组 → 空 Vec，数组里只保留字符串元素
pub fn parse(raw: Option<String>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    // 先按 Value 数组解析（Vec<String> 对非字符串元素会整体失败，这里要求逐个过滤）
    let Ok(values) = serde_json::from_str::<Vec<serde_json::Value>>(&raw) else {
        return Vec::new();
    };
    values.into_iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()
}

/// 追加一条查询（去重末条、丢弃空串、超 [`MAX`] 丢最旧）。
/// - `list`: 当前历史（原位修改）
/// - `q`: 新查询
/// - 返回：true = 列表有变化（需要回写 storage）；false = 跳过（列表未动）
pub fn push(list: &mut Vec<String>, q: &str) -> bool {
    // 空查询与重复末条都不进历史（连按 Enter 空查询 / 同查询重查不污染）
    if q.is_empty() || list.last().map(String::as_str) == Some(q) {
        return false;
    }
    list.push(q.to_string());
    // 超上限丢最旧（FIFO）
    while list.len() > MAX {
        list.remove(0);
    }
    true
}

/// 读某模式的历史（storage → [`parse`]）。
/// - `bridge`: 宿主桥（storage 通道）
/// - `mode`: 模式（决定 storage 键）
pub fn load(bridge: &dyn HostBridge, mode: Mode) -> Vec<String> {
    parse(bridge.storage_get(&key(mode)).ok().flatten())
}

/// 写某模式的历史（serde_json 数组；storage_set 失败静默——历史丢失
/// 不影响弹窗主流程）。
/// - `bridge`: 宿主桥（storage 通道）
/// - `mode`: 模式（决定 storage 键）
/// - `list`: 要保存的列表
pub fn save(bridge: &dyn HostBridge, mode: Mode, list: &[String]) {
    // Vec<String> 序列化不会失败，unwrap_or_default 只为类型闭合
    let json = serde_json::to_string(list).unwrap_or_else(|_| "[]".into());
    let _ = bridge.storage_set(&key(mode), &json);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::Mode;
    use openidea_plugin::{Document, Error, FileStat, OpenEditor, FileProblems, Range, SymbolInfo, TextQuery, TextSearch};

    /// 内存 storage 假桥：验证 load / save 的键名与数据通道；
    /// `fail_set` 注入 storage_set 失败（save 静默测试）。
    struct MemBridge {
        storage: std::cell::RefCell<std::collections::HashMap<String, String>>,
        fail_set: bool,
    }

    impl MemBridge {
        fn new() -> Self {
            Self { storage: std::cell::RefCell::new(std::collections::HashMap::new()), fail_set: false }
        }
    }

    impl crate::session::HostBridge for MemBridge {
        fn search_text(&self, _query: &TextQuery, _limit: u32) -> Result<TextSearch, Error> {
            Err(Error::Failed("unused".into()))
        }
        fn read_file(&self, path: &str) -> Result<String, Error> {
            Err(Error::NotFound(path.into()))
        }
        fn stat(&self, path: &str) -> Result<FileStat, Error> {
            Err(Error::NotFound(path.into()))
        }
        fn open_location(&self, _path: &str, _line: u32, _column: u32) -> Result<(), Error> {
            Ok(())
        }
        fn open_editors(&self) -> Result<Vec<OpenEditor>, Error> {
            Err(Error::NotFound("mock".into()))
        }
        fn problems(&self, _path: Option<&str>) -> Result<Vec<FileProblems>, Error> {
            Err(Error::NotFound("mock".into()))
        }
        fn symbols(&self, _query: &str, _limit: u32) -> Result<Vec<SymbolInfo>, Error> {
            Err(Error::NotFound("mock".into()))
        }
        fn open_editor(&self, _path: &str, _selection: Option<Range>) -> Result<(), Error> {
            Ok(())
        }
        fn document(&self, _path: &str) -> Result<Document, Error> {
            Err(Error::NotFound("mock".into()))
        }
        fn storage_get(&self, key: &str) -> Result<Option<String>, Error> {
            Ok(self.storage.borrow().get(key).cloned())
        }
        fn storage_set(&self, key: &str, value: &str) -> Result<(), Error> {
            if self.fail_set {
                return Err(Error::Failed("storage full".into()));
            }
            self.storage.borrow_mut().insert(key.into(), value.into());
            Ok(())
        }
    }

    #[test]
    fn key_prefixes_mode_lowercase() {
        assert_eq!(key(Mode::Grep), "history.grep");
        assert_eq!(key(Mode::Files), "history.files");
        assert_eq!(key(Mode::Buffers), "history.buffers");
        assert_eq!(key(Mode::Lines), "history.lines");
        assert_eq!(key(Mode::Diagnostics), "history.diagnostics");
        assert_eq!(key(Mode::Symbols), "history.symbols");
        assert_eq!(key(Mode::DocSymbols), "history.docsymbols");
    }

    #[test]
    fn push_appends_and_dedups_tail() {
        let mut list = vec!["a".into(), "b".into()];
        assert!(push(&mut list, "c"), "新查询追加");
        assert_eq!(list, vec!["a", "b", "c"]);
        assert!(!push(&mut list, "c"), "与末条相同跳过");
        assert_eq!(list, vec!["a", "b", "c"], "跳过时列表不变");
    }

    #[test]
    fn push_rejects_empty_query() {
        let mut list = vec!["a".into()];
        assert!(!push(&mut list, ""), "空串跳过");
        assert_eq!(list, vec!["a"]);
    }

    #[test]
    fn push_evicts_oldest_beyond_max() {
        let mut list: Vec<String> = (0..MAX).map(|i| format!("q{i}")).collect();
        assert!(push(&mut list, "new"));
        assert_eq!(list.len(), MAX, "超上限丢最旧后长度不变");
        assert_eq!(list.last().map(String::as_str), Some("new"));
        assert_eq!(list.first().map(String::as_str), Some("q1"), "最旧的 q0 被丢弃");
    }

    #[test]
    fn parse_keeps_only_string_elements() {
        assert_eq!(parse(None), Vec::<String>::new(), "None → 空");
        assert_eq!(parse(Some(r#"["a","b"]"#.into())), vec!["a", "b"]);
        assert_eq!(parse(Some("not json".into())), Vec::<String>::new(), "非 JSON → 空");
        assert_eq!(parse(Some(r#"{"x":1}"#.into())), Vec::<String>::new(), "JSON 非数组 → 空");
        assert_eq!(parse(Some(r#"[1,"a",null,"b"]"#.into())), vec!["a", "b"], "非字符串元素丢弃");
    }

    #[test]
    fn load_and_save_roundtrip_via_storage() {
        let bridge = MemBridge::new();
        assert_eq!(load(&bridge, Mode::Grep), Vec::<String>::new(), "未存储 → 空");
        save(&bridge, Mode::Grep, &["foo".into(), "bar".into()]);
        assert_eq!(load(&bridge, Mode::Grep), vec!["foo", "bar"]);
        // 各模式互不串键
        assert_eq!(load(&bridge, Mode::Files), Vec::<String>::new());
    }

    #[test]
    fn save_failure_is_silent() {
        let bridge = MemBridge { fail_set: true, ..MemBridge::new() };
        save(&bridge, Mode::Grep, &["x".into()]);
        // 不 panic 即为通过（storage_set 失败静默）
    }
}
