//! buffers 的最近使用（MRU）顺序（设计稿 §9.2）。
//!
//! `editor-focused` 事件把聚焦过的文件路径记进插件私有 storage（键 [`KEY`]，
//! JSON 绝对路径数组，最新在前，超过 [`MAX`] 条丢最旧）。实例空闲会被回收，
//! 表必须落 storage。buffers 建会话时用 [`sort_editors`] 把打开编辑器按
//! MRU 排序、当前文件排最后（Telescope `sort_lastused`）。读写都经
//! [`HostBridge`] 的 storage 通道，save 失败静默（顺序丢失不影响主流程）。

use crate::session::HostBridge;

/// MRU 表的 storage 键。
pub const KEY: &str = "mru";
/// MRU 条数上限（超过丢最旧）。
pub const MAX: usize = 200;

/// 解析 storage 里存的 MRU 表（JSON 绝对路径数组，最新在前）。
/// - `raw`: `storage_get` 读到的原文（`None`：键不存在）
/// - 返回：路径列表；非 JSON / 非数组 → 空 Vec，数组里只保留字符串元素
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

/// 记一次聚焦：已在表中移到最前，否则前插；超过 [`MAX`] 丢最旧。
/// - `list`: 当前 MRU 表（原位修改）
/// - `path`: 聚焦文件的绝对路径
/// - 返回：true = 列表有变化（需要回写 storage）；false = 跳过（空路径 /
///   已在最前，列表未动）
pub fn touch(list: &mut Vec<String>, path: &str) -> bool {
    // 空路径（无文件编辑器等）：不进表
    if path.is_empty() {
        return false;
    }
    match list.iter().position(|p| p == path) {
        // 已在最前：列表未动，无需回写
        Some(0) => false,
        // 已在表中：摘出移到最前
        Some(pos) => {
            let p = list.remove(pos);
            list.insert(0, p);
            true
        }
        // 新路径：前插；超上限丢最旧
        None => {
            list.insert(0, path.to_string());
            while list.len() > MAX {
                list.pop();
            }
            true
        }
    }
}

/// 读 MRU 表（storage → [`parse`]）。
/// - `bridge`: 宿主桥（storage 通道）
pub fn load(bridge: &dyn HostBridge) -> Vec<String> {
    parse(bridge.storage_get(KEY).ok().flatten())
}

/// 写 MRU 表（serde_json 数组；storage_set 失败静默——顺序丢失不影响
/// 弹窗主流程）。
/// - `bridge`: 宿主桥（storage 通道）
/// - `list`: 要保存的列表
pub fn save(bridge: &dyn HostBridge, list: &[String]) {
    // Vec<String> 序列化不会失败，unwrap_or_default 只为类型闭合
    let json = serde_json::to_string(list).unwrap_or_else(|_| "[]".into());
    let _ = bridge.storage_set(KEY, &json);
}

/// 把打开编辑器按 MRU 表排序（Telescope `sort_lastused`）：稳定排序——在
/// 表中的按下标升序排在前面，不在表中的保持原相对顺序排在后面；最后把
/// `active == true` 的那条移到末尾（当前文件排最后）。
/// - `editors`: `open_editors` 的原始列表（标签页顺序）
/// - `mru`: MRU 表（最新在前）
/// - 返回：排好序的新列表
pub fn sort_editors(mut editors: Vec<openidea_plugin::OpenEditor>, mru: &[String]) -> Vec<openidea_plugin::OpenEditor> {
    // 键 = 表中下标（无记录 = MAX）：sort_by_key 稳定，同键（含全部 MAX）保持
    // 原相对顺序（标签页序）
    editors.sort_by_key(|ed| mru.iter().position(|p| p == &ed.path).unwrap_or(usize::MAX));
    // 当前文件排最后：摘出第一条 active（宿主至多标记一条）插到末尾
    if let Some(pos) = editors.iter().position(|ed| ed.active) {
        let active = editors.remove(pos);
        editors.push(active);
    }
    editors
}

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::{Document, Error, FileProblems, FileStat, Range, SymbolInfo, TextQuery, TextSearch};

    /// 内存 storage 假桥：验证 load / save 的键名与数据通道。
    struct MemBridge {
        storage: std::cell::RefCell<std::collections::HashMap<String, String>>,
    }

    impl MemBridge {
        fn new() -> Self {
            Self { storage: std::cell::RefCell::new(std::collections::HashMap::new()) }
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
        fn open_editors(&self) -> Result<Vec<openidea_plugin::OpenEditor>, Error> {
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
            self.storage.borrow_mut().insert(key.into(), value.into());
            Ok(())
        }
    }

    /// 构造一条 OpenEditor。
    fn ed(path: &str, active: bool) -> openidea_plugin::OpenEditor {
        openidea_plugin::OpenEditor { path: path.into(), language: "rust".into(), dirty: false, active }
    }

    #[test]
    fn touch_inserts_new_path_at_front() {
        let mut list = vec!["/b".into(), "/a".into()];
        assert!(touch(&mut list, "/c"), "新路径前插");
        assert_eq!(list, vec!["/c", "/b", "/a"]);
    }

    #[test]
    fn touch_moves_existing_path_to_front() {
        let mut list = vec!["/c".into(), "/b".into(), "/a".into()];
        assert!(touch(&mut list, "/a"), "已有路径移到最前");
        assert_eq!(list, vec!["/a", "/c", "/b"]);
    }

    #[test]
    fn touch_ignores_empty_path_and_front_hit() {
        let mut list = vec!["/a".into()];
        assert!(!touch(&mut list, ""), "空路径不改列表");
        assert_eq!(list, vec!["/a"]);
        assert!(!touch(&mut list, "/a"), "已在最前：列表未动、无需回写");
        assert_eq!(list, vec!["/a"]);
    }

    #[test]
    fn touch_evicts_oldest_beyond_max() {
        // 初始表：/p0（最新）在前、/p199（最旧）在尾
        let mut list: Vec<String> = (0..MAX).map(|i| format!("/p{i}")).collect();
        assert!(touch(&mut list, "/new"));
        assert_eq!(list.len(), MAX, "超上限丢最旧后长度不变");
        assert_eq!(list.first().map(String::as_str), Some("/new"));
        assert_eq!(list[1], "/p0", "原最新保留在最前之后");
        assert_eq!(list.last().map(String::as_str), Some("/p198"), "最旧的 /p199 被丢弃");
        assert!(!list.iter().any(|p| p == "/p199"));
    }

    #[test]
    fn parse_keeps_only_string_elements() {
        assert_eq!(parse(None), Vec::<String>::new(), "None → 空");
        assert_eq!(parse(Some(r#"["/a","/b"]"#.into())), vec!["/a", "/b"]);
        assert_eq!(parse(Some("not json".into())), Vec::<String>::new(), "非 JSON → 空");
        assert_eq!(parse(Some(r#"{"x":1}"#.into())), Vec::<String>::new(), "JSON 非数组 → 空");
        assert_eq!(parse(Some(r#"[1,"/a",null]"#.into())), vec!["/a"], "非字符串元素丢弃");
    }

    #[test]
    fn load_and_save_roundtrip_via_storage() {
        let bridge = MemBridge::new();
        assert_eq!(load(&bridge), Vec::<String>::new(), "未存储 → 空");
        save(&bridge, &["/b".into(), "/a".into()]);
        assert_eq!(load(&bridge), vec!["/b", "/a"]);
        assert_eq!(bridge.storage.borrow().get(KEY).map(String::as_str), Some(r#"["/b","/a"]"#), "键名 mru");
    }

    #[test]
    fn sort_editors_puts_known_paths_first_unknown_last_active_last() {
        // 表序 c > a（b 不在表中）：c、a 按表中下标在前，b 保持原相对顺序在后；
        // active 的 b 移到末尾
        let editors = vec![ed("/a", false), ed("/b", true), ed("/c", false), ed("/d", false)];
        let sorted = sort_editors(editors, &["/c".into(), "/a".into()]);
        let paths: Vec<&str> = sorted.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["/c", "/a", "/d", "/b"], "表中在前、无记录保持原序、active 最后");
    }

    #[test]
    fn sort_editors_keeps_tab_order_without_mru() {
        // 空表：全部无记录，保持标签页顺序；active 仍移到末尾
        let editors = vec![ed("/a", false), ed("/b", true), ed("/c", false)];
        let sorted = sort_editors(editors, &[]);
        let paths: Vec<&str> = sorted.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["/a", "/c", "/b"]);
    }
}
