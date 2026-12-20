//! 页面 ↔ 插件协议：入站/出站消息的 serde 结构与 JSON 编解码（设计稿 §6）。
//!
//! 所有行号、偏移一律 **0-based、UTF-16 code unit**（页面显示行号 +1）。
//! JSON 形如 `{"t":"query","q":"foo","seq":3}`：tag 字段为 `t`，变体名取
//! camelCase——单词变体（`init` / `query`…）与 `lowercase` 相同，多词变体
//! `PreviewError` 必须产出 `previewError`，故统一用 `camelCase`。

use serde::{Deserialize, Serialize};
/// 弹窗模式：grep 全文正则 / files 文件名模糊 / buffers 已打开缓冲 / lines
/// 当前文件行 / diagnostics 问题列表 / symbols 项目符号 / docsymbols 当前
/// 文件符号（Telescope 七模式）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// 全文正则搜索（默认入口之一）。
    Grep,
    /// 文件名模糊匹配。
    Files,
    /// 已打开编辑器（缓冲）列表（按最近使用排序，当前文件最后）。
    Buffers,
    /// 当前编辑器内的行跳转。
    Lines,
    /// Problems 视图诊断列表。
    Diagnostics,
    /// 项目符号模糊搜索（宿主内存索引）。
    Symbols,
    /// 当前文件的类 / 函数 / 方法等结构（语言服务器文档符号）。
    DocSymbols,
}

/// 诊断入口的范围（`init.scope` 下发）：工作区 / 当前文件两个入口的页面
/// 标题说明不同。只影响页面文案；project 不序列化（wire 与旧页面兼容）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// 工作区入口（缺省；不序列化）。
    #[default]
    Project,
    /// 当前文件入口（`diagnostics-file` 命令）。
    File,
}

impl Scope {
    /// true：工作区入口（`init` 不带 `scope` 键）。
    pub fn is_project(&self) -> bool {
        matches!(self, Scope::Project)
    }
}

/// 结果行的语气标签（diagnostics 模式按 severity 着色；与宿主 [`openidea_plugin::Severity`] 对齐）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tone {
    /// 错误。
    Error,
    /// 警告。
    Warning,
    /// 信息。
    Info,
    /// 提示。
    Hint,
}

/// 页面 → 插件消息（`openidea.postMessage(JSON.stringify(msg))`）。
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "t", rename_all = "camelCase")]
pub enum Inbound {
    /// 页面加载完成 / 看门狗重连；插件回 [`Outbound::Init`]。
    /// 插件无会话时按 `mode` 重建会话（缺省视为 [`Mode::Grep`]）；有会话时
    /// 行为不变（只重发 init）。
    Ready {
        /// 期望的初始模式；`None`：页面未指定（首次 ready），视为 grep。
        #[serde(default)]
        mode: Option<Mode>,
    },
    /// 页面诊断快照（真机验收第二轮修正）：任意 JSON 对象（`t == "diag"`），
    /// 插件以 Info 写 `host::log` 后忽略，不回消息。
    Diag(
        /// 诊断字段原样写日志（tag 已由 serde 剥离）。
        serde_json::Value,
    ),
    /// 输入框文本变化（页面侧已 150ms 防抖）。
    Query {
        /// 当前输入框文本。
        q: String,
        /// 页面单调递增的序号，响应原样回显。
        seq: u64,
    },
    /// Tab 切换模式。
    Mode {
        /// 目标模式。
        mode: Mode,
    },
    /// 活动行变化（页面侧已 150ms 防抖）。
    Cursor {
        /// 活动结果的 id。
        id: String,
    },
    /// Enter 打开活动行。
    Open {
        /// 要打开的结果 id。
        id: String,
    },
    /// `<C-g>` 切换是否显示隐藏文件。
    Hidden {
        /// true：显示隐藏文件。
        on: bool,
    },
    /// 分隔条拖动结束（页面已钳制，插件写入前仍再钳一次 0.2–0.6）。
    Split {
        /// 左栏占比。
        ratio: f64,
    },
}

impl Inbound {
    /// 解码一条入站消息；非 JSON 或未知 `t` 返回 `None`（调用方忽略）。
    pub fn decode(text: &str) -> Option<Inbound> {
        serde_json::from_str(text).ok()
    }
}

/// 一条结果行（grep / files / buffers / lines / diagnostics / symbols 共用）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Item {
    /// 结果 id：grep = `"{绝对路径}:{行}"`（同行多匹配已去重），files = 绝对路径；open / cursor 用。
    pub id: String,
    /// 展示用相对路径。
    pub path: String,
    /// 匹配行号（files 模式为 `None`）。
    pub line: Option<u32>,
    /// 匹配行文本（files 模式为 `None`）。
    pub text: Option<String>,
    /// 高亮区间（0-based、UTF-16）：`text` 非空时作用于 `text`，否则作用于 `path`。
    pub hl: Vec<(u32, u32)>,
    /// 匹配列（0-based、UTF-16；buffers 等无列语义的模式为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub col: Option<u32>,
    /// 附加标记（如 diagnostics 的规则码 / symbols 的容器缩写）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flag: Option<String>,
    /// 结果类别（symbols 的 kind：`class` / `method`…）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// 语气标签（diagnostics 按 severity 着色；其余模式为 `None`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tone: Option<Tone>,
}

/// 预览里的一处匹配高亮。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewHl {
    /// 文件内 0-based 行号。
    pub line: u32,
    /// 行内 0-based UTF-16 偏移。
    pub col: u32,
    /// 区间长度（UTF-16 code unit）。
    pub len: u32,
}

/// 插件 → 页面消息（`views::post_message("picker", JSON)`）。
/// 测试用 Deserialize 把 mock 记录的 JSON 解回来断言。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "camelCase")]
pub enum Outbound {
    /// 打开后首个消息；页面据此设模式、占位文案与分栏比例。
    #[serde(rename_all = "camelCase")]
    Init {
        /// 初始模式。
        mode: Mode,
        /// 诊断入口范围（页面标题说明变体）；project 不序列化（wire 与旧页面兼容），
        /// file 才输出 `"scope":"file"`。
        #[serde(default, skip_serializing_if = "Scope::is_project")]
        scope: Scope,
        /// 隐藏文件开关初始值（来自设置）。
        show_hidden: bool,
        /// 左栏占比（storage 记忆值；缺失或非法回 0.4）。
        split: f64,
        /// true：`find_files` 达到上限被宿主截断（files 模式页脚提示"文件列表已截断"）。
        files_truncated: bool,
        /// 预填查询（编辑器光标词等；`None` 不序列化，wire 兼容旧页面）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        q: Option<String>,
        /// 整词匹配开关初值。
        #[serde(default)]
        whole_word: bool,
        /// 当前模式的历史查询（最近的在前由页面展示；插件侧 [`crate::history::MAX`] 条内）。
        #[serde(default)]
        history: Vec<String>,
        /// true：本次 init 是 resume（恢复上次的查询与活动行）。
        #[serde(default)]
        resume: bool,
        /// resume 时要恢复的活动行下标；`None` 不序列化。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        active: Option<usize>,
    },
    /// 宿主搜索开始 / 结束（列表区转圈）。
    Busy {
        /// true：搜索中。
        on: bool,
    },
    /// 一批搜索结果（已截断到 maxResults）。
    Results {
        /// 回显触发本次结果的 seq。
        seq: u64,
        /// 结果所属模式。
        mode: Mode,
        /// 结果行。
        items: Vec<Item>,
        /// true：还有更多结果未展示。
        more: bool,
        /// 页脚附注（如"已按 severity 排序"）；`None` 不序列化（wire 兼容旧页面）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// 预览内容。
    #[serde(rename_all = "camelCase")]
    Preview {
        /// 对应 cursor 的结果 id。
        id: String,
        /// 展示用相对路径。
        path: String,
        /// 需居中的 0-based 行号（files 模式为 0）。
        line: u32,
        /// `lines[0]` 对应的文件行号。
        first: u32,
        /// 窗口内的行（已去行尾 `\r`）。
        lines: Vec<String>,
        /// 该文件内全部匹配（grep 模式）；files 模式为空。
        hl: Vec<PreviewHl>,
        /// true：大文件，仅显示居中行附近。
        big: bool,
    },
    /// 读预览失败（二进制 / 读取失败）。
    PreviewError {
        /// 对应 cursor 的结果 id。
        id: String,
        /// 失败原因（中文）。
        msg: String,
    },
    /// 列表区错误（正则错误、宿主错误、打开失败）。
    Error {
        /// 错误说明（中文）。
        msg: String,
    },
    /// 回显隐藏文件开关状态（页脚显示）。
    Hidden {
        /// 当前开关。
        on: bool,
    },
    /// `open` 成功回执；页面收到后调 `openidea.dialog.close()`。
    Opened,
}

impl Outbound {
    /// 编码一条出站消息为 JSON 文本（post_view_message 的载荷）。
    pub fn encode(msg: &Outbound) -> String {
        // Outbound 各变体字段都是可序列化的基础类型，编码不会失败
        serde_json::to_string(msg).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_new_variants_roundtrip_lowercase() {
        // 七模式 JSON 名全小写（Buffers/Lines/Diagnostics/Symbols/DocSymbols 新增）
        assert_eq!(serde_json::to_string(&Mode::Buffers).unwrap(), r#""buffers""#);
        assert_eq!(serde_json::to_string(&Mode::Lines).unwrap(), r#""lines""#);
        assert_eq!(serde_json::to_string(&Mode::Diagnostics).unwrap(), r#""diagnostics""#);
        assert_eq!(serde_json::to_string(&Mode::Symbols).unwrap(), r#""symbols""#);
        assert_eq!(serde_json::to_string(&Mode::DocSymbols).unwrap(), r#""docsymbols""#);
        // 往返：解码回同一变体
        assert_eq!(Inbound::decode(r#"{"t":"mode","mode":"buffers"}"#), Some(Inbound::Mode { mode: Mode::Buffers }));
        assert_eq!(
            Inbound::decode(r#"{"t":"mode","mode":"diagnostics"}"#),
            Some(Inbound::Mode { mode: Mode::Diagnostics })
        );
        assert_eq!(Inbound::decode(r#"{"t":"ready","mode":"symbols"}"#), Some(Inbound::Ready { mode: Some(Mode::Symbols) }));
        assert_eq!(Inbound::decode(r#"{"t":"ready","mode":"lines"}"#), Some(Inbound::Ready { mode: Some(Mode::Lines) }));
        assert_eq!(
            Inbound::decode(r#"{"t":"ready","mode":"docsymbols"}"#),
            Some(Inbound::Ready { mode: Some(Mode::DocSymbols) })
        );
        assert_eq!(Inbound::decode(r#"{"t":"mode","mode":"docsymbols"}"#), Some(Inbound::Mode { mode: Mode::DocSymbols }));
    }

    #[test]
    fn tone_serializes_lowercase() {
        assert_eq!(serde_json::to_string(&Tone::Error).unwrap(), r#""error""#);
        assert_eq!(serde_json::to_string(&Tone::Warning).unwrap(), r#""warning""#);
        assert_eq!(serde_json::to_string(&Tone::Info).unwrap(), r#""info""#);
        assert_eq!(serde_json::to_string(&Tone::Hint).unwrap(), r#""hint""#);
        assert_eq!(serde_json::from_str::<Tone>(r#""warning""#).unwrap(), Tone::Warning);
    }

    #[test]
    fn item_optional_fields_default_and_skip_when_none() {
        // 旧 JSON（无 col/flag/kind/tone）解码：新字段全部缺省 None
        let item: Item = serde_json::from_str(r#"{"id":"/p/a.rs:0","path":"a.rs","line":0,"text":"foo","hl":[]}"#).unwrap();
        assert_eq!(item.col, None);
        assert_eq!(item.flag, None);
        assert_eq!(item.kind, None);
        assert_eq!(item.tone, None);
        // None 字段不序列化：JSON 形态与旧协议完全一致
        let json = serde_json::to_string(&item).unwrap();
        assert!(!json.contains("col"), "col 缺省不序列化，实际 {json}");
        assert!(!json.contains("flag"), "flag 缺省不序列化，实际 {json}");
        assert!(!json.contains("kind"), "kind 缺省不序列化，实际 {json}");
        assert!(!json.contains("tone"), "tone 缺省不序列化，实际 {json}");
        // 带 tone 的往返
        let item: Item =
            serde_json::from_str(r#"{"id":"x","path":"a.rs","line":3,"col":7,"flag":"E","kind":"struct","tone":"error","hl":[]}"#).unwrap();
        assert_eq!(item.col, Some(7));
        assert_eq!(item.flag.as_deref(), Some("E"));
        assert_eq!(item.kind.as_deref(), Some("struct"));
        assert_eq!(item.tone, Some(Tone::Error));
    }

    #[test]
    fn init_legacy_json_without_new_fields_decodes() {
        // 旧版 init JSON（无 q/wholeWord/history/resume/active）：新字段按缺省解出
        let init: Outbound = serde_json::from_str(
            r#"{"t":"init","mode":"grep","showHidden":false,"split":0.4,"filesTruncated":false}"#,
        )
        .unwrap();
        let Outbound::Init { q, whole_word, history, resume, active, .. } = init else {
            panic!("应解出 init，实际 {init:?}");
        };
        assert_eq!(q, None);
        assert!(!whole_word);
        assert!(history.is_empty());
        assert!(!resume);
        assert_eq!(active, None);
        // q / active 为 None 时不序列化（wire 兼容旧页面）
        let plain = Outbound::Init {
            mode: Mode::Grep,
            show_hidden: false,
            split: 0.4,
            files_truncated: false,
            scope: Scope::Project,
            q: None,
            whole_word: false,
            history: Vec::new(),
            resume: false,
            active: None,
        };
        let json = Outbound::encode(&plain);
        assert!(!json.contains("\"q\""), "q 为 None 不序列化，实际 {json}");
        assert!(!json.contains("\"active\""), "active 为 None 不序列化，实际 {json}");
        assert!(json.contains("\"wholeWord\":false"), "wholeWord 始终序列化，实际 {json}");
        assert!(json.contains("\"history\":[]"), "history 始终序列化，实际 {json}");
        assert!(json.contains("\"resume\":false"), "resume 始终序列化，实际 {json}");
    }

    #[test]
    fn init_scope_defaults_to_project_and_serializes_only_for_file() {
        // scope：旧 init JSON（无 scope）解码为缺省 Project（wire 兼容旧页面）
        let init: Outbound = serde_json::from_str(
            r#"{"t":"init","mode":"diagnostics","showHidden":false,"split":0.4,"filesTruncated":false}"#,
        )
        .unwrap();
        let Outbound::Init { scope, .. } = init else {
            panic!("应解出 init，实际 {init:?}");
        };
        assert_eq!(scope, Scope::Project);
        let plain = Outbound::Init {
            mode: Mode::Diagnostics,
            show_hidden: false,
            split: 0.4,
            files_truncated: false,
            scope: Scope::Project,
            q: None,
            whole_word: false,
            history: Vec::new(),
            resume: false,
            active: None,
        };
        // project：不序列化 scope 键（wire 与旧页面完全一致）
        let json = Outbound::encode(&plain);
        assert!(!json.contains("scope"), "scope=project 不序列化，实际 {json}");
        // file：输出 "scope":"file"
        let file = Outbound::Init {
            mode: Mode::Diagnostics,
            show_hidden: false,
            split: 0.4,
            files_truncated: false,
            scope: Scope::File,
            q: None,
            whole_word: false,
            history: Vec::new(),
            resume: false,
            active: None,
        };
        let json = Outbound::encode(&file);
        assert!(json.contains(r#""scope":"file""#), "scope=file 序列化，实际 {json}");
    }

    #[test]
    fn results_note_optional_and_skipped_when_none() {
        // 旧 JSON 无 note：缺省 None；None 不序列化
        let results: Outbound =
            serde_json::from_str(r#"{"t":"results","seq":1,"mode":"grep","items":[],"more":false}"#).unwrap();
        let Outbound::Results { note, .. } = results else {
            panic!("应解出 results");
        };
        assert_eq!(note, None);
        let plain = Outbound::Results { seq: 1, mode: Mode::Grep, items: Vec::new(), more: false, note: None };
        let json = Outbound::encode(&plain);
        assert!(!json.contains("note"), "note 为 None 不序列化，实际 {json}");
        // 带 note 的往返
        let with_note = Outbound::Results { seq: 1, mode: Mode::Grep, items: Vec::new(), more: false, note: Some("截断".into()) };
        let json = Outbound::encode(&with_note);
        assert!(json.contains("\"note\":\"截断\""), "note 有值时序列化，实际 {json}");
    }

    #[test]
    fn decode_rejects_malformed_fields() {
        // mode 值非法（不在 grep/files 枚举内）：整条丢弃
        assert_eq!(Inbound::decode(r#"{"t":"mode","mode":"x"}"#), None);
        // query 缺 seq 字段
        assert_eq!(Inbound::decode(r#"{"t":"query","q":"foo"}"#), None);
        // split 的 ratio 是字符串而非数字
        assert_eq!(Inbound::decode(r#"{"t":"split","ratio":"0.4"}"#), None);
    }

    #[test]
    fn decode_ready_carries_optional_mode_and_diag_value() {
        // N2：ready 可携带 mode（看门狗重连）；缺省 None（首次 ready，视为 grep）
        assert_eq!(Inbound::decode(r#"{"t":"ready"}"#), Some(Inbound::Ready { mode: None }));
        assert_eq!(
            Inbound::decode(r#"{"t":"ready","mode":"files"}"#),
            Some(Inbound::Ready { mode: Some(Mode::Files) })
        );
        assert_eq!(
            Inbound::decode(r#"{"t":"ready","mode":"grep"}"#),
            Some(Inbound::Ready { mode: Some(Mode::Grep) })
        );
        // mode 值非法：整条丢弃（与 mode 消息同语义）
        assert_eq!(Inbound::decode(r#"{"t":"ready","mode":"x"}"#), None);
        // N3：diag 任意 JSON 对象可解码；tag 字段剥离后其余字段原样进 Value
        assert_eq!(
            Inbound::decode(r#"{"t":"diag","x":1}"#),
            Some(Inbound::Diag(serde_json::json!({ "x": 1 })))
        );
        assert_eq!(Inbound::decode(r#"{"t":"diag"}"#), Some(Inbound::Diag(serde_json::json!({}))));
    }
}
