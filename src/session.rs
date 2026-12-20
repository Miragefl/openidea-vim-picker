//! 会话状态机（设计稿 §5–§8）：入站消息 → 出站消息的纯逻辑实现。
//!
//! 宿主调用经 [`HostBridge`] 注入：lib.rs 用真实宿主函数实现该 trait
//! （测试下 `host::*` 即 MockHost，同一份实现直接可测）；session.rs 自身
//! 不触宿主，唯一的例外是搜索耗时诊断日志（N4）直接走 `host::log`（Cargo
//! test 下即 MockHost 日志）。模块内用假桥脱宿主测试。

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use globset::GlobSet;
use openidea_plugin::{Error, FileStat, LogLevel, TextQuery, TextSearch, host};
use regex::Regex;

use crate::preview::{PreviewCache, split_lines, window, highlight_all};
use crate::proto::{Inbound, Item, Mode, Outbound, PreviewHl, Scope, Tone};
use crate::search::{self, regex_hl, rel_to_root};
use crate::settings::Settings;

/// 弹窗会话的宿主访问面（lib.rs 注入真实现）。
pub trait HostBridge {
    /// `Project::search_text`：宿主全文搜索。
    fn search_text(&self, query: &TextQuery, limit: u32) -> Result<TextSearch, Error>;
    /// `Project::read_file`：读项目文件全文。
    fn read_file(&self, path: &str) -> Result<String, Error>;
    /// `Project::stat`：文件元数据（预览缓存用 mtime）。
    fn stat(&self, path: &str) -> Result<FileStat, Error>;
    /// `host::open_location`：在编辑器打开指定位置。
    fn open_location(&self, path: &str, line: u32, column: u32) -> Result<(), Error>;
    /// `host::storage::get`：读插件私有存储。
    fn storage_get(&self, key: &str) -> Result<Option<String>, Error>;
    /// `host::storage::set`：写插件私有存储。
    fn storage_set(&self, key: &str, value: &str) -> Result<(), Error>;
    /// `host::open_editors`：本窗口打开中的编辑器列表（buffers 模式数据源）。
    fn open_editors(&self) -> Result<Vec<openidea_plugin::OpenEditor>, Error>;
    /// `host::problems`：Problems 视图诊断（diagnostics 模式数据源）。
    fn problems(&self, path: Option<&str>) -> Result<Vec<openidea_plugin::FileProblems>, Error>;
    /// `Project::symbols`：项目符号模糊搜索（symbols 模式数据源）。
    fn symbols(&self, query: &str, limit: u32) -> Result<Vec<openidea_plugin::SymbolInfo>, Error>;
    /// `host::open_editor`：打开项目文件并可选定位选区（buffers 等模式的 open 动作）。
    fn open_editor(&self, path: &str, selection: Option<openidea_plugin::Range>) -> Result<(), Error>;
    /// `Project::document`：指定打开文档的版本化全文（lines 模式数据源）。
    fn document(&self, path: &str) -> Result<openidea_plugin::Document, Error>;
}

/// 分栏比例的 storage 键。
pub const SPLIT_KEY: &str = "splitRatio";
/// 左栏占比默认值（storage 缺失或非法时）。
pub const DEFAULT_SPLIT: f64 = 0.4;
/// 左栏占比允许范围（写时钳制，读时越界回落默认）。
pub const SPLIT_RANGE: (f64, f64) = (0.2, 0.6);
/// `find_files` 候选上限（设计稿 §5.2）。
pub const FIND_LIMIT: u32 = 50_000;
/// 实时预览缓存（`live_lines`）容量：条数超过时整体清空再插。
pub const LIVE_LINES_CAP: usize = 8;

/// `find_files` 结果的索引产物（[`build_file_index`] 的返回值）。
pub struct FileIndex {
    /// 绝对路径集合；find_files 失败或达到上限（宿主截断）时为 `None`——
    /// grep 退回宿主语义（不做白名单过滤）。
    pub allowlist: Option<HashSet<String>>,
    /// files 打分候选：展示/打分键（根下为相对路径，根外退回绝对路径），
    /// 已滤 `filesExclude`、已按字母序排好。
    pub candidates: Vec<String>,
    /// 与 `candidates` 一一对应的绝对路径（find_files 原始路径，不重拼——
    /// 根外路径与 workspace 成员根都不丢真身）。
    pub candidate_abs: Vec<String>,
    /// true：条数达到上限，宿主结果被截断（init.filesTruncated）。
    pub truncated: bool,
}

/// 把 find_files 的绝对路径列表拆成 (allowlist, 候选, 截断标志) 的纯函数
/// （设计稿 §5.1 第 9–10 步 / §5.2）。宿主 find_files 到 limit 直接 break、
/// 无截断标记：条数达到 `limit` 即视为不完整——`allowlist` 置 `None`
/// （grep 退回宿主语义）、候选保留、`truncated = true`。
/// - `files`: find_files 返回的绝对路径
/// - `root`: 项目根
/// - `exclude`: `filesExclude` 编译出的 glob 集
/// - `limit`: 上限（`FIND_LIMIT`）
pub fn build_file_index(files: &[String], root: &str, exclude: &GlobSet, limit: u32) -> FileIndex {
    let truncated = files.len() >= limit as usize;
    // 候选键：根下取相对路径；根外（workspace 成员根）退回绝对路径，不丢弃。
    // filesExclude 在建索引时一次性滤掉（两种模式都不再出现）。
    let mut pairs: Vec<(String, String)> = files
        .iter()
        .map(|path| {
            (search::rel_to_root(path, root).unwrap_or(path).to_string(), path.clone())
        })
        .filter(|(key, _)| !search::is_excluded(key, exclude))
        .collect();
    // 候选先按字母序排好：空查询与同分并列都依赖稳定字母序
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    FileIndex {
        allowlist: if truncated { None } else { Some(files.iter().cloned().collect()) },
        candidates: pairs.iter().map(|(k, _)| k.clone()).collect(),
        candidate_abs: pairs.into_iter().map(|(_, abs)| abs).collect(),
        truncated,
    }
}

/// 会话的附加初始数据：四个新模式与 resume / 历史所需，全部在 lib.rs
/// 建会话前一次性取样（会话内不再触宿主取这些数据）。全字段都有合理
/// 缺省（[`SessionExtra::default`]），grep / files 流程不受影响。
pub struct SessionExtra {
    /// 焦点编辑器快照（`None`：无焦点编辑器或取样失败——lines 模式无数据源）。
    pub editor: Option<crate::editor::EditorSnapshot>,
    /// 本窗口打开中的编辑器（buffers 模式候选）。
    pub open_editors: Vec<openidea_plugin::OpenEditor>,
    /// 扁平化后的项目诊断（diagnostics 模式候选）。
    pub problems: Vec<crate::problems::FlatProblem>,
    /// 当前文件的文档符号（docsymbols 模式候选；已按
    /// `location.range.start.line` 升序——大纲顺序）。
    pub doc_symbols: Vec<openidea_plugin::SymbolInfo>,
    /// 诊断入口范围（init.scope 下发；文件入口为 File，页面标题说明随之变化）。
    pub scope: Scope,
    /// 整词匹配开关初值（init.wholeWord 下发）。
    pub whole_word: bool,
    /// 预填查询（光标词 / 选区摘要；`None`：输入框置空）。
    pub prefill: Option<String>,
    /// 当前模式的历史查询（init.history 下发，供页面上/下键召回）。
    pub history: Vec<String>,
    /// 建会话期间的附加错误（init 后紧跟一条 `Outbound::Error`）。
    pub init_error: Option<String>,
}

impl Default for SessionExtra {
    /// 全缺省：无快照、无候选、无预填、无历史、无错误。
    fn default() -> Self {
        SessionExtra {
            editor: None,
            open_editors: Vec::new(),
            problems: Vec::new(),
            doc_symbols: Vec::new(),
            scope: Scope::Project,
            whole_word: false,
            prefill: None,
            history: Vec::new(),
            init_error: None,
        }
    }
}

/// cursor 取文本的三种来源统一视图：借用会话内缓存（快照 / live_lines，
/// 不拷贝）或 owned（磁盘回落，preview_cache 只存全文、行拆分现算）。
enum CursorText<'a> {
    /// 借用：text 与 lines 都在会话缓存里，开窗期间直接引用。
    Borrowed { text: &'a str, lines: &'a [String] },
    /// owned：本次新取的内容（document 已同步写入 live_lines 后借回；
    /// 磁盘回落为纯 owned）。
    Owned { text: String, lines: Vec<String> },
}

impl CursorText<'_> {
    /// 取 (全文, 已拆行) 视图，供 [`window`] 开窗与大文件判定。
    fn parts(&self) -> (&str, &[String]) {
        match self {
            CursorText::Borrowed { text, lines } => (text, lines),
            CursorText::Owned { text, lines } => (text.as_str(), lines),
        }
    }
}

/// 一次弹窗会话的全部状态；弹窗 `closed` 时整体丢弃。
pub struct Session {
    /// 当前模式（Tab 可切换）。
    pub mode: Mode,
    /// 隐藏文件开关（`<C-g>` 临时翻转，仅本次会话；初值来自设置）。
    pub show_hidden: bool,
    /// 打开弹窗时载入的设置快照。
    pub settings: Settings,
    /// 项目根（绝对路径）。
    pub root: String,
    /// find_files 的绝对路径集合（`None`：find_files 失败，grep 退回宿主语义）。
    pub allowlist: Option<HashSet<String>>,
    /// files 打分候选：展示/打分键（根下为相对路径，根外退回绝对路径；
    /// filesExclude 已滤；dotfile 在打分时按开关滤）。
    pub candidates: Vec<String>,
    /// 与 `candidates` 一一对应的绝对路径（find_files 原始路径）。
    pub candidate_abs: Vec<String>,
    /// find_files 失败时的报错（files 模式 ready 时发给页面）。
    pub find_error: Option<String>,
    /// 最近一次输入文本。
    pub q: String,
    /// 最近一次接受的 seq（过期的直接丢弃）。
    pub seq: u64,
    /// 当前查询的本地正则（grep 模式；hl 与预览高亮共用）。
    pub regex: Option<Regex>,
    /// 最近一次 `(q, whole_word, TextSearch)` 缓存：hidden / mode 切换不重调
    /// 宿主；整词开关参与键（切换开关后不得误用旧缓存）。
    pub grep_cache: Option<(String, bool, TextSearch)>,
    /// id → (绝对路径, 行号, 首个匹配列)：cursor / open 查表。
    pub table: HashMap<String, (String, u32, u32)>,
    /// 预览文本缓存（LRU 8，mtime 失效）。
    pub preview_cache: PreviewCache,
    /// true：find_files 达到上限被宿主截断（init.filesTruncated，页脚提示）。
    pub files_truncated: bool,
    /// 焦点编辑器快照（lines / symbols 模式取当前文件；`None`：无编辑器）。
    pub editor: Option<crate::editor::EditorSnapshot>,
    /// 本窗口打开中的编辑器（buffers 模式候选）。
    pub open_editors: Vec<openidea_plugin::OpenEditor>,
    /// 扁平化后的项目诊断（diagnostics 模式候选）。
    pub problems: Vec<crate::problems::FlatProblem>,
    /// 当前文件的文档符号（docsymbols 模式候选，建会话时按行号升序）。
    pub doc_symbols: Vec<openidea_plugin::SymbolInfo>,
    /// 诊断入口范围（init.scope 下发，会话内不改动）。
    pub scope: Scope,
    /// 整词匹配开关（init.wholeWord 下发）。
    pub whole_word: bool,
    /// 预填查询（init.q 下发；建会话后不改动）。
    pub prefill: Option<String>,
    /// 当前模式的历史查询（init.history 下发）。
    pub history: Vec<String>,
    /// 建会话期间的附加错误（init 后紧跟一条 `Outbound::Error`）。
    pub init_error: Option<String>,
    /// 最近一次发出的 results（(items, more, note)，resume 与模式往返恢复用）。
    pub last_results: Option<(Vec<Item>, bool, Option<String>)>,
    /// 页面最后上报的活动行 id（resume 时恢复活动行）。
    pub active_id: Option<String>,
    /// true：本次 init 是 resume（恢复上次的查询与活动行；骨架期恒 false）。
    pub resuming: bool,
    /// 实时预览缓存：绝对路径 → (document 版本, 全文原文, 已拆行)。document
    /// 来源的预览同路径直接复用（不调宿主）；原文一并缓存供开窗的 `&str`
    /// 直接借用（不重拼）；版本号记录打开时的文档版本，供后续文档变更事件
    /// 比对失效。条数超过 [`LIVE_LINES_CAP`] 时整体清空再插。
    pub live_lines: HashMap<String, (u64, String, Vec<String>)>,
    /// 焦点编辑器全文的已拆行缓存（Lines 模式预览用）：首次经
    /// [`Session::snapshot_lines`] 拆行后缓存，后续查询直接复用（大文件只拆一次）。
    snap_lines: Option<Vec<String>>,
}

/// compute_lines 借用块的预收集行：(候选下标（=0-based 行号）, hl 区间, 行文本)。
/// 行文本在拆行缓存的借用块内拷出（Item 需要 owned）。
type LineRows = Vec<(usize, Vec<(u32, u32)>, String)>;

impl Session {
    /// 建会话（`run_command` 时）。
    /// - `mode`: 命令对应的初始模式
    /// - `settings`: 设置快照（showHidden 同时决定开关初值）
    /// - `root`: 项目根
    /// - `index`: find_files 索引产物（allowlist / 候选 / 截断标志）
    /// - `find_error`: find_files 失败信息（`None` = 成功）
    /// - `extra`: 附加初始数据（编辑器快照、buffers / diagnostics 候选、
    ///   整词开关、预填、历史、init 附加错误）
    pub fn new(
        mode: Mode,
        settings: Settings,
        root: String,
        index: FileIndex,
        find_error: Option<String>,
        extra: SessionExtra,
    ) -> Self {
        Session {
            show_hidden: settings.show_hidden,
            mode,
            settings,
            root,
            allowlist: index.allowlist,
            candidates: index.candidates,
            candidate_abs: index.candidate_abs,
            find_error,
            q: String::new(),
            seq: 0,
            regex: None,
            grep_cache: None,
            table: HashMap::new(),
            preview_cache: PreviewCache::new(),
            files_truncated: index.truncated,
            editor: extra.editor,
            open_editors: extra.open_editors,
            problems: extra.problems,
            doc_symbols: extra.doc_symbols,
            scope: extra.scope,
            whole_word: extra.whole_word,
            prefill: extra.prefill,
            history: extra.history,
            init_error: extra.init_error,
            last_results: None,
            active_id: None,
            resuming: false,
            live_lines: HashMap::new(),
            snap_lines: None,
        }
    }

    /// 错误路径统一收尾（R3/M1）：清空结果表并记录空 `last_results`——迟到
    /// cursor 不得用旧表出预览，出错后关闭再 resume 也不得重放上一条成功
    /// 查询的结果。各 compute_* 的错误分支统一调用。
    /// - `msg`: 可直接展示的错误文案
    /// - 返回：`[Outbound::Error { msg }]`
    fn fail(&mut self, msg: String) -> Vec<Outbound> {
        self.table.clear();
        self.last_results = Some((Vec::new(), false, None));
        vec![Outbound::Error { msg }]
    }

    /// 处理一条入站消息，返回要 `post_view_message` 的出站消息序列。
    pub fn handle(&mut self, msg: Inbound, bridge: &dyn HostBridge) -> Vec<Outbound> {
        match msg {
            Inbound::Ready { .. } => self.on_ready(bridge),
            Inbound::Query { q, seq } => self.on_query(q, seq, bridge),
            Inbound::Mode { mode } => self.on_mode(mode, bridge),
            Inbound::Cursor { id } => self.on_cursor(&id, bridge),
            Inbound::Open { id } => self.on_open(&id, bridge),
            Inbound::Hidden { on } => self.on_hidden(on, bridge),
            Inbound::Split { ratio } => self.on_split(ratio, bridge),
            // 页面诊断快照：lib.rs 已写日志后拦截，这里兜底忽略（不出站）
            Inbound::Diag(_) => Vec::new(),
        }
    }

    /// ready：发首批消息（init + files 模式的首批结果）。
    /// 与「弹窗已开时再运行命令」的重入路径共用 [`Self::initial_messages`]。
    fn on_ready(&mut self, bridge: &dyn HostBridge) -> Vec<Outbound> {
        self.initial_messages(bridge)
    }

    /// 弹窗打开后的首批出站消息。两条路径：
    ///
    /// **普通路径**（`resuming == false`）：init（模式、隐藏开关、分栏比例、
    /// filesTruncated、预填 q、整词开关、历史），files / buffers / diagnostics
    /// 再带首批 results；init_error 有值时只发 Init + Error（修正：空 results
    /// 会用「无匹配」盖掉错误提示，故首批一并抑制）。
    ///
    /// **resume 路径**（`resuming == true`）：init（resume=true、q=上次查询、
    /// active=活动行下标）+ 上次的 results 原样重放；不调宿主、不重算、
    /// 不发 init_error。
    ///
    /// 页面 ready 与 lib.rs 的重入路径（弹窗已开时再运行命令）两条路径共用。
    pub fn initial_messages(&mut self, bridge: &dyn HostBridge) -> Vec<Outbound> {
        if self.resuming {
            // resume：恢复上次的查询与活动行；last_results 缺失时发空 items 的 results
            let (items, more, note) = match self.last_results.clone() {
                Some((items, more, note)) => (items, more, note),
                None => (Vec::new(), false, None),
            };
            // 活动行下标：active_id 在上次 items 里的位置（找不到为 None）
            let active = self
                .active_id
                .as_ref()
                .and_then(|id| items.iter().position(|i| &i.id == id));
            let init = Outbound::Init {
                mode: self.mode,
                scope: self.scope,
                show_hidden: self.show_hidden,
                split: read_split(bridge),
                files_truncated: self.files_truncated,
                q: Some(self.q.clone()),
                whole_word: self.whole_word,
                history: self.history.clone(),
                resume: true,
                active,
            };
            let results = Outbound::Results { seq: self.seq, mode: self.mode, items, more, note };
            return vec![init, results];
        }
        let mut out = vec![Outbound::Init {
            mode: self.mode,
            scope: self.scope,
            show_hidden: self.show_hidden,
            split: read_split(bridge),
            files_truncated: self.files_truncated,
            q: self.prefill.clone(),
            whole_word: self.whole_word,
            history: self.history.clone(),
            resume: false,
            active: None,
        }];
        // init_error 有值时只发 Init + Error，不带首批 results（页面的空 results
        // 会以「无匹配」盖掉错误提示）
        if let Some(err) = self.init_error.clone() {
            out.push(Outbound::Error { msg: err });
            return out;
        }
        if self.mode == Mode::Files {
            out.extend(self.compute_files());
        }
        // buffers / diagnostics / docsymbols 的候选在会话里（建会话时取样），
        // 随 init 出首批；lines / symbols 查询驱动，不带首批
        match self.mode {
            Mode::Buffers => out.extend(self.compute_buffers()),
            Mode::Diagnostics => out.extend(self.compute_diagnostics()),
            Mode::DocSymbols => out.extend(self.compute_doc_symbols()),
            _ => {}
        }
        out
    }

    /// query：seq 过期丢弃；否则记录并按当前模式重算。
    fn on_query(&mut self, q: String, seq: u64, bridge: &dyn HostBridge) -> Vec<Outbound> {
        if seq < self.seq {
            // 页面单调递增；过期请求（迟到的旧查询）直接忽略
            return Vec::new();
        }
        self.seq = seq;
        self.q = q;
        match self.mode {
            Mode::Grep => self.compute_grep(bridge),
            Mode::Files => self.compute_files(),
            Mode::Buffers => self.compute_buffers(),
            Mode::Lines => self.compute_lines(),
            Mode::Diagnostics => self.compute_diagnostics(),
            Mode::Symbols => self.compute_symbols(bridge),
            Mode::DocSymbols => self.compute_doc_symbols(),
        }
    }

    /// mode：仅当当前模式与目标模式都属于 grep | files 时才切换并重算（Tab 只
    /// 在这两个模式间循环）。新模式（buffers / lines / diagnostics / symbols）
    /// 是独立入口命令，Tab 不可达：收到切换消息不改 `self.mode`、不出站。
    fn on_mode(&mut self, mode: Mode, bridge: &dyn HostBridge) -> Vec<Outbound> {
        if mode == self.mode {
            return Vec::new();
        }
        // 新模式不可经 Tab 进入/离开：直接忽略（不改状态不出站）
        if !(matches!(self.mode, Mode::Grep | Mode::Files) && matches!(mode, Mode::Grep | Mode::Files)) {
            return Vec::new();
        }
        self.mode = mode;
        match mode {
            // files：候选在会话里，直接重算
            Mode::Files => self.compute_files(),
            // grep：空查询发空 results；有缓存不调宿主；缓存缺失才调
            Mode::Grep => self.compute_grep(bridge),
            // 上方拦截已保证只有 Grep / Files 可达
            _ => Vec::new(),
        }
    }

    /// hidden：翻转开关、回显，并用当前数据重发 results（不调宿主、seq 不变）。
    fn on_hidden(&mut self, on: bool, _bridge: &dyn HostBridge) -> Vec<Outbound> {
        self.show_hidden = on;
        // 隐藏文件开关只对 grep / files 有语义；新模式下记状态但不回显
        if !matches!(self.mode, Mode::Grep | Mode::Files) {
            return Vec::new();
        }
        let mut out = vec![Outbound::Hidden { on }];
        match self.mode {
            // files：候选重算即可
            Mode::Files => out.extend(self.compute_files()),
            Mode::Grep => {
                // 仅当有当前 q + 整词开关的缓存时重过滤重发（按原 seq）
                let cached = self
                    .grep_cache
                    .as_ref()
                    .filter(|(q, ww, _)| *q == self.q && *ww == self.whole_word)
                    .cloned()
                    .map(|(_, _, s)| s);
                if let (Some(search), Some(regex)) = (cached, self.regex.clone()) {
                    let (items, more) = self.grep_items(&search, &regex);
                    // 与各 compute_* 一致：发 Results 前记录（否则 hidden 切换
                    // 后 resume 会重放过滤前的旧结果）
                    self.last_results = Some((items.clone(), more, None));
                    out.push(Outbound::Results { seq: self.seq, mode: Mode::Grep, items, more, note: None });
                }
            }
            // 提前返回已保证 Grep / Files 之外不可达（新模式不回显）
            _ => {}
        }
        out
    }

    /// split：钳制到 0.2–0.6 后写 storage（页面随后用它重排左右栏）。
    fn on_split(&mut self, ratio: f64, bridge: &dyn HostBridge) -> Vec<Outbound> {
        let clamped = ratio.clamp(SPLIT_RANGE.0, SPLIT_RANGE.1);
        let _ = bridge.storage_set(SPLIT_KEY, &clamped.to_string());
        Vec::new()
    }

    /// cursor：查表 → 取文本（lines 用编辑器快照；其余先 document 实时内容、
    /// 未命中回落 stat + read_file）→ 开窗 → 高亮 → preview。
    /// 未知 id 静默；成功查表即记录 `active_id`（resume 恢复活动行用）。
    fn on_cursor(&mut self, id: &str, bridge: &dyn HostBridge) -> Vec<Outbound> {
        let Some(&(ref path, line, _)) = self.table.get(id) else {
            // 未知 id 静默忽略（设计稿 §6）：迟到的旧 id 对用户不可操作，
            // 报错只会把正常弹窗变成错误态
            return Vec::new();
        };
        let (path, line) = (path.clone(), line);
        // 记录活动行：无论预览成功与否，页面光标确实停在这一行
        self.active_id = Some(id.to_string());
        // 取 (全文, 已拆行)。Lines 模式不触宿主（借用快照与拆行缓存）；同路径
        // live_lines 命中直接借用缓存行（不调宿主不重拆）；其余模式 document
        // 优先（实时内容，含未保存修改），未命中回落磁盘读取
        let source = if self.mode == Mode::Lines {
            // 先填充拆行缓存（可变借用随调用结束），随后按字段分别不可变借用
            // ——两个借用 disjoint，可与开窗共用
            self.fill_snapshot_lines();
            let Some(snap) = self.editor.as_ref() else {
                // 无快照时结果表为空，cursor 不可达；防御性静默
                return Vec::new();
            };
            let Some(lines) = self.snap_lines.as_deref() else {
                return Vec::new();
            };
            CursorText::Borrowed { text: snap.text.as_str(), lines }
        } else if let Some((_, text, lines)) = self.live_lines.get(&path) {
            CursorText::Borrowed { text, lines }
        } else {
            let rel = rel_to_root(&path, &self.root).unwrap_or(&path).to_string();
            match bridge.document(&rel) {
                Ok(doc) => {
                    // 含 NUL 字节视为二进制（document 与 read_file 同一判定）
                    if doc.text.contains('\0') {
                        return vec![Outbound::PreviewError { id: id.to_string(), msg: "二进制文件".into() }];
                    }
                    let lines = split_lines(&doc.text);
                    // 容量控制：条数到上限整体清空再插（实时预览缓存精度优先）
                    if self.live_lines.len() >= LIVE_LINES_CAP {
                        self.live_lines.clear();
                    }
                    // 原文一并入缓存：开窗的 &str 直接借用缓存值（不重拼不重复持有）
                    self.live_lines.insert(path.clone(), (doc.version, doc.text.clone(), lines));
                    let (_, text, lines) = self.live_lines.get(&path).unwrap();
                    CursorText::Borrowed { text, lines }
                }
                Err(_) => {
                    // 回落磁盘路径：mtime 失效缓存，stat 失败按 None 处理。
                    // preview_cache 只存全文，行拆分现算 → 产出 owned
                    let mtime = bridge.stat(&path).ok().and_then(|s| s.modified);
                    let text = match self.preview_cache.get(&path, mtime) {
                        Some(text) => text.to_string(),
                        None => match bridge.read_file(&path) {
                            Ok(text) => {
                                self.preview_cache.insert(path.clone(), mtime, text.clone());
                                text
                            }
                            Err(e) => {
                                return vec![Outbound::PreviewError {
                                    id: id.to_string(),
                                    msg: format!("读取失败：{e}"),
                                }];
                            }
                        },
                    };
                    // 含 NUL 字节视为二进制（read_file 只能回 UTF-8，NUL 是二进制的信号）
                    if text.contains('\0') {
                        return vec![Outbound::PreviewError { id: id.to_string(), msg: "二进制文件".into() }];
                    }
                    let lines = split_lines(&text);
                    CursorText::Owned { text, lines }
                }
            }
        };
        let (text, lines) = source.parts();
        // 居中：files / buffers 固定看文件头；其余（grep / lines / diagnostics /
        // symbols）居中到匹配行
        let center = if matches!(self.mode, Mode::Files | Mode::Buffers) { 0 } else { line };
        let win = window(text, lines, center);
        // 高亮：grep 用同一份本地正则对窗口内行算 hl；lines 只标活动行（用
        // results 里该 item 的 hl 区间）；其余模式无高亮
        let hl = match self.mode {
            Mode::Grep => match &self.regex {
                Some(regex) => highlight_all(regex, &win.lines, win.first),
                None => Vec::new(),
            },
            Mode::Lines => self
                .last_results
                .as_ref()
                .and_then(|(items, _, _)| items.iter().find(|i| i.id == id))
                .map(|i| {
                    i.hl.iter().map(|&(s, e)| PreviewHl { line, col: s, len: e - s }).collect::<Vec<_>>()
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        vec![Outbound::Preview {
            id: id.to_string(),
            path: rel_to_root(&path, &self.root).unwrap_or(&path).to_string(),
            line: center,
            first: win.first,
            lines: win.lines,
            hl,
            big: win.big,
        }]
    }

    /// open：查表 → 打开（buffers 用 `open_editor(abs, None)` 打开文件本身；
    /// 其余模式 `open_location(path, line, col)` 定位到首个匹配列，Telescope
    /// 行为）→ opened + 记历史 / error。open 是用户主动动作，未知 id 仍报错
    /// 提示。
    fn on_open(&mut self, id: &str, bridge: &dyn HostBridge) -> Vec<Outbound> {
        let Some(&(ref path, line, col)) = self.table.get(id) else {
            return vec![Outbound::Error { msg: "未知的结果 id".into() }];
        };
        let path = path.clone();
        let result = if self.mode == Mode::Buffers {
            // buffers 打开文件（不定位：位置由 IDE 自身的标签页状态决定）
            bridge.open_editor(&path, None)
        } else {
            bridge.open_location(&path, line, col)
        };
        match result {
            Ok(()) => {
                // 打开成功才算一次有效查询：记入当前模式的历史
                self.record_history(bridge);
                vec![Outbound::Opened]
            }
            Err(e) => vec![Outbound::Error { msg: format!("打开失败：{e}") }],
        }
    }

    /// grep 主流程（设计稿 §5.1）：空查询清列表；正则失败发 error 不调宿主；
    /// 有当前 q 的缓存不调宿主；否则放大 2 倍调 search_text 后过滤截断。
    /// 所有错误路径（含正则错误）都清空结果表，迟到 cursor 不得用旧表出预览。
    fn compute_grep(&mut self, bridge: &dyn HostBridge) -> Vec<Outbound> {
        if self.q.is_empty() {
            // 空查询：清空列表（页面显示「输入正则开始搜索」）
            self.regex = None;
            self.table.clear();
            self.last_results = Some((Vec::new(), false, None));
            return vec![Outbound::Results { seq: self.seq, mode: Mode::Grep, items: Vec::new(), more: false, note: None }];
        }
        let case_sensitive = self.settings.case_mode.resolve(&self.q);
        let matcher = match search::build_matcher(&self.q, case_sensitive, self.whole_word) {
            Ok(matcher) => matcher,
            // 非法正则：发 error 且不调宿主；结果表与 last_results 一并清空（R3）
            Err(e) => {
                self.regex = None;
                return self.fail(format!("正则错误：{e}"));
            }
        };
        self.regex = Some(matcher.regex.clone());
        let mut out = Vec::new();
        let cached = self
            .grep_cache
            .as_ref()
            .filter(|(q, ww, _)| *q == self.q && *ww == self.whole_word)
            .cloned()
            .map(|(_, _, s)| s);
        // 缓存命中则不调宿主也不发 busy；否则放大 2 倍调 search_text（N5：过滤
        // 在客户端，放大倍数越大宿主对每个命中文件二次加载越慢；上限与宿主一致 10_000）
        let mut called_host = false;
        let search = if let Some(search) = cached {
            search
        } else {
            called_host = true;
            out.push(Outbound::Busy { on: true });
            let limit = self.settings.max_results.saturating_mul(2).min(10_000);
            let query = TextQuery {
                // pattern 原样传入：字面量与正则两种情况下宿主语义一致；
                // 字面量（regex=false）走宿主 fixed_strings 的 SIMD 快路径
                pattern: self.q.clone(),
                regex: !matcher.literal,
                case_sensitive,
                // 整词匹配透传宿主（本地侧由 build_matcher 的 \b 边界承担）
                whole_word: self.whole_word,
                include: Vec::new(),
                exclude: Vec::new(),
            };
            // N4：每次宿主搜索计时写 Info 日志（IDE 日志定位「一直搜索中」用）
            let started = Instant::now();
            match bridge.search_text(&query, limit) {
                Ok(search) => {
                    host::log(
                        LogLevel::Info,
                        &format!(
                            "picker search: literal={} ms={} hits={} limit_hit={}",
                            matcher.literal,
                            started.elapsed().as_millis(),
                            search.matches.len(),
                            search.limit_hit
                        ),
                    );
                    self.grep_cache = Some((self.q.clone(), self.whole_word, search.clone()));
                    search
                }
                Err(e) => {
                    // 宿主失败：结果表清空，只收转圈后按错误类别发文案；发 Error
                    // 的分支再经 fail() 清 last_results（R3：resume 不重放旧结果）
                    self.table.clear();
                    out.push(Outbound::Busy { on: false });
                    match e {
                        // 用户主动取消（弹窗切换 / 新查询打断）：不是故障，不报错
                        Error::Cancelled => {}
                        // 未授权：给出可操作的中文指引
                        Error::Denied(_) => {
                            out.extend(self.fail("需要在 Settings › Plugins 授权 project.read".into()));
                        }
                        other => {
                            // 搜索失败：附细化关键词提示（T8，真机验收修正）
                            out.extend(self.fail(format!("搜索失败：{other}（请细化关键词）")));
                        }
                    }
                    return out;
                }
            }
        };
        let (items, more) = self.grep_items(&search, &matcher.regex);
        // 发 Results 前记录（resume 与模式往返恢复用）
        self.last_results = Some((items.clone(), more, None));
        out.push(Outbound::Results { seq: self.seq, mode: Mode::Grep, items, more, note: None });
        if called_host {
            // 走过宿主调用：结果之后收掉转圈
            out.push(Outbound::Busy { on: false });
        }
        out
    }

    /// 从一份 TextSearch 过滤出 items（同时刷新 id 表）。
    /// - `search`: 宿主搜索结果（或缓存）
    /// - `regex`: 当前正则（对每条 line 文本求 hl）
    /// - 返回：(items, more)；more = limit_hit || 去重后条数 > maxResults
    ///
    /// 宿主按 occurrence 返回 `TextMatch`（`ide-host` workspace.rs），Telescope
    /// 语义是每行一条：按 `(path, line)` 去重、保留首个 col（hl 本就覆盖整行
    /// 全部匹配），id 只到行。
    fn grep_items(&mut self, search: &TextSearch, regex: &Regex) -> (Vec<Item>, bool) {
        let filtered = search::filter_grep(
            search,
            &self.root,
            self.allowlist.as_ref(),
            self.show_hidden,
            &self.settings.exclude,
        );
        let mut seen = HashSet::new();
        let deduped: Vec<&openidea_plugin::TextMatch> = filtered
            .into_iter()
            .filter(|m| seen.insert((m.location.path.clone(), m.location.range.start.line)))
            .collect();
        let more = search.limit_hit || deduped.len() > self.settings.max_results as usize;
        self.table.clear();
        let items = deduped
            .iter()
            .take(self.settings.max_results as usize)
            .map(|m| {
                let path = m.location.path.clone();
                let rel = rel_to_root(&path, &self.root).unwrap_or(&path).to_string();
                let line = m.location.range.start.line;
                let col = m.location.range.start.character;
                // 同行多匹配已去重：id 只到行
                let id = format!("{path}:{line}");
                let hl = regex_hl(regex, &m.line);
                self.table.insert(id.clone(), (path, line, col));
                // col / flag / kind / tone 是新模式的扩展字段：grep 保持 None
                //（None 不序列化，wire 输出与旧协议完全一致）
                Item { id, path: rel, line: Some(line), text: Some(m.line.clone()), hl, col: None, flag: None, kind: None, tone: None }
            })
            .collect();
        (items, more)
    }

    /// files 主流程（设计稿 §5.2）：候选打分排序、截断、刷新 id 表。
    /// 不调宿主（候选在会话里）。
    fn compute_files(&mut self) -> Vec<Outbound> {
        // find_files 失败：每次进入 files 模式都要可见（不只 ready 那一次）；
        // 结果表与 last_results 一并清空（R3：resume 不重放旧结果）
        if let Some(err) = self.find_error.clone() {
            return self.fail(err);
        }
        let ranked = search::rank_files(
            &self.candidates,
            &self.q,
            self.show_hidden,
            self.settings.max_results as usize,
        );
        let more = ranked.more;
        self.table.clear();
        let mut items = Vec::new();
        for (idx, hl) in ranked.hits {
            let key = &self.candidates[idx];
            // 绝对路径用 find_files 原始路径（candidate_abs 一一对应），不重拼
            let abs = self.candidate_abs[idx].clone();
            let id = abs.clone();
            self.table.insert(id.clone(), (abs, 0, 0));
            items.push(Item { id, path: key.clone(), line: None, text: None, hl, col: None, flag: None, kind: None, tone: None });
        }
        // 发 Results 前记录（resume 与模式往返恢复用）
        self.last_results = Some((items.clone(), more, None));
        vec![Outbound::Results { seq: self.seq, mode: Mode::Files, items, more, note: None }]
    }

    /// buffers 主流程：候选为建会话时取样的 `open_editors`（标签页顺序），
    /// 不调宿主。空查询：按标签页顺序取前 max_results；有查询：`rank_strings`
    /// 对相对路径打分，hl 作用于路径。flag 标记脏缓冲与活动编辑器。
    fn compute_buffers(&mut self) -> Vec<Outbound> {
        // 数据源加载失败（撤权等）：每次查询都回同款 error——与 compute_files
        // 对 find_error 的既有模式一致（R2/H2：空 results 会以「无匹配」盖掉
        // 错误提示，故不得回 results）
        if let Some(err) = self.init_error.clone() {
            return self.fail(err);
        }
        let limit = self.settings.max_results as usize;
        self.table.clear();
        let (items, more) = if self.q.is_empty() {
            // 空查询：保持标签页顺序取前 limit，无高亮
            let more = self.open_editors.len() > limit;
            let mut items = Vec::new();
            for ed in self.open_editors.iter().take(limit) {
                let abs = ed.path.clone();
                let rel = rel_to_root(&abs, &self.root).unwrap_or(&abs).to_string();
                let id = abs.clone();
                // buffers 无行语义：table 定位 (abs, 0, 0)，open 走 open_editor
                self.table.insert(id.clone(), (abs, 0, 0));
                items.push(Item {
                    id,
                    path: rel,
                    line: None,
                    text: None,
                    hl: Vec::new(),
                    col: None,
                    kind: None,
                    // 未保存的 ● 用 warning 色（R10）
                    tone: ed.dirty.then_some(Tone::Warning),
                    flag: buffers_flag(ed.dirty, ed.active),
                });
            }
            (items, more)
        } else {            // 有查询：相对路径作展示 / 打分键（与 files 一致，根外退回绝对路径）
            let keys: Vec<String> = self
                .open_editors
                .iter()
                .map(|ed| rel_to_root(&ed.path, &self.root).unwrap_or(&ed.path).to_string())
                .collect();
            let ranked = search::rank_strings(&keys, &self.q, limit);
            let mut items = Vec::new();
            for (idx, hl) in ranked.hits {
                let ed = &self.open_editors[idx];
                let abs = ed.path.clone();
                let id = abs.clone();
                self.table.insert(id.clone(), (abs, 0, 0));
                items.push(Item {
                    id,
                    path: keys[idx].clone(),
                    line: None,
                    text: None,
                    hl,
                    col: None,
                    kind: None,
                    // 未保存的 ● 用 warning 色（R10）
                    tone: ed.dirty.then_some(Tone::Warning),
                    flag: buffers_flag(ed.dirty, ed.active),
                });
            }
            (items, ranked.more)
        };
        // 发 Results 前记录（resume 与模式往返恢复用）
        self.last_results = Some((items.clone(), more, None));
        vec![Outbound::Results { seq: self.seq, mode: Mode::Buffers, items, more, note: None }]
    }

    /// lines 主流程：数据源为编辑器快照全文拆行（首次拆行入缓存，后续查询
    /// 复用），候选下标即 0-based 行号，不调宿主。无快照报错并清表；空查询
    /// 回空 results（页面显示引导语）；有查询 `rank_lines` 打分，col 取首个
    /// 命中区间起点，超 50000 行带 note。
    fn compute_lines(&mut self) -> Vec<Outbound> {
        // 快照小字段先拷出（行缓存经 snapshot_lines 借用，借用块内不能动 self）
        let (abs, rel) = match self.editor.as_ref() {
            Some(snap) => (snap.path.clone(), snap.rel.clone()),
            // 无焦点编辑器快照：报错并清空结果表（迟到 cursor 不得用旧表出预览）；
            // init_error 有值时优先用它（R2/H2：撤权提示不得被误导性的「聚焦
            // 编辑器」顶替）
            None => {
                let msg = self
                    .init_error
                    .clone()
                    .unwrap_or_else(|| "需要先聚焦一个编辑器".into());
                return self.fail(msg);
            }
        };
        if self.q.is_empty() {
            // 空查询：清表回空 results
            self.table.clear();
            self.last_results = Some((Vec::new(), false, None));
            return vec![Outbound::Results { seq: self.seq, mode: Mode::Lines, items: Vec::new(), more: false, note: None }];
        }
        // 借用块：rank 在行缓存引用上算，命中行文本拷出（Item 需要 owned）；
        // q / limit 先拷出——闭包捕获 lines（源自 &mut self loan），块内不能再借 self
        let q = self.q.clone();
        let limit = self.settings.max_results as usize;
        let (rows, more, note) = match self.snapshot_lines() {
            Some(lines) => {
                let (ranked, truncated) = search::rank_lines(lines, &q, limit);
                // 截断提示文案与 search::RANK_LINES_CAP 同源
                let note = truncated.then(|| format!("文件过大，仅搜索前 {} 行", search::RANK_LINES_CAP));
                let rows: LineRows =
                    ranked.hits.into_iter().map(|(idx, hl)| (idx, hl, lines[idx].clone())).collect();
                (rows, ranked.more, note)
            }
            // 上方已确认有快照：snapshot_lines 只会因无快照为 None，防御性报错
            //（fail 同步清 table 与 last_results）
            None => return self.fail("需要先聚焦一个编辑器".into()),
        };
        self.table.clear();
        let mut items = Vec::new();
        for (idx, hl, line_text) in rows {
            let line = idx as u32;
            // col = 首个命中区间的起点（打开时定位到第一处命中）
            let col = hl.first().map_or(0, |(s, _)| *s);
            let id = format!("{abs}:{line}");
            self.table.insert(id.clone(), (abs.clone(), line, col));
            items.push(Item {
                id,
                path: rel.clone(),
                line: Some(line),
                text: Some(line_text),
                hl,
                col: Some(col),
                kind: None,
                tone: None,
                flag: None,
            });
        }
        // 发 Results 前记录（resume 与实时预览的活动行 hl 都从这里取）
        self.last_results = Some((items.clone(), more, note.clone()));
        vec![Outbound::Results { seq: self.seq, mode: Mode::Lines, items, more, note }]
    }

    /// diagnostics 主流程：数据源为建会话时扁平化并排序的 `problems`，
    /// 不调宿主。空查询：全部按序取前 max_results；有查询：每条候选拼
    /// haystack = `message + " " + rel_path` 打分，hl 只保留落在 message
    /// 范围内（end ≤ message 的 UTF-16 长度）的区间。
    fn compute_diagnostics(&mut self) -> Vec<Outbound> {
        // 数据源加载失败（撤权 / 无焦点编辑器）：每次查询都回同款 error（R2/H2，
        // 与 compute_buffers 一致）
        if let Some(err) = self.init_error.clone() {
            return self.fail(err);
        }
        let limit = self.settings.max_results as usize;
        if self.q.is_empty() {
            // 空查询：全部按 flatten 序取前 limit，无高亮
            self.table.clear();
            let more = self.problems.len() > limit;
            let mut items = Vec::new();
            for p in self.problems.iter().take(limit) {
                let id = format!("{}:{}:{}", p.path, p.line, p.col);
                self.table.insert(id.clone(), (p.path.clone(), p.line, p.col));
                let (tone, flag) = diag_tone_flag(p.severity);
                items.push(Item {
                    id,
                    path: rel_to_root(&p.path, &self.root).unwrap_or(&p.path).to_string(),
                    line: Some(p.line),
                    text: Some(p.message.clone()),
                    hl: Vec::new(),
                    col: Some(p.col),
                    kind: None,
                    tone,
                    flag: Some(flag.into()),
                });
            }
            self.last_results = Some((items.clone(), more, None));
            return vec![Outbound::Results { seq: self.seq, mode: Mode::Diagnostics, items, more, note: None }];
        }
        // 有查询：拼 haystack 打分（message + 相对路径都参与匹配，Telescope 语义），
        // 再把命中下标映射回候选项
        let haystacks: Vec<String> = self
            .problems
            .iter()
            .map(|p| {
                let rel = rel_to_root(&p.path, &self.root).unwrap_or(&p.path);
                format!("{} {rel}", p.message)
            })
            .collect();
        let ranked = search::rank_strings(&haystacks, &self.q, limit);
        let more = ranked.more;
        self.table.clear();
        let mut items = Vec::new();
        for (idx, hl) in ranked.hits {
            let p = &self.problems[idx];
            // hl 只保留消息范围内的区间：路径部分（及分隔空格）命中的区间
            // 换算后必然越过 message 的 UTF-16 长度，直接滤掉
            let msg_units = p.message.chars().map(char::len_utf16).sum::<usize>() as u32;
            let hl: Vec<(u32, u32)> = hl.into_iter().filter(|&(_, end)| end <= msg_units).collect();
            let id = format!("{}:{}:{}", p.path, p.line, p.col);
            self.table.insert(id.clone(), (p.path.clone(), p.line, p.col));
            let (tone, flag) = diag_tone_flag(p.severity);
            items.push(Item {
                id,
                path: rel_to_root(&p.path, &self.root).unwrap_or(&p.path).to_string(),
                line: Some(p.line),
                text: Some(p.message.clone()),
                hl,
                col: Some(p.col),
                kind: None,
                tone,
                flag: Some(flag.into()),
            });
        }
        // 发 Results 前记录（resume 与模式往返恢复用）
        self.last_results = Some((items.clone(), more, None));
        vec![Outbound::Results { seq: self.seq, mode: Mode::Diagnostics, items, more, note: None }]
    }

    /// symbols 主流程：空查询清表回空 results（不调宿主）；有查询调宿主
    /// `symbols(q, 500)`，出站顺序 Busy(true) → Results → Busy(false)，错误
    /// 分类与文案与 compute_grep 一致。hl 对单元素 `[name]` 打分取命中区间
    /// （宿主的模糊规则与 nucleo 不同时可能无命中 → hl 置空）。
    fn compute_symbols(&mut self, bridge: &dyn HostBridge) -> Vec<Outbound> {
        if self.q.is_empty() {
            // 空查询：清表回空 results，不调宿主
            self.table.clear();
            self.last_results = Some((Vec::new(), false, None));
            return vec![Outbound::Results { seq: self.seq, mode: Mode::Symbols, items: Vec::new(), more: false, note: None }];
        }
        let mut out = vec![Outbound::Busy { on: true }];
        match bridge.symbols(&self.q, 500) {
            Err(e) => {
                // 宿主失败：结果表清空，只收转圈后按错误类别发文案（与 grep 同
                // 文案）；发 Error 的分支再经 fail() 清 last_results（R3）
                self.table.clear();
                out.push(Outbound::Busy { on: false });
                match e {
                    // 用户主动取消（弹窗切换 / 新查询打断）：不是故障，不报错
                    Error::Cancelled => {}
                    // 未授权：给出可操作的中文指引
                    Error::Denied(_) => {
                        out.extend(self.fail("需要在 Settings › Plugins 授权 project.read".into()));
                    }
                    other => {
                        out.extend(self.fail(format!("搜索失败：{other}（请细化关键词）")));
                    }
                }
                out
            }
            Ok(symbols) => {
                let limit = self.settings.max_results as usize;
                let more = symbols.len() > limit;
                self.table.clear();
                let mut items = Vec::new();
                for sym in symbols.iter().take(limit) {
                    let abs = sym.location.path.clone();
                    let line = sym.location.range.start.line;
                    let col = sym.location.range.start.character;
                    let id = format!("{abs}:{line}:{col}");
                    // hl 对单元素 [name] 打分：宿主的模糊规则与 nucleo 不同时
                    // 可能无命中 → 空区间（不高亮）
                    let hl = search::rank_strings(std::slice::from_ref(&sym.name), &self.q, 1)
                        .hits
                        .pop()
                        .map(|(_, hl)| hl)
                        .unwrap_or_default();
                    self.table.insert(id.clone(), (abs, line, col));
                    items.push(Item {
                        id,
                        path: rel_to_root(&sym.location.path, &self.root)
                            .unwrap_or(&sym.location.path)
                            .to_string(),
                        line: Some(line),
                        text: Some(sym.name.clone()),
                        hl,
                        col: Some(col),
                        kind: Some(sym.kind.clone()),
                        tone: None,
                        flag: None,
                    });
                }
                // 发 Results 前记录（resume 与模式往返恢复用）
                self.last_results = Some((items.clone(), more, None));
                out.push(Outbound::Results { seq: self.seq, mode: Mode::Symbols, items, more, note: None });
                // 走过宿主调用：结果之后收掉转圈
                out.push(Outbound::Busy { on: false });
                out
            }
        }
    }

    /// 文档符号主流程：数据源为建会话时取样的 `doc_symbols`（当前文件的
    /// 语言服务器符号，已按行号升序——大纲顺序），不调宿主。init_error 有值
    /// → 回 Error（与 buffers 同款）；空查询全部按序取前 max_results（超出
    /// `more`，`hl = []`）；有查询对 name 列表 `rank_strings` 过滤，hl 落在
    /// name 上。
    fn compute_doc_symbols(&mut self) -> Vec<Outbound> {
        // 数据源加载失败（撤权 / 无焦点编辑器）：每次查询都回同款 error
        //（R2/H2，与 compute_buffers 一致）
        if let Some(err) = self.init_error.clone() {
            return self.fail(err);
        }
        let limit = self.settings.max_results as usize;
        // 候选 → 结果行的小工具：id = "{abs}:{line}:{col}"，table 记 (abs, line, col)，
        // 路径展示相对根（根外退回绝对路径）
        let make_item = |sym: &openidea_plugin::SymbolInfo, hl: Vec<(u32, u32)>| {
            let abs = sym.location.path.clone();
            let line = sym.location.range.start.line;
            let col = sym.location.range.start.character;
            let id = format!("{abs}:{line}:{col}");
            (id, abs, line, col, hl, sym.name.clone(), sym.kind.clone())
        };
        let (items, more) = if self.q.is_empty() {
            // 空查询：全部按大纲顺序取前 limit，无高亮
            let more = self.doc_symbols.len() > limit;
            self.table.clear();
            let mut items = Vec::new();
            for sym in self.doc_symbols.iter().take(limit) {
                let (id, abs, line, col, _, name, kind) = make_item(sym, Vec::new());
                self.table.insert(id.clone(), (abs, line, col));
                items.push(Item {
                    id,
                    path: rel_to_root(&sym.location.path, &self.root).unwrap_or(&sym.location.path).to_string(),
                    line: Some(line),
                    text: Some(name),
                    hl: Vec::new(),
                    col: Some(col),
                    kind: Some(kind),
                    tone: None,
                    flag: None,
                });
            }
            (items, more)
        } else {
            // 有查询：对 name 打分过滤
            let names: Vec<String> = self.doc_symbols.iter().map(|s| s.name.clone()).collect();
            let ranked = search::rank_strings(&names, &self.q, limit);
            let more = ranked.more;
            self.table.clear();
            let mut items = Vec::new();
            for (idx, hl) in ranked.hits {
                let sym = &self.doc_symbols[idx];
                let (id, abs, line, col, hl, name, kind) = make_item(sym, hl);
                self.table.insert(id.clone(), (abs, line, col));
                items.push(Item {
                    id,
                    path: rel_to_root(&sym.location.path, &self.root).unwrap_or(&sym.location.path).to_string(),
                    line: Some(line),
                    text: Some(name),
                    hl,
                    col: Some(col),
                    kind: Some(kind),
                    tone: None,
                    flag: None,
                });
            }
            (items, more)
        };
        // 发 Results 前记录（resume 与模式往返恢复用）
        self.last_results = Some((items.clone(), more, None));
        vec![Outbound::Results { seq: self.seq, mode: Mode::DocSymbols, items, more, note: None }]
    }

    /// 把当前查询记入本模式的历史（q 非空且列表有变化时回写 storage；
    /// save 失败静默）。open 成功与弹窗关闭（lib.rs）两处调用。
    pub fn record_history(&mut self, bridge: &dyn HostBridge) {
        if !self.q.is_empty() && crate::history::push(&mut self.history, &self.q) {
            crate::history::save(bridge, self.mode, &self.history);
        }
    }

    /// 确保快照拆行缓存已填充（首次调用时对快照全文拆行；无快照不填）。
    /// 独立于 [`Self::snapshot_lines`]：on_cursor 需要同时借用快照原文与
    /// 行缓存，先调这里填充（可变借用即结束），再按字段分别不可变借用。
    fn fill_snapshot_lines(&mut self) {
        if self.snap_lines.is_none()
            && let Some(snap) = self.editor.as_ref()
        {
            self.snap_lines = Some(split_lines(&snap.text));
        }
    }

    /// 快照全文的已拆行（首次调用填充，之后直接返回缓存引用；`None`：会话
    /// 无焦点编辑器快照）。compute_lines 用：借用在调用返回后持续，故行文本
    /// 必须在借用块内拷出（Item 需要 owned）。
    fn snapshot_lines(&mut self) -> Option<&Vec<String>> {
        self.fill_snapshot_lines();
        self.snap_lines.as_ref()
    }

    /// 标记本次 init 为 resume：`initial_messages` 将恢复上次的查询、结果与
    /// 活动行（lib.rs 的 resume 命令在恢复会话后调用）。同时失效实时预览与
    /// 磁盘预览缓存——关闭到恢复之间文件可能被改，恢复后的 cursor 重新取
    /// 实时内容。
    pub fn set_resuming(&mut self) {
        self.resuming = true;
        self.live_lines.clear();
        self.preview_cache = PreviewCache::new();
    }
}

/// buffers 结果行的 flag：脏缓冲 `●`、活动编辑器 `当前`，两者都有 `● 当前`。
fn buffers_flag(dirty: bool, active: bool) -> Option<String> {
    match (dirty, active) {
        (true, true) => Some("● 当前".into()),
        (true, false) => Some("●".into()),
        (false, true) => Some("当前".into()),
        (false, false) => None,
    }
}

/// severity → (页面语气标签, 结果行前缀标记)：error ✖ / warning ⚠ /
/// info ℹ / hint ⚑。
fn diag_tone_flag(severity: openidea_plugin::Severity) -> (Option<crate::proto::Tone>, &'static str) {
    match severity {
        openidea_plugin::Severity::Error => (Some(crate::proto::Tone::Error), "✖"),
        openidea_plugin::Severity::Warning => (Some(crate::proto::Tone::Warning), "⚠"),
        openidea_plugin::Severity::Info => (Some(crate::proto::Tone::Info), "ℹ"),
        openidea_plugin::Severity::Hint => (Some(crate::proto::Tone::Hint), "⚑"),
    }
}

/// 读 storage 里的分栏比例：缺失 / 非法 / 越界回落 [`DEFAULT_SPLIT`]。
fn read_split(bridge: &dyn HostBridge) -> f64 {
    let Ok(Some(raw)) = bridge.storage_get(SPLIT_KEY) else {
        return DEFAULT_SPLIT;
    };
    let Ok(value) = raw.parse::<f64>() else {
        return DEFAULT_SPLIT;
    };
    if (SPLIT_RANGE.0..=SPLIT_RANGE.1).contains(&value) {
        value
    } else {
        DEFAULT_SPLIT
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::PreviewHl;

    /// 脱宿主假桥：固定搜索结果 + 内存 storage，记录调用；
    /// `search_err` / `open_err` 注入宿主失败（错误分类测试用）；
    /// `queries` 记录每次 search_text 收到的 (pattern, regex 标志)；
    /// `limits` 记录每次 search_text 收到的放大上限（N5）。
    /// 新模式通道：`symbols` / `documents` 注入返回值（未注入 → NotFound），
    /// `open_editor_calls` 记录 open_editor 的 (path, selection 是否 Some)；
    /// `open_editors` / `problems` 骨架期无注入需求，固定 NotFound。
    struct FakeBridge {
        search: TextSearch,
        search_err: Option<Error>,
        open_err: Option<Error>,
        files: HashMap<String, String>,
        storage: std::cell::RefCell<HashMap<String, String>>,
        search_calls: std::cell::RefCell<u32>,
        queries: std::cell::RefCell<Vec<(String, bool)>>,
        limits: std::cell::RefCell<Vec<u32>>,
        /// search_text 每次收到的 whole_word：整词下推断言用。
        whole_words: std::cell::RefCell<Vec<bool>>,
        open_calls: std::cell::RefCell<Vec<(String, u32, u32)>>,
        open_editor_calls: std::cell::RefCell<Vec<(String, bool)>>,
        symbols: std::cell::RefCell<Option<Vec<openidea_plugin::SymbolInfo>>>,
        /// symbols 调用注入错误（错误分类测试）；优先于注入结果。
        symbols_err: Option<Error>,
        /// symbols 每次调用的 (query, limit)：symbols 模式宿主调用计数 / 参数断言。
        symbol_calls: std::cell::RefCell<Vec<(String, u32)>>,
        documents: std::cell::RefCell<HashMap<String, openidea_plugin::Document>>,
        /// document 调用计数：实时预览同版本复用（不再调宿主）断言。
        document_calls: std::cell::RefCell<u32>,
    }

    impl FakeBridge {
        fn new(search: TextSearch) -> Self {
            Self {
                search,
                search_err: None,
                open_err: None,
                files: HashMap::new(),
                storage: std::cell::RefCell::new(HashMap::new()),
                search_calls: std::cell::RefCell::new(0),
                queries: std::cell::RefCell::new(Vec::new()),
                limits: std::cell::RefCell::new(Vec::new()),
                whole_words: std::cell::RefCell::new(Vec::new()),
                open_calls: std::cell::RefCell::new(Vec::new()),
                open_editor_calls: std::cell::RefCell::new(Vec::new()),
                symbols: std::cell::RefCell::new(None),
                symbols_err: None,
                symbol_calls: std::cell::RefCell::new(Vec::new()),
                documents: std::cell::RefCell::new(HashMap::new()),
                document_calls: std::cell::RefCell::new(0),
            }
        }

        fn with_file(mut self, path: &str, text: &str) -> Self {
            self.files.insert(path.into(), text.into());
            self
        }

        /// 注入 symbols 查询的返回值（symbols 模式测试用）。
        fn with_symbols(mut self, symbols: Vec<openidea_plugin::SymbolInfo>) -> Self {
            self.symbols = std::cell::RefCell::new(Some(symbols));
            self
        }

        /// 注入一份打开文档（lines 模式测试用；versioned document）。
        fn with_document(self, path: &str, document: openidea_plugin::Document) -> Self {
            self.documents.borrow_mut().insert(path.into(), document);
            self
        }

        /// 预置 storage 值（测试非法 / 越界回落用）。
        fn set_storage(&self, key: &str, value: &str) {
            self.storage.borrow_mut().insert(key.into(), value.into());
        }

        /// 读 storage 值。
        fn get_storage(&self, key: &str) -> Option<String> {
            self.storage.borrow().get(key).cloned()
        }
    }

    fn text_match(path: &str, line: u32, line_text: &str) -> openidea_plugin::TextMatch {
        text_match_at(path, line, 0, line_text)
    }

    /// 同 [`text_match`](fn.text_match.html) 但可指定匹配起点列。
    fn text_match_at(
        path: &str,
        line: u32,
        col: u32,
        line_text: &str,
    ) -> openidea_plugin::TextMatch {
        openidea_plugin::TextMatch {
            location: openidea_plugin::Location {
                path: path.into(),
                range: openidea_plugin::Range {
                    start: openidea_plugin::Position::new(line, col),
                    end: openidea_plugin::Position::new(line, col + 3),
                },
            },
            line: line_text.into(),
        }
    }

    impl HostBridge for FakeBridge {
        fn search_text(&self, query: &TextQuery, limit: u32) -> Result<TextSearch, Error> {
            *self.search_calls.borrow_mut() += 1;
            self.queries.borrow_mut().push((query.pattern.clone(), query.regex));
            self.limits.borrow_mut().push(limit);
            self.whole_words.borrow_mut().push(query.whole_word);
            if let Some(e) = &self.search_err {
                return Err(e.clone());
            }
            Ok(self.search.clone())
        }
        fn read_file(&self, path: &str) -> Result<String, Error> {
            self.files.get(path).cloned().ok_or_else(|| Error::NotFound(path.to_string()))
        }
        fn stat(&self, path: &str) -> Result<FileStat, Error> {
            self.files
                .contains_key(path)
                .then_some(FileStat { kind: openidea_plugin::FileKind::File, size: 0, modified: None })
                .ok_or_else(|| Error::NotFound(path.to_string()))
        }
        fn open_location(&self, path: &str, line: u32, column: u32) -> Result<(), Error> {
            self.open_calls.borrow_mut().push((path.to_string(), line, column));
            if let Some(e) = &self.open_err {
                return Err(e.clone());
            }
            Ok(())
        }
        fn storage_get(&self, key: &str) -> Result<Option<String>, Error> {
            Ok(self.storage.borrow().get(key).cloned())
        }
        fn storage_set(&self, key: &str, value: &str) -> Result<(), Error> {
            self.storage.borrow_mut().insert(key.into(), value.into());
            Ok(())
        }
        fn open_editors(&self) -> Result<Vec<openidea_plugin::OpenEditor>, Error> {
            // 骨架期无注入需求：固定 NotFound（buffers 候选测试后续任务再注入）
            Err(Error::NotFound("mock".into()))
        }
        fn problems(&self, _path: Option<&str>) -> Result<Vec<openidea_plugin::FileProblems>, Error> {
            Err(Error::NotFound("mock".into()))
        }
        fn symbols(&self, query: &str, limit: u32) -> Result<Vec<openidea_plugin::SymbolInfo>, Error> {
            // 记录 (query, limit) 供调用参数断言；注入错误优先；未注入 → NotFound("mock")
            self.symbol_calls.borrow_mut().push((query.to_string(), limit));
            if let Some(e) = &self.symbols_err {
                return Err(e.clone());
            }
            self.symbols.borrow().clone().ok_or_else(|| Error::NotFound("mock".into()))
        }
        fn open_editor(&self, path: &str, selection: Option<openidea_plugin::Range>) -> Result<(), Error> {
            // 记录 path 与 selection 是否 Some（open 动作的定位语义测试用）
            self.open_editor_calls.borrow_mut().push((path.to_string(), selection.is_some()));
            Ok(())
        }
        fn document(&self, path: &str) -> Result<openidea_plugin::Document, Error> {
            // 计数供实时预览的同版本复用断言（同路径同版本第二次 cursor 不调宿主）
            *self.document_calls.borrow_mut() += 1;
            self.documents.borrow().get(path).cloned().ok_or_else(|| Error::NotFound("mock".into()))
        }
    }

    /// 默认设置快照（与 schema 默认一致）。
    fn default_settings() -> Settings {
        Settings {
            show_hidden: false,
            case_mode: crate::settings::CaseMode::Smart,
            max_results: 200,
            exclude: globset::GlobSet::empty(),
        }
    }

    /// 空 find_files 索引（无白名单、无候选、未截断）。
    fn empty_index() -> FileIndex {
        FileIndex { allowlist: None, candidates: Vec::new(), candidate_abs: Vec::new(), truncated: false }
    }

    /// 最小会话：grep 模式、根 /project、无白名单、无候选（设置用默认值直构，
    /// 不经宿主——session 单测脱宿主运行）。
    fn grep_session(bridge: &FakeBridge) -> Session {
        let _ = bridge;
        Session::new(Mode::Grep, default_settings(), "/project".into(), empty_index(), None, SessionExtra::default())
    }

    /// 装一个 MockHost 并返回守卫（活到测试结束）：N4 的耗时日志走
    /// `host::log`，无 mock 时 `host::log` 会 panic；guard 是线程本地的，
    /// 并行测试互不影响。走宿主成功路径（会写日志）的测试都需要。
    fn mock_host() -> openidea_plugin::mock::MockHost {
        openidea_plugin::mock::MockHost::install()
    }

    #[test]
    fn session_extra_default_scope_is_project() {
        // SessionExtra 缺省 scope = Project（工作区入口的 init 不带 scope 键）
        assert_eq!(SessionExtra::default().scope, Scope::Project);
    }

    #[test]
    fn split_reading_falls_back_to_default_on_bad_values() {
        let bridge = FakeBridge::new(TextSearch::default());
        // 缺失 → 0.4
        assert_eq!(super::read_split(&bridge), super::DEFAULT_SPLIT);
        // 非法字符串 → 0.4（验收 11）
        bridge.set_storage("splitRatio", "abc");
        assert_eq!(super::read_split(&bridge), 0.4);
        // 越界 → 0.4
        bridge.set_storage("splitRatio", "0.9");
        assert_eq!(super::read_split(&bridge), 0.4);
        // 合法 → 原值
        bridge.set_storage("splitRatio", "0.5");
        assert_eq!(super::read_split(&bridge), 0.5);
    }

    #[test]
    fn split_write_clamps_to_range() {
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Split { ratio: 0.9 }, &bridge);
        assert_eq!(bridge.get_storage("splitRatio").as_deref(), Some("0.6"), "写时钳到 0.6");
        session.handle(Inbound::Split { ratio: 0.1 }, &bridge);
        assert_eq!(bridge.get_storage("splitRatio").as_deref(), Some("0.2"), "写时钳到 0.2");
    }

    #[test]
    fn stale_seq_is_dropped() {
        let _mock = mock_host(); // 耗时日志走 host::log，需要 mock
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Query { q: "a".into(), seq: 5 }, &bridge);
        let out = session.handle(Inbound::Query { q: "b".into(), seq: 3 }, &bridge);
        assert!(out.is_empty(), "过期 seq 不响应");
        assert_eq!(*bridge.search_calls.borrow(), 1, "过期请求不调宿主");
    }

    #[test]
    fn grep_search_limit_is_double_max_results() {
        let _mock = mock_host(); // 耗时日志走 host::log，需要 mock
        // N5：宿主放大倍数 ×4 → ×2（过滤在客户端，放大越大宿主对每个命中文件
        // 二次加载越慢）；默认 maxResults=200 → limit=400
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        assert_eq!(bridge.limits.borrow().as_slice(), &[400], "limit = max_results * 2");
    }

    #[test]
    fn grep_flow_busy_and_cache() {
        let _mock = mock_host(); // 耗时日志走 host::log，需要 mock
        let bridge = FakeBridge::new(TextSearch {
            matches: vec![text_match("/project/a.rs", 0, "foo bar")],
            limit_hit: false,
        });
        let mut session = grep_session(&bridge);
        // 空查询：只发空 results
        let out = session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        assert_eq!(out.len(), 1);
        assert!(matches!(&out[0], Outbound::Results { items, more: false, .. } if items.is_empty()));
        // 非空查询：busy(true) → results → busy(false)，宿主恰一次
        let out = session.handle(Inbound::Query { q: "foo".into(), seq: 2 }, &bridge);
        assert_eq!(out.len(), 3, "busy(true), results, busy(false)，实际 {out:?}");
        assert_eq!(*bridge.search_calls.borrow(), 1);
        // 同 q 再查（缓存命中）：只有 results，不调宿主、无 busy
        let out = session.handle(Inbound::Query { q: "foo".into(), seq: 3 }, &bridge);
        assert_eq!(out.len(), 1);
        assert!(matches!(&out[0], Outbound::Results { .. }));
        assert_eq!(*bridge.search_calls.borrow(), 1, "缓存命中不调宿主");
        // items：id / hl / 行号
        let Some(Outbound::Results { items, .. }) = session.handle(Inbound::Query { q: "foo".into(), seq: 4 }, &bridge).pop() else {
            panic!("应有 results");
        };
        assert_eq!(items[0].id, "/project/a.rs:0");
        assert_eq!(items[0].hl, vec![(0, 3)]);
    }

    #[test]
    fn hidden_refilters_cache_without_host_call() {
        let _mock = mock_host(); // 耗时日志走 host::log，需要 mock
        let bridge = FakeBridge::new(TextSearch {
            matches: vec![text_match("/project/a.rs", 0, "foo"), text_match("/project/.env", 0, "foo")],
            limit_hit: false,
        });
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        assert_eq!(*bridge.search_calls.borrow(), 1);
        // 翻隐藏：重过滤缓存、不调宿主、按原 seq 重发
        let out = session.handle(Inbound::Hidden { on: true }, &bridge);
        assert_eq!(*bridge.search_calls.borrow(), 1, "hidden 不调宿主");
        assert!(out.iter().any(|m| matches!(m, Outbound::Hidden { on: true })));
        let Some(Outbound::Results { seq, items, .. }) = out.iter().rev().find(|m| matches!(m, Outbound::Results { .. })) else {
            panic!("hidden 后应重发 results，实际 {out:?}");
        };
        assert_eq!(*seq, 1, "按原 seq 重发");
        assert_eq!(items.len(), 2, "开隐藏后 .env 回来");
    }

    #[test]
    fn preview_reports_binary_and_hl() {
        let _mock = mock_host(); // 耗时日志走 host::log，需要 mock
        let search = TextSearch {
            matches: vec![text_match("/project/a.rs", 1, "中文foo")],
            limit_hit: false,
        };
        let bridge = FakeBridge::new(search)
            .with_file("/project/a.rs", "first\n中文foo中文\nlast")
            .with_file("/project/bin.rs", "a\0b");
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        // 预览：居中行 1，全文（小文件），hl 含 (1, 2, 3)
        let out = session.handle(Inbound::Cursor { id: "/project/a.rs:1".into() }, &bridge);
        let Some(Outbound::Preview { line, first, lines, hl, big, .. }) = out.first() else {
            panic!("应发 preview，实际 {out:?}");
        };
        assert_eq!((*line, *first, *big), (1, 0, false));
        assert_eq!(lines.as_slice(), &["first".to_string(), "中文foo中文".to_string(), "last".to_string()]);
        assert!(hl.contains(&PreviewHl { line: 1, col: 2, len: 3 }));
        // NUL → previewError("二进制文件")：先让结果表里有 bin.rs 的条目
        session.table.insert("/project/bin.rs:0".into(), ("/project/bin.rs".into(), 0, 1));
        let out = session.handle(Inbound::Cursor { id: "/project/bin.rs:0".into() }, &bridge);
        assert!(matches!(&out[0], Outbound::PreviewError { msg, .. } if msg.contains("二进制")));
    }

    #[test]
    fn open_maps_to_open_location_line() {
        let _mock = mock_host(); // 耗时日志走 host::log，需要 mock
        let search = TextSearch {
            matches: vec![text_match("/project/a.rs", 42, "foo")],
            limit_hit: false,
        };
        let bridge = FakeBridge::new(search).with_file("/project/a.rs", "x");
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        let out = session.handle(Inbound::Open { id: "/project/a.rs:42".into() }, &bridge);
        assert!(matches!(out.as_slice(), [Outbound::Opened]));
        // open_location 收到首个匹配列（此处 col=0）
        assert_eq!(
            bridge.open_calls.borrow().as_slice(),
            &[("/project/a.rs".to_string(), 42, 0)],
            "open_location(path, line, col)"
        );
        // 未知 id → error（open 是用户主动动作，与 cursor 的静默不同）
        let out = session.handle(Inbound::Open { id: "nope".into() }, &bridge);
        assert!(matches!(out.as_slice(), [Outbound::Error { .. }]));
    }

    #[test]
    fn grep_dedups_same_line_matches() {
        let _mock = mock_host(); // 耗时日志走 host::log，需要 mock
        // 宿主按 occurrence 返回：同一行两个匹配 → 一条结果、id 只到行、hl 覆盖两段
        let search = TextSearch {
            matches: vec![
                text_match_at("/project/a.rs", 3, 0, "foo and foo"),
                text_match_at("/project/a.rs", 3, 8, "foo and foo"),
            ],
            limit_hit: false,
        };
        let bridge = FakeBridge::new(search).with_file("/project/a.rs", "x");
        let mut session = grep_session(&bridge);
        let out = session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        let Some(Outbound::Results { items, .. }) =
            out.iter().find(|m| matches!(m, Outbound::Results { .. }))
        else {
            panic!("应有 results，实际 {out:?}");
        };
        assert_eq!(items.len(), 1, "同行两个 occurrence 去重为一条");
        assert_eq!(items[0].id, "/project/a.rs:3", "id 只到行");
        assert_eq!(items[0].hl, vec![(0, 3), (8, 11)], "hl 覆盖整行全部匹配");
        // open 定位到首个匹配列（col=0）
        let out = session.handle(Inbound::Open { id: "/project/a.rs:3".into() }, &bridge);
        assert!(matches!(out.as_slice(), [Outbound::Opened]));
        assert_eq!(bridge.open_calls.borrow().as_slice(), &[("/project/a.rs".to_string(), 3, 0)]);
    }

    #[test]
    fn cursor_unknown_id_is_silent() {
        // 迟到的旧 id 对用户不可操作：静默忽略，不发 Error（设计稿 §6）
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = grep_session(&bridge);
        let out = session.handle(Inbound::Cursor { id: "nope".into() }, &bridge);
        assert!(out.is_empty(), "未知 id 静默，实际 {out:?}");
    }

    #[test]
    fn grep_literal_fast_path_flags_and_hl() {
        let _mock = mock_host(); // 耗时日志走 host::log，需要 mock
        // 字面量快路径（设计稿 §5.1 第 3 步）：无元字符 → 宿主 TextQuery.regex=false、
        // pattern 原样；含元字符 → regex=true；两种情况 hl 都与本地匹配器一致
        //（on_search 回传的命中行文本含 a.b）
        let search = TextSearch {
            matches: vec![text_match("/project/a.rs", 0, "val a.b val")],
            limit_hit: false,
        };
        let bridge = FakeBridge::new(search);
        let mut session = grep_session(&bridge);
        // 字面量查询 "a"：宿主收到 regex=false、pattern 原样
        let out = session.handle(Inbound::Query { q: "a".into(), seq: 1 }, &bridge);
        assert_eq!(bridge.queries.borrow().last(), Some(&("a".to_string(), false)));
        let Some(Outbound::Results { items, .. }) =
            out.iter().find(|m| matches!(m, Outbound::Results { .. }))
        else {
            panic!("应有 results，实际 {out:?}");
        };
        assert_eq!(items[0].text.as_deref(), Some("val a.b val"), "过滤结果保留");
        assert_eq!(items[0].hl, vec![(1, 2), (4, 5), (9, 10)], "字面量 hl 与本地匹配一致");
        // 含元字符查询 "a.b"：宿主收到 regex=true、pattern 原样
        let out = session.handle(Inbound::Query { q: "a.b".into(), seq: 2 }, &bridge);
        assert_eq!(bridge.queries.borrow().last(), Some(&("a.b".to_string(), true)));
        let Some(Outbound::Results { items, .. }) =
            out.iter().find(|m| matches!(m, Outbound::Results { .. }))
        else {
            panic!("应有 results，实际 {out:?}");
        };
        assert_eq!(items[0].hl, vec![(4, 7)], "正则语义：a.b 命中原文 a.b");
    }

    #[test]
    fn host_error_classification() {
        // Cancelled：只收转圈（Busy{false}），无 Error
        let mut bridge = FakeBridge::new(TextSearch::default());
        bridge.search_err = Some(Error::Cancelled);
        let mut session = grep_session(&bridge);
        let out = session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        assert!(out.iter().any(|m| matches!(m, Outbound::Busy { on: false })), "收转圈");
        assert!(!out.iter().any(|m| matches!(m, Outbound::Error { .. })), "Cancelled 不报错");
        assert!(session.table.is_empty(), "错误路径清空结果表");
        // 清表后旧 id 的 cursor：无预览、无错误
        let out = session.handle(Inbound::Cursor { id: "/project/a.rs:0".into() }, &bridge);
        assert!(out.is_empty(), "清表后迟到 cursor 静默");

        // Denied：中文指引去授权页
        let mut bridge = FakeBridge::new(TextSearch::default());
        bridge.search_err = Some(Error::Denied("project.read".into()));
        let mut session = grep_session(&bridge);
        let out = session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        assert!(
            out.iter().any(|m| matches!(&m, Outbound::Error { msg } if msg.contains("授权"))),
            "Denied 应提示授权，实际 {out:?}"
        );
        assert!(session.table.is_empty());

        // 其他错误：搜索失败 + 原始原因 + 细化关键词提示（T8）
        let mut bridge = FakeBridge::new(TextSearch::default());
        bridge.search_err = Some(Error::Failed("boom".into()));
        let mut session = grep_session(&bridge);
        let out = session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        assert!(
            out.iter().any(|m| matches!(&m, Outbound::Error { msg }
                if msg.contains("搜索失败") && msg.contains("boom") && msg.contains("（请细化关键词）"))),
            "其他错误报搜索失败并提示细化关键词，实际 {out:?}"
        );
        assert!(session.table.is_empty());
    }

    #[test]
    fn files_mode_reports_find_error_on_switch() {
        // find_files 失败 + grep 入口：Tab 切到 files 时错误可见（不只 ready）
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = Session::new(
            Mode::Grep,
            default_settings(),
            "/project".into(),
            empty_index(),
            Some("文件列表获取失败：boom".into()),
            SessionExtra::default(),
        );
        let out = session.handle(Inbound::Mode { mode: Mode::Files }, &bridge);
        assert!(
            out.iter().any(|m| matches!(&m, Outbound::Error { msg } if msg.contains("文件列表获取失败"))),
            "切到 files 应报 find_error，实际 {out:?}"
        );
    }

    #[test]
    fn hidden_after_regex_error_only_echoes() {
        // 正则错误后按 <C-g>：无缓存可用 → 只回显开关状态，不重发 results
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = grep_session(&bridge);
        let out = session.handle(Inbound::Query { q: "(".into(), seq: 1 }, &bridge);
        assert!(matches!(&out[0], Outbound::Error { .. }), "正则错误先发 error");
        let out = session.handle(Inbound::Hidden { on: true }, &bridge);
        assert_eq!(out.len(), 1, "只回显 hidden，实际 {out:?}");
        assert!(matches!(&out[0], Outbound::Hidden { on: true }));
    }

    #[test]
    fn preview_read_error_reports_preview_error() {
        let _mock = mock_host(); // 耗时日志走 host::log，需要 mock
        // read_file 失败（非 NUL 的 Err，如 NotFound）→ PreviewError 可恢复
        let search = TextSearch {
            matches: vec![text_match("/project/gone.rs", 0, "foo")],
            limit_hit: false,
        };
        let bridge = FakeBridge::new(search); // 不预置文件 → read_file NotFound
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        let out = session.handle(Inbound::Cursor { id: "/project/gone.rs:0".into() }, &bridge);
        assert!(matches!(&out[0], Outbound::PreviewError { msg, .. } if msg.contains("读取失败")));
    }

    #[test]
    fn open_error_reports_chinese_message() {
        let _mock = mock_host(); // 耗时日志走 host::log，需要 mock
        // open_location 失败：发「打开失败」error，弹窗保留
        let search = TextSearch {
            matches: vec![text_match("/project/a.rs", 0, "foo")],
            limit_hit: false,
        };
        let mut bridge = FakeBridge::new(search).with_file("/project/a.rs", "x");
        bridge.open_err = Some(Error::Failed("disk full".into()));
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        let out = session.handle(Inbound::Open { id: "/project/a.rs:0".into() }, &bridge);
        assert!(
            matches!(&out[0], Outbound::Error { msg } if msg.contains("打开失败") && msg.contains("disk full")),
            "应报打开失败，实际 {out:?}"
        );
    }

    #[test]
    fn mode_switch_to_grep_calls_host_once_on_cache_miss() {
        let _mock = mock_host(); // 耗时日志走 host::log，需要 mock
        // files → grep：缓存未命中时宿主恰一次；此后 hidden / mode 往返不再调
        let bridge = FakeBridge::new(TextSearch {
            matches: vec![text_match("/project/a.rs", 0, "foo")],
            limit_hit: false,
        });
        let mut session = Session::new(
            Mode::Files,
            default_settings(),
            "/project".into(),
            FileIndex {
                allowlist: None,
                candidates: vec!["a.rs".into()],
                candidate_abs: vec!["/project/a.rs".into()],
                truncated: false,
            },
            None,
            SessionExtra::default(),
        );
        session.handle(Inbound::Query { q: "a".into(), seq: 1 }, &bridge);
        assert_eq!(*bridge.search_calls.borrow(), 0, "files 模式不调宿主");
        session.handle(Inbound::Mode { mode: Mode::Grep }, &bridge);
        assert_eq!(*bridge.search_calls.borrow(), 1, "缓存未命中恰调一次宿主");
        session.handle(Inbound::Hidden { on: true }, &bridge);
        session.handle(Inbound::Mode { mode: Mode::Files }, &bridge);
        session.handle(Inbound::Mode { mode: Mode::Grep }, &bridge);
        assert_eq!(*bridge.search_calls.borrow(), 1, "有缓存后不再调宿主");
    }

    #[test]
    fn build_file_index_truncates_at_limit() {
        // F9：条数达到 FIND_LIMIT → 宿主已截断：allowlist=None、truncated=true、候选保留
        let exclude = globset::GlobSet::empty();
        let files: Vec<String> = (0..FIND_LIMIT).map(|i| format!("/project/f{i}.rs")).collect();
        let idx = build_file_index(&files, "/project", &exclude, FIND_LIMIT);
        assert_eq!(idx.allowlist, None, "达到上限视为宿主已截断");
        assert!(idx.truncated);
        assert!(!idx.candidates.is_empty(), "候选保留");
        // 少一条：完整
        let files: Vec<String> = (0..FIND_LIMIT - 1).map(|i| format!("/project/f{i}.rs")).collect();
        let idx = build_file_index(&files, "/project", &exclude, FIND_LIMIT);
        assert!(idx.allowlist.is_some());
        assert!(!idx.truncated);
    }

    #[test]
    fn build_file_index_keeps_out_of_root_as_absolute() {
        // F15：不在根下的路径退回绝对路径作候选键，不丢弃；候选按字母序
        let exclude = globset::GlobSet::empty();
        let files = vec!["/project/b.rs".to_string(), "/other/a.rs".to_string()];
        let idx = build_file_index(&files, "/project", &exclude, FIND_LIMIT);
        assert_eq!(idx.candidates, vec!["/other/a.rs", "b.rs"], "根外路径原样保留");
    }

    #[test]
    fn build_file_index_applies_exclude() {
        // filesExclude 在建索引时一次性滤掉（两种模式都不再出现）
        let exclude = globset::GlobSetBuilder::new()
            .add(globset::Glob::new("dist/**").unwrap())
            .build()
            .unwrap();
        let files = vec!["/project/src/a.rs".to_string(), "/project/dist/x.js".to_string()];
        let idx = build_file_index(&files, "/project", &exclude, FIND_LIMIT);
        assert_eq!(idx.candidates, vec!["src/a.rs"], "排除命中的候选不进索引");
        // allowlist 不过滤（白名单语义：宿主搜到但在排除表 → grep 结果由 dotfile/
        // exclude 过滤管，白名单只管 find_files 视野）
        assert!(idx.allowlist.as_ref().is_some_and(|a| a.len() == 2));
    }

    // ---- 四个新模式的骨架行为（占位 compute + 路由） ----

    use openidea_plugin::{Document, Position, Range};

    /// 建一个指定模式的最小会话（SessionExtra 全缺省）。
    fn extra_session(mode: Mode) -> Session {
        Session::new(mode, default_settings(), "/project".into(), empty_index(), None, SessionExtra::default())
    }

    /// 断言 initial_messages 的出站形态序列（Init / Results / Error 的顺序）。
    fn init_shapes(session: &mut Session, bridge: &FakeBridge) -> Vec<&'static str> {
        session
            .initial_messages(bridge)
            .iter()
            .map(|m| match m {
                Outbound::Init { .. } => "init",
                Outbound::Results { .. } => "results",
                Outbound::Error { .. } => "error",
                other => panic!("意外出站 {other:?}"),
            })
            .collect()
    }

    #[test]
    fn init_buffers_and_diagnostics_carry_first_results() {
        // Buffers / Diagnostics：随 init 带首批占位 Results（空列表）
        let bridge = FakeBridge::new(TextSearch::default());
        for mode in [Mode::Buffers, Mode::Diagnostics] {
            let mut session = extra_session(mode);
            assert_eq!(init_shapes(&mut session, &bridge), vec!["init", "results"], "mode={mode:?}");
            let out = session.initial_messages(&bridge);
            let Some(Outbound::Results { seq, items, more, note, .. }) = out.last() else {
                panic!("应有 results，实际 {out:?}");
            };
            assert_eq!(*seq, 0);
            assert!(items.is_empty(), "占位回空 results");
            assert!(!more);
            assert_eq!(note.as_deref(), None);
            assert!(session.table.is_empty(), "占位清空结果表");
        }
    }

    #[test]
    fn init_lines_and_symbols_have_no_results() {
        // Lines / Symbols：init 只有 init，不带首批 results
        let bridge = FakeBridge::new(TextSearch::default());
        for mode in [Mode::Lines, Mode::Symbols] {
            let mut session = extra_session(mode);
            assert_eq!(init_shapes(&mut session, &bridge), vec!["init"], "mode={mode:?}");
        }
    }

    #[test]
    fn init_error_follows_init_immediately() {
        // init_error 有值时 init 后紧跟一条 Error
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = Session::new(
            Mode::Lines,
            default_settings(),
            "/project".into(),
            empty_index(),
            None,
            SessionExtra { init_error: Some("编辑器读取失败：boom".into()), ..SessionExtra::default() },
        );
        assert_eq!(init_shapes(&mut session, &bridge), vec!["init", "error"]);
        let out = session.initial_messages(&bridge);
        assert!(
            matches!(&out[1], Outbound::Error { msg } if msg.contains("编辑器读取失败")),
            "init 后紧跟 error，实际 {out:?}"
        );
    }

    #[test]
    fn init_carries_prefill_whole_word_and_history() {
        // Init 填 q = prefill、whole_word、history；resume / active 骨架期固定 false / None
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = Session::new(
            Mode::Grep,
            default_settings(),
            "/project".into(),
            empty_index(),
            None,
            SessionExtra {
                whole_word: true,
                prefill: Some("caret_word".into()),
                history: vec!["old".into()],
                ..SessionExtra::default()
            },
        );
        let out = session.initial_messages(&bridge);
        let Some(Outbound::Init { q, whole_word, history, resume, active, .. }) = out.first() else {
            panic!("应有 init，实际 {out:?}");
        };
        assert_eq!(q.as_deref(), Some("caret_word"));
        assert!(*whole_word);
        assert_eq!(history.as_slice(), &["old".to_string()]);
        assert!(!resume);
        assert_eq!(*active, None);
    }

    #[test]
    fn new_modes_route_mode_and_hidden_to_empty() {
        // 四个新模式下发 Mode / Hidden：出站为空（新模式是独立入口，Tab 不可达——
        // 修正 2：仅 grep ↔ files 互切才重算，新模式收到切换不改模式不出站）
        let bridge = FakeBridge::new(TextSearch::default());
        for mode in [Mode::Buffers, Mode::Lines, Mode::Diagnostics, Mode::Symbols, Mode::DocSymbols] {
            let mut session = extra_session(mode);
            let other = if mode == Mode::Buffers { Mode::Lines } else { Mode::Buffers };
            let out = session.handle(Inbound::Mode { mode: other }, &bridge);
            assert!(out.is_empty(), "mode={mode:?} 切模式不出站，实际 {out:?}");
            let out = session.handle(Inbound::Hidden { on: true }, &bridge);
            assert!(out.is_empty(), "mode={mode:?} hidden 不出站，实际 {out:?}");
            // 切到 grep 同样被拒绝：模式不变、出站为空
            let out = session.handle(Inbound::Mode { mode: Mode::Grep }, &bridge);
            assert!(out.is_empty(), "mode={mode:?} 切 grep 不出站，实际 {out:?}");
            assert_eq!(session.mode, mode, "新模式收到切换不改模式");
        }
    }

    #[test]
    fn new_modes_answer_query_with_empty_results() {
        // Buffers / Diagnostics 的 query：候选为空时回空 results（Lines 无快照
        // 报 error、Symbols 未注入报 error，见各自专门用例）
        let bridge = FakeBridge::new(TextSearch::default());
        for mode in [Mode::Buffers, Mode::Diagnostics] {
            let mut session = extra_session(mode);
            let out = session.handle(Inbound::Query { q: "foo".into(), seq: 7 }, &bridge);
            let Some(Outbound::Results { seq, mode: rmode, items, more, note }) = out.first() else {
                panic!("mode={mode:?} 应回 results，实际 {out:?}");
            };
            assert_eq!((*seq, *rmode, items.len(), *more, note.as_deref()), (7, mode, 0, false, None));
            assert!(session.table.is_empty());
            // last_results 同步记录（resume 用）
            assert_eq!(session.last_results, Some((Vec::new(), false, None)));
        }
    }

    #[test]
    fn fake_bridge_records_open_editor_and_injections() {
        // FakeBridge 新可注入字段：open_editor 记录 (path, selection 是否 Some)、
        // symbols / documents 可注入、未注入返回 NotFound("mock")
        let bridge = FakeBridge::new(TextSearch::default());
        assert!(bridge.open_editor("/p/a.rs", Some(caret_at(1, 2))).is_ok());
        assert!(bridge.open_editor("/p/b.rs", None).is_ok());
        assert_eq!(
            bridge.open_editor_calls.borrow().as_slice(),
            &[("/p/a.rs".to_string(), true), ("/p/b.rs".to_string(), false)],
            "记录 path 与 selection 是否为 Some"
        );
        assert_eq!(bridge.symbols("q", 10), Err(Error::NotFound("mock".into())), "未注入 → NotFound(mock)");
        assert_eq!(bridge.document("/p/a.rs"), Err(Error::NotFound("mock".into())));
        let bridge = FakeBridge::new(TextSearch::default())
            .with_symbols(vec![openidea_plugin::SymbolInfo {
                name: "main".into(),
                kind: "function".into(),
                container: None,
                location: openidea_plugin::Location {
                    path: "/p/a.rs".into(),
                    range: caret_at(3, 0),
                },
            }])
            .with_document("/p/a.rs", Document { version: 3, text: "fn main() {}".into() });
        let syms = bridge.symbols("ma", 10).unwrap();
        assert_eq!(syms.len(), 1);
        assert_eq!(syms[0].name, "main");
        assert_eq!(bridge.document("/p/a.rs").unwrap(), Document { version: 3, text: "fn main() {}".into() });
    }

    /// 单点 caret（start == end）。
    fn caret_at(line: u32, character: u32) -> Range {
        Range::new(Position::new(line, character), Position::new(line, character))
    }

    // ---- Task 2：四个新模式真实逻辑 / whole_word / 实时预览 / 历史 / resume ----

    use crate::proto::Tone;
    use openidea_plugin::{OpenEditor, Severity};

    /// 一条 OpenEditor（buffers 候选；language 不参与逻辑，固定空串）。
    fn open_editor(path: &str, dirty: bool, active: bool) -> OpenEditor {
        OpenEditor { path: path.into(), language: String::new(), dirty, active }
    }

    /// 一条扁平诊断（end_line 不参与逻辑，取起行）。
    fn flat(path: &str, line: u32, col: u32, severity: Severity, msg: &str) -> crate::problems::FlatProblem {
        crate::problems::FlatProblem {
            path: path.into(),
            line,
            col,
            end_line: line,
            severity,
            message: msg.into(),
            source: "test".into(),
        }
    }

    /// 一条 SymbolInfo（container 不参与 hl 逻辑，固定 None）。
    fn symbol(name: &str, kind: &str, path: &str, line: u32, col: u32) -> openidea_plugin::SymbolInfo {
        openidea_plugin::SymbolInfo {
            name: name.into(),
            kind: kind.into(),
            container: None,
            location: openidea_plugin::Location { path: path.into(), range: caret_at(line, col) },
        }
    }

    /// 带打开编辑器列表的 buffers 会话。
    fn buffers_session(editors: Vec<OpenEditor>) -> Session {
        Session::new(
            Mode::Buffers,
            default_settings(),
            "/project".into(),
            empty_index(),
            None,
            SessionExtra { open_editors: editors, ..SessionExtra::default() },
        )
    }

    /// 带扁平诊断的 diagnostics 会话。
    fn diag_session(problems: Vec<crate::problems::FlatProblem>) -> Session {
        Session::new(
            Mode::Diagnostics,
            default_settings(),
            "/project".into(),
            empty_index(),
            None,
            SessionExtra { problems, ..SessionExtra::default() },
        )
    }

    /// 带编辑器快照的 lines 会话（快照固定 /project/a.rs，rel a.rs）。
    fn lines_session(text: &str) -> Session {
        Session::new(
            Mode::Lines,
            default_settings(),
            "/project".into(),
            empty_index(),
            None,
            SessionExtra {
                editor: Some(crate::editor::EditorSnapshot {
                    path: "/project/a.rs".into(),
                    rel: "a.rs".into(),
                    text: text.into(),
                    caret: None,
                    selection: None,
                }),
                ..SessionExtra::default()
            },
        )
    }

    // ---- buffers ----

    #[test]
    fn buffers_empty_query_keeps_tab_order_and_flags() {
        // 空查询：按标签页顺序取候选；flag 四种组合；table (abs, 0, 0)
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = buffers_session(vec![
            open_editor("/project/clean.rs", false, false),
            open_editor("/project/dirty.rs", true, false),
            open_editor("/project/active.rs", false, true),
            open_editor("/project/both.rs", true, true),
        ]);
        let out = session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        let Some(Outbound::Results { items, more, .. }) = out.first() else {
            panic!("应有 results，实际 {out:?}");
        };
        let paths: Vec<&str> = items.iter().map(|i| i.path.as_str()).collect();
        assert_eq!(paths, vec!["clean.rs", "dirty.rs", "active.rs", "both.rs"], "空查询保持标签页顺序");
        let flags: Vec<Option<&str>> = items.iter().map(|i| i.flag.as_deref()).collect();
        assert_eq!(flags, vec![None, Some("●"), Some("当前"), Some("● 当前")], "flag 四种组合");
        assert!(items.iter().all(|i| i.hl.is_empty()), "空查询无高亮");
        assert!(!more);
        assert_eq!(items[0].id, "/project/clean.rs", "id = 绝对路径");
        assert_eq!(items[0].line, None);
        assert_eq!(items[0].text, None);
        assert_eq!(session.table.get("/project/both.rs"), Some(&("/project/both.rs".to_string(), 0, 0)));
        assert_eq!(session.last_results.as_ref().map(|(i, m, _)| (i.len(), *m)), Some((4, false)));
        // 超过 max_results：截断并置 more
        let mut session = buffers_session(vec![
            open_editor("/project/1.rs", false, false),
            open_editor("/project/2.rs", false, false),
            open_editor("/project/3.rs", false, false),
        ]);
        session.settings.max_results = 2;
        let out = session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        let Some(Outbound::Results { items, more, .. }) = out.first() else {
            panic!("应有 results，实际 {out:?}");
        };
        assert_eq!(items.len(), 2, "截到 max_results");
        assert_eq!(items.iter().map(|i| i.path.as_str()).collect::<Vec<_>>(), vec!["1.rs", "2.rs"], "截断保持标签页序");
        assert!(more);
    }

    #[test]
    fn buffers_fuzzy_query_hl_on_path() {
        // 有查询：rank_strings 打分，hl 作用于路径；截断置 more
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = buffers_session(vec![
            open_editor("/project/src/lib.rs", false, false),
            open_editor("/project/srcx/lib.rs", false, false),
        ]);
        session.settings.max_results = 1;
        let out = session.handle(Inbound::Query { q: "srclib".into(), seq: 1 }, &bridge);
        let Some(Outbound::Results { items, more, .. }) = out.first() else {
            panic!("应有 results，实际 {out:?}");
        };
        assert_eq!(items.len(), 1, "截到 max_results");
        assert!(more, "命中 2 > limit 1");
        assert_eq!(items[0].path, "src/lib.rs");
        assert_eq!(items[0].id, "/project/src/lib.rs");
        assert_eq!(
            items[0].hl,
            vec![(0, 1), (1, 2), (2, 3), (4, 5), (5, 6), (6, 7)],
            "hl 落在路径上（s r c 跳过 / 命中 l i b）"
        );
    }

    #[test]
    fn buffers_open_uses_open_editor_and_records_history() {
        // Buffers 的 open：open_editor(abs, None)（不走 open_location）；成功后记 history.buffers
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = buffers_session(vec![open_editor("/project/a.rs", true, true)]);
        session.handle(Inbound::Query { q: "a".into(), seq: 1 }, &bridge);
        let out = session.handle(Inbound::Open { id: "/project/a.rs".into() }, &bridge);
        assert!(matches!(out.as_slice(), [Outbound::Opened]));
        assert_eq!(
            bridge.open_editor_calls.borrow().as_slice(),
            &[("/project/a.rs".to_string(), false)],
            "open_editor(abs, selection=None)"
        );
        assert!(bridge.open_calls.borrow().is_empty(), "buffers 不走 open_location");
        let raw = bridge.get_storage("history.buffers").expect("Enter 成功后应写 history.buffers");
        assert_eq!(crate::history::parse(Some(raw)), vec!["a".to_string()]);
    }

    // ---- lines ----

    #[test]
    fn lines_query_hl_col_order_and_table() {
        // 命中行的 hl / col（首个命中起点）、同分行号升序、table 三元组
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = lines_session("fn main() {}\nlet foo = 1;\nfoo bar\nzzz\nfoo");
        let out = session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        let Some(Outbound::Results { items, more, note, .. }) = out.first() else {
            panic!("应有 results，实际 {out:?}");
        };
        assert!(!more);
        assert_eq!(note.as_deref(), None, "未截断无 note");
        let it = items.iter().find(|i| i.line == Some(1)).expect("行 1 应命中");
        assert_eq!(it.text.as_deref(), Some("let foo = 1;"));
        assert_eq!(it.hl, vec![(4, 5), (5, 6), (6, 7)], "nucleo hl 为逐字符单字符区间");
        assert_eq!(it.col, Some(4), "col = 首个命中区间起点");
        assert_eq!(it.id, "/project/a.rs:1");
        assert_eq!(it.path, "a.rs");
        assert_eq!(it.flag, None);
        assert_eq!(it.kind, None);
        assert_eq!(it.tone, None);
        assert_eq!(session.table.get("/project/a.rs:1"), Some(&("/project/a.rs".to_string(), 1, 4)));
        // 行 2 与行 4 同文本同分：行 2 在前（同分行号升序）
        let pos2 = items.iter().position(|i| i.line == Some(2)).expect("行 2 应命中");
        let pos4 = items.iter().position(|i| i.line == Some(4)).expect("行 4 应命中");
        assert!(pos2 < pos4, "同分按行号升序，实际顺序 {items:?}");
    }

    #[test]
    fn lines_empty_query_returns_empty_results() {
        // 空查询：清 table 回空 Results（页面显示引导语）
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = lines_session("foo\nfoo");
        let out = session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        let Some(Outbound::Results { items, more, note, .. }) = out.first() else {
            panic!("应有 results，实际 {out:?}");
        };
        assert!(items.is_empty());
        assert!(!more);
        assert_eq!(note.as_deref(), None);
        assert!(session.table.is_empty(), "空查询清表");
        assert_eq!(session.last_results, Some((Vec::new(), false, None)));
    }

    #[test]
    fn lines_truncated_note_beyond_50k() {
        // 超过 50000 行：note 文案；恰好 50000 行：无 note
        let bridge = FakeBridge::new(TextSearch::default());
        // "foo" + 50001 个 \n → split 后 50001 行（结尾换行不产生空行）
        let text = format!("foo{}", "\n".repeat(50_001));
        let mut session = lines_session(&text);
        let out = session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        let Some(Outbound::Results { items, note, .. }) = out.first() else {
            panic!("应有 results，实际 {out:?}");
        };
        assert_eq!(note.as_deref(), Some("文件过大，仅搜索前 50000 行"));
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].line, Some(0));
        // 恰好 50000 行：不截断
        let text = format!("foo{}", "\n".repeat(50_000));
        let mut session = lines_session(&text);
        let out = session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        let Some(Outbound::Results { note, .. }) = out.first() else {
            panic!("应有 results，实际 {out:?}");
        };
        assert_eq!(note.as_deref(), None);
    }

    #[test]
    fn lines_no_snapshot_errors_and_clears_table() {
        // 无快照：报「需要先聚焦一个编辑器」并清表（迟到 cursor 不得用旧表）
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = extra_session(Mode::Lines);
        session.table.insert("x".into(), ("/p/x".into(), 0, 0));
        let out = session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        assert_eq!(out.len(), 1);
        assert!(
            matches!(&out[0], Outbound::Error { msg } if msg.contains("需要先聚焦一个编辑器")),
            "实际 {out:?}"
        );
        assert!(session.table.is_empty(), "错误路径清空结果表");
    }

    #[test]
    fn lines_enter_opens_location() {
        // Enter：open_location(path, line, col)（col = 首个命中起点）
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = lines_session("foo bar\nbaz");
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        let out = session.handle(Inbound::Open { id: "/project/a.rs:0".into() }, &bridge);
        assert!(matches!(out.as_slice(), [Outbound::Opened]));
        assert_eq!(bridge.open_calls.borrow().as_slice(), &[("/project/a.rs".to_string(), 0, 0)]);
    }

    // ---- diagnostics ----

    #[test]
    fn diagnostics_empty_query_lists_flattened_order() {
        // 空查询：全部按 problems 顺序（flatten 已排序）；tone 与前缀四种；table 三元组
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = diag_session(vec![
            flat("/project/b.rs", 5, 0, Severity::Error, "err"),
            flat("/project/a.rs", 9, 2, Severity::Warning, "warn"),
            flat("/project/a.rs", 3, 1, Severity::Info, "info"),
            flat("/project/z.rs", 1, 0, Severity::Hint, "hint"),
        ]);
        let out = session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        let Some(Outbound::Results { items, more, .. }) = out.first() else {
            panic!("应有 results，实际 {out:?}");
        };
        assert_eq!(
            items.iter().map(|i| i.text.as_deref()).collect::<Vec<_>>(),
            vec![Some("err"), Some("warn"), Some("info"), Some("hint")],
            "顺序来自 problems"
        );
        let tones: Vec<Option<Tone>> = items.iter().map(|i| i.tone).collect();
        assert_eq!(tones, vec![Some(Tone::Error), Some(Tone::Warning), Some(Tone::Info), Some(Tone::Hint)]);
        let flags: Vec<Option<&str>> = items.iter().map(|i| i.flag.as_deref()).collect();
        assert_eq!(flags, vec![Some("✖"), Some("⚠"), Some("ℹ"), Some("⚑")]);
        assert!(items.iter().all(|i| i.hl.is_empty()), "空查询无高亮");
        assert!(!more);
        assert_eq!(items[0].id, "/project/b.rs:5:0");
        assert_eq!(items[0].col, Some(0));
        assert_eq!(items[0].path, "b.rs");
        assert_eq!(session.table.get("/project/b.rs:5:0"), Some(&("/project/b.rs".to_string(), 5, 0)));
    }

    #[test]
    fn diagnostics_query_hl_scope_tone_and_open() {
        // 有查询：haystack = message + " " + rel；hl 只保留消息范围内；Enter 定位 (line, col)
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = diag_session(vec![
            // "中文错误" UTF-16 长 4；"错" 命中消息（区间 (2,3)），"r" 命中路径（区间越界被滤）
            flat("/project/e.rs", 2, 0, Severity::Error, "中文错误"),
            // "unused var w.rs" 含子序列 rs（var 的 r + 路径的 s）：hl 全落在消息外被滤
            flat("/project/w.rs", 7, 3, Severity::Warning, "unused var"),
        ]);
        let out = session.handle(Inbound::Query { q: "错r".into(), seq: 1 }, &bridge);
        let Some(Outbound::Results { items, .. }) = out.first() else {
            panic!("应有 results，实际 {out:?}");
        };
        let it = items.iter().find(|i| i.id == "/project/e.rs:2:0").expect("中文错误 应命中");
        assert!(
            it.hl.iter().all(|&(_, e)| e <= 4),
            "hl 只保留 end <= 消息 UTF-16 长度的区间，实际 {:?}",
            it.hl
        );
        assert_eq!(it.hl, vec![(2, 3)], "消息内的「错」保留，路径内的 r 被滤");
        assert_eq!(it.tone, Some(Tone::Error));
        assert_eq!(it.flag.as_deref(), Some("✖"));
        assert_eq!(it.col, Some(0));
        let out = session.handle(Inbound::Open { id: "/project/e.rs:2:0".into() }, &bridge);
        assert!(matches!(out.as_slice(), [Outbound::Opened]));
        assert_eq!(bridge.open_calls.borrow().as_slice(), &[("/project/e.rs".to_string(), 2, 0)]);
        // 纯路径命中：hl 全部落在消息范围外 → 过滤为空
        let out = session.handle(Inbound::Query { q: "rs".into(), seq: 2 }, &bridge);
        let Some(Outbound::Results { items, .. }) = out.first() else {
            panic!("应有 results，实际 {out:?}");
        };
        let it = items.iter().find(|i| i.id == "/project/w.rs:7:3").expect("unused var 应命中");
        assert_eq!(it.hl, Vec::new(), "路径区间的 hl 被过滤");
        assert_eq!(it.tone, Some(Tone::Warning));
        assert_eq!(it.flag.as_deref(), Some("⚠"));
    }

    // ---- symbols ----

    #[test]
    fn symbols_empty_query_skips_host() {
        // 空查询：不调宿主，回空 results
        let bridge =
            FakeBridge::new(TextSearch::default()).with_symbols(vec![symbol("main", "function", "/project/a.rs", 0, 0)]);
        let mut session = extra_session(Mode::Symbols);
        let out = session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        let Some(Outbound::Results { items, more, note, .. }) = out.first() else {
            panic!("应有 results，实际 {out:?}");
        };
        assert!(items.is_empty());
        assert!(!more);
        assert_eq!(note.as_deref(), None);
        assert!(bridge.symbol_calls.borrow().is_empty(), "空查询不调宿主");
        assert!(session.table.is_empty());
        assert_eq!(session.last_results, Some((Vec::new(), false, None)));
    }

    #[test]
    fn symbols_query_hits_host_once_with_limit_500() {
        // 有查询：恰调一次且 limit == 500；出站顺序 Busy(true) → Results → Busy(false)；
        // kind 透传、hl 来自 name 匹配、Enter 定位
        let bridge = FakeBridge::new(TextSearch::default()).with_symbols(vec![
            symbol("main", "function", "/project/a.rs", 3, 0),
            symbol("App", "class", "/project/b.rs", 7, 4),
        ]);
        let mut session = extra_session(Mode::Symbols);
        let out = session.handle(Inbound::Query { q: "main".into(), seq: 1 }, &bridge);
        assert_eq!(
            bridge.symbol_calls.borrow().as_slice(),
            &[("main".to_string(), 500)],
            "调一次且 limit == 500"
        );
        assert_eq!(out.len(), 3, "Busy(true) → Results → Busy(false)，实际 {out:?}");
        assert!(matches!(&out[0], Outbound::Busy { on: true }));
        let Some(Outbound::Results { items, more, .. }) = out.iter().find(|m| matches!(m, Outbound::Results { .. }))
        else {
            panic!("应有 results，实际 {out:?}");
        };
        assert!(matches!(out.last(), Some(Outbound::Busy { on: false })));
        // 宿主负责过滤：注入的两条都回（FakeBridge 不过滤），客户端只加 hl；
        // main 命中 hl 正常，App 对 "main" 无 nucleo 命中 → hl 为空（宿主模糊
        // 规则与 nucleo 不同时的降级分支）
        assert_eq!(items.len(), 2);
        assert!(!more);
        let main = items.iter().find(|i| i.text.as_deref() == Some("main")).unwrap();
        let app = items.iter().find(|i| i.text.as_deref() == Some("App")).unwrap();
        assert_eq!(main.id, "/project/a.rs:3:0");
        assert_eq!(main.kind.as_deref(), Some("function"), "kind 透传");
        assert_eq!(main.hl, vec![(0, 1), (1, 2), (2, 3), (3, 4)]);
        assert_eq!(main.col, Some(0));
        assert_eq!(main.path, "a.rs");
        assert_eq!(app.hl, Vec::new(), "nucleo 对 name 无命中时 hl 置空");
        assert_eq!(session.table.get("/project/a.rs:3:0"), Some(&("/project/a.rs".to_string(), 3, 0)));
        // Enter 定位到 (line, col)
        let out = session.handle(Inbound::Open { id: "/project/a.rs:3:0".into() }, &bridge);
        assert!(matches!(out.as_slice(), [Outbound::Opened]));
        assert_eq!(bridge.open_calls.borrow().as_slice(), &[("/project/a.rs".to_string(), 3, 0)]);
        // last_results 记录了本次 results
        assert_eq!(session.last_results.as_ref().map(|(i, _, _)| i.len()), Some(2));
        // 条数超限：截到 max_results 并置 more
        let bridge = FakeBridge::new(TextSearch::default()).with_symbols(vec![
            symbol("main", "function", "/project/a.rs", 0, 0),
            symbol("App", "class", "/project/b.rs", 1, 0),
        ]);
        let mut session = extra_session(Mode::Symbols);
        session.settings.max_results = 1;
        let out = session.handle(Inbound::Query { q: "a".into(), seq: 1 }, &bridge);
        let Some(Outbound::Results { items, more, .. }) = out.iter().find(|m| matches!(m, Outbound::Results { .. }))
        else {
            panic!("应有 results，实际 {out:?}");
        };
        assert_eq!(items.len(), 1, "截到 max_results");
        assert!(more, "命中 2 > limit 1");
    }

    #[test]
    fn symbols_error_classification_matches_grep() {
        // 三类错误映射与 compute_grep 完全一致；出站先收转圈再发 error
        // Cancelled：只收转圈，无 Error
        let mut bridge = FakeBridge::new(TextSearch::default());
        bridge.symbols_err = Some(Error::Cancelled);
        let mut session = extra_session(Mode::Symbols);
        let out = session.handle(Inbound::Query { q: "m".into(), seq: 1 }, &bridge);
        assert_eq!(out.len(), 2, "Busy(true) Busy(false)，实际 {out:?}");
        assert!(matches!(&out[0], Outbound::Busy { on: true }));
        assert!(matches!(&out[1], Outbound::Busy { on: false }));
        assert!(!out.iter().any(|m| matches!(m, Outbound::Error { .. })), "Cancelled 不报错");
        assert!(session.table.is_empty(), "错误路径清空结果表");
        // Denied：授权指引
        let mut bridge = FakeBridge::new(TextSearch::default());
        bridge.symbols_err = Some(Error::Denied("project.read".into()));
        let mut session = extra_session(Mode::Symbols);
        let out = session.handle(Inbound::Query { q: "m".into(), seq: 1 }, &bridge);
        assert!(
            out.iter().any(|m| matches!(&m, Outbound::Error { msg } if msg.contains("授权 project.read"))),
            "Denied 应提示授权，实际 {out:?}"
        );
        assert!(session.table.is_empty());
        // 其他：搜索失败 + 原始原因 + 细化关键词
        let mut bridge = FakeBridge::new(TextSearch::default());
        bridge.symbols_err = Some(Error::Failed("boom".into()));
        let mut session = extra_session(Mode::Symbols);
        let out = session.handle(Inbound::Query { q: "m".into(), seq: 1 }, &bridge);
        assert!(
            out.iter().any(|m| matches!(&m, Outbound::Error { msg }
                if msg.contains("搜索失败") && msg.contains("boom") && msg.contains("（请细化关键词）"))),
            "实际 {out:?}"
        );
        assert!(session.table.is_empty());
    }

    // ---- doc_symbols（第二档：文档符号） ----

    /// 带文档符号列表的 docsymbols 会话（符号视为当前文件 /project/a.rs 的）。
    fn doc_session(symbols: Vec<openidea_plugin::SymbolInfo>) -> Session {
        Session::new(
            Mode::DocSymbols,
            default_settings(),
            "/project".into(),
            empty_index(),
            None,
            SessionExtra { doc_symbols: symbols, ..SessionExtra::default() },
        )
    }

    #[test]
    fn doc_symbols_empty_query_lists_all_in_outline_order() {
        // 空查询：全部按行号升序（大纲顺序，建会话时已排好）取前 max_results，
        // hl 空、kind 透传；table 三元组 (abs, line, col)
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = doc_session(vec![
            symbol("App", "class", "/project/a.rs", 0, 0),
            symbol("new", "method", "/project/a.rs", 4, 4),
            symbol("MAX", "constant", "/project/a.rs", 9, 0),
        ]);
        let out = session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        let Some(Outbound::Results { mode, items, more, note, .. }) = out.first() else {
            panic!("应有 results，实际 {out:?}");
        };
        assert_eq!(*mode, Mode::DocSymbols);
        assert!(!more);
        assert_eq!(note.as_deref(), None);
        let names: Vec<&str> = items.iter().map(|i| i.text.as_deref().unwrap()).collect();
        assert_eq!(names, vec!["App", "new", "MAX"], "空查询保持大纲顺序");
        assert!(items.iter().all(|i| i.hl.is_empty()), "空查询无高亮");
        assert_eq!(items[1].id, "/project/a.rs:4:4");
        assert_eq!(items[1].path, "a.rs");
        assert_eq!(items[1].line, Some(4));
        assert_eq!(items[1].col, Some(4));
        assert_eq!(items[1].kind.as_deref(), Some("method"));
        assert_eq!(items[1].tone, None);
        assert_eq!(items[1].flag, None);
        assert_eq!(session.table.get("/project/a.rs:4:4"), Some(&("/project/a.rs".to_string(), 4, 4)));
        assert_eq!(session.last_results.as_ref().map(|(i, m, _)| (i.len(), *m)), Some((3, false)));
        // 超过 max_results：截断并置 more
        let mut session = doc_session(vec![
            symbol("a", "function", "/project/a.rs", 0, 0),
            symbol("b", "function", "/project/a.rs", 1, 0),
            symbol("c", "function", "/project/a.rs", 2, 0),
        ]);
        session.settings.max_results = 2;
        let out = session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        let Some(Outbound::Results { items, more, .. }) = out.first() else {
            panic!("应有 results，实际 {out:?}");
        };
        assert_eq!(items.len(), 2, "截到 max_results");
        assert!(more);
    }

    #[test]
    fn doc_symbols_query_filters_by_name_with_hl() {
        // 有查询：对 name 列表 rank_strings；hl 落在 text（name）上；kind 透传
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = doc_session(vec![
            symbol("format_value", "function", "/project/a.rs", 2, 0),
            symbol("parse_value", "function", "/project/a.rs", 6, 0),
            symbol("App", "class", "/project/a.rs", 0, 0),
        ]);
        let out = session.handle(Inbound::Query { q: "format".into(), seq: 1 }, &bridge);
        let Some(Outbound::Results { items, more, .. }) = out.first() else {
            panic!("应有 results，实际 {out:?}");
        };
        assert!(!more, "只有 format_value 命中");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].text.as_deref(), Some("format_value"));
        assert_eq!(items[0].id, "/project/a.rs:2:0");
        assert_eq!(items[0].kind.as_deref(), Some("function"));
        assert_eq!(
            items[0].hl,
            vec![(0, 1), (1, 2), (2, 3), (3, 4), (4, 5), (5, 6)],
            "hl 落在 name 上（format 前缀逐字符命中）"
        );
        assert_eq!(session.table.get("/project/a.rs:2:0"), Some(&("/project/a.rs".to_string(), 2, 0)));
        // 超过 max_results：截断并置 more
        session.settings.max_results = 1;
        let out = session.handle(Inbound::Query { q: "value".into(), seq: 2 }, &bridge);
        let Some(Outbound::Results { items, more, .. }) = out.first() else {
            panic!("应有 results，实际 {out:?}");
        };
        assert_eq!(items.len(), 1, "截到 max_results");
        assert!(more, "命中 2 > limit 1");
    }

    #[test]
    fn doc_symbols_enter_opens_location_and_records_history() {
        // Enter：open_location(path, line, col)；成功后把查询记入 history.docsymbols
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = doc_session(vec![symbol("main", "function", "/project/a.rs", 3, 2)]);
        session.handle(Inbound::Query { q: "main".into(), seq: 1 }, &bridge);
        let out = session.handle(Inbound::Open { id: "/project/a.rs:3:2".into() }, &bridge);
        assert!(matches!(out.as_slice(), [Outbound::Opened]));
        assert_eq!(bridge.open_calls.borrow().as_slice(), &[("/project/a.rs".to_string(), 3, 2)]);
        let raw = bridge.get_storage("history.docsymbols").expect("Enter 成功后应写 history.docsymbols");
        assert_eq!(crate::history::parse(Some(raw)), vec!["main".to_string()]);
    }

    #[test]
    fn doc_symbols_init_error_repeats_on_query() {
        // init_error（撤权 / 无焦点编辑器）：每次查询都回同款 error，不回 results
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = Session::new(
            Mode::DocSymbols,
            default_settings(),
            "/project".into(),
            empty_index(),
            None,
            SessionExtra { init_error: Some("需要授权 code.semantics：Settings › Plugins › Vim Picker".into()), ..SessionExtra::default() },
        );
        let out = session.handle(Inbound::Query { q: "App".into(), seq: 1 }, &bridge);
        assert_eq!(out.len(), 1);
        assert!(
            matches!(&out[0], Outbound::Error { msg } if msg.contains("需要授权 code.semantics")),
            "实际 {out:?}"
        );
        assert!(session.table.is_empty(), "错误路径清空结果表");
        assert_eq!(session.last_results, Some((Vec::new(), false, None)));
    }

    #[test]
    fn init_doc_symbols_carries_first_results() {
        // docsymbols 与 buffers 同款：init 后紧跟首批 results
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = doc_session(vec![symbol("main", "function", "/project/a.rs", 0, 0)]);
        assert_eq!(init_shapes(&mut session, &bridge), vec!["init", "results"]);
        // 无数据但无错误（宿主回空列表）：同样 init + 空 results
        let mut session = doc_session(Vec::new());
        assert_eq!(init_shapes(&mut session, &bridge), vec!["init", "results"]);
        let out = session.initial_messages(&bridge);
        let Some(Outbound::Results { items, more, .. }) = out.last() else {
            panic!("应有 results，实际 {out:?}");
        };
        assert!(items.is_empty());
        assert!(!more);
    }

    #[test]
    fn doc_symbols_cursor_centers_symbol_line() {
        // cursor：走实时文档路径（document 优先），预览居中到符号行
        let bridge = FakeBridge::new(TextSearch::default())
            .with_document("a.rs", Document { version: 1, text: "fn main() {}\nlet x = 1;\n".into() });
        let mut session = doc_session(vec![symbol("unused", "constant", "/project/a.rs", 1, 4)]);
        session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        let out = session.handle(Inbound::Cursor { id: "/project/a.rs:1:4".into() }, &bridge);
        let Some(Outbound::Preview { line, path, .. }) = out.first() else {
            panic!("应有 preview，实际 {out:?}");
        };
        assert_eq!(*line, 1, "居中到符号行（files/buffers 之外的默认行为）");
        assert_eq!(path, "a.rs");
        assert_eq!(*bridge.document_calls.borrow(), 1, "cursor 走 document 实时内容");
    }

    #[test]
    fn resume_doc_symbols_replays_results_and_refetches_live_document() {
        // docsymbols 会话 resume（R6）：set_resuming 后 initial_messages 为
        // [Init{resume:true}, Results]（重放上次结果、不重算）；set_resuming
        // 清实时缓存，恢复后的 cursor 重新取实时文档
        let bridge = FakeBridge::new(TextSearch::default())
            .with_document("a.rs", Document { version: 1, text: "fn one() {}\nfn two() {}\n".into() });
        let mut session = doc_session(vec![
            symbol("one", "function", "/project/a.rs", 0, 0),
            symbol("two", "function", "/project/a.rs", 1, 0),
        ]);
        session.handle(Inbound::Query { q: String::new(), seq: 3 }, &bridge);
        session.handle(Inbound::Cursor { id: "/project/a.rs:1:0".into() }, &bridge);
        assert_eq!(session.active_id.as_deref(), Some("/project/a.rs:1:0"));
        // 同路径二次 cursor 走 live_lines 缓存，不再调宿主
        session.handle(Inbound::Cursor { id: "/project/a.rs:1:0".into() }, &bridge);
        assert_eq!(*bridge.document_calls.borrow(), 1, "缓存复用不调宿主");
        // resume：重放 [Init{resume:true}, Results]
        session.set_resuming();
        let out = session.initial_messages(&bridge);
        assert_eq!(out.len(), 2, "init + results，实际 {out:?}");
        assert!(
            matches!(out.first(), Some(Outbound::Init { resume: true, mode: Mode::DocSymbols, .. })),
            "实际 {out:?}"
        );
        let Some(Outbound::Results { seq, mode, items, .. }) = out.last() else {
            panic!("应有重放的 results，实际 {out:?}");
        };
        assert_eq!((*seq, *mode), (3, Mode::DocSymbols), "重放用会话当前 seq");
        let names: Vec<&str> = items.iter().map(|i| i.text.as_deref().unwrap()).collect();
        assert_eq!(names, vec!["one", "two"], "重放空查询的全部符号（大纲顺序）");
        // 恢复后 cursor 重新取实时文档（set_resuming 已清 live_lines）
        session.handle(Inbound::Cursor { id: "/project/a.rs:1:0".into() }, &bridge);
        assert_eq!(*bridge.document_calls.borrow(), 2, "resume 后 cursor 重新取实时文档");
    }


    #[test]
    fn grep_whole_word_pushes_to_host_and_local_regex() {
        // 整词：TextQuery.whole_word 透传宿主；本地正则对词内前缀不高亮、独立词高亮
        let _mock = mock_host(); // 耗时日志走 host::log，需要 mock
        let search = TextSearch {
            matches: vec![text_match("/project/a.rs", 0, "foobar"), text_match("/project/a.rs", 1, "foo bar")],
            limit_hit: false,
        };
        let bridge = FakeBridge::new(search);
        let mut session = grep_session(&bridge);
        session.whole_word = true;
        let out = session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        assert_eq!(bridge.whole_words.borrow().as_slice(), &[true], "TextQuery.whole_word 透传宿主");
        let Some(Outbound::Results { items, .. }) = out.iter().find(|m| matches!(m, Outbound::Results { .. }))
        else {
            panic!("应有 results，实际 {out:?}");
        };
        let foobar = items.iter().find(|i| i.line == Some(0)).unwrap();
        let foo_bar = items.iter().find(|i| i.line == Some(1)).unwrap();
        assert_eq!(foobar.hl, Vec::new(), "整词下 foobar 内的 foo 不高亮");
        assert_eq!(foo_bar.hl, vec![(0, 3)], "独立词 foo 高亮");
    }

    #[test]
    fn grep_cache_key_distinguishes_whole_word() {
        // 缓存键含 whole_word：同 q 切开关后重调宿主，不误用旧缓存
        let _mock = mock_host(); // 耗时日志走 host::log，需要 mock
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        assert_eq!(*bridge.search_calls.borrow(), 1);
        session.whole_word = true;
        session.handle(Inbound::Query { q: "foo".into(), seq: 2 }, &bridge);
        assert_eq!(*bridge.search_calls.borrow(), 2, "开关变化不得命中旧缓存");
        session.handle(Inbound::Query { q: "foo".into(), seq: 3 }, &bridge);
        assert_eq!(*bridge.search_calls.borrow(), 2, "同 q 同开关走缓存");
    }

    // ---- 实时预览 ----

    #[test]
    fn cursor_uses_live_document_and_reuses_same_version() {
        // document 有该文件：预览来自 document（实时内容）而非 read_file；
        // 同路径第二次 cursor 复用 live_lines，不再调宿主
        let _mock = mock_host(); // 耗时日志走 host::log，需要 mock
        let search = TextSearch { matches: vec![text_match("/project/a.rs", 0, "foo")], limit_hit: false };
        let bridge = FakeBridge::new(search)
            .with_file("/project/a.rs", "disk content")
            .with_document("a.rs", Document { version: 7, text: "doc line foo\n".into() });
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        let out = session.handle(Inbound::Cursor { id: "/project/a.rs:0".into() }, &bridge);
        let Some(Outbound::Preview { lines, .. }) = out.first() else {
            panic!("应发 preview，实际 {out:?}");
        };
        assert_eq!(lines.as_slice(), &["doc line foo".to_string()], "预览来自 document 而非 read_file");
        assert_eq!(*bridge.document_calls.borrow(), 1);
        let out = session.handle(Inbound::Cursor { id: "/project/a.rs:0".into() }, &bridge);
        assert!(matches!(out.first(), Some(Outbound::Preview { .. })), "二次 cursor 仍出预览");
        assert_eq!(*bridge.document_calls.borrow(), 1, "同路径复用 live_lines，不调宿主");
    }

    #[test]
    fn cursor_document_with_nul_reports_binary() {
        // document 来源同样保留 NUL → 二进制检查
        let _mock = mock_host();
        let search = TextSearch { matches: vec![text_match("/project/a.rs", 0, "foo")], limit_hit: false };
        let bridge =
            FakeBridge::new(search).with_document("a.rs", Document { version: 1, text: "a\0b".into() });
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        let out = session.handle(Inbound::Cursor { id: "/project/a.rs:0".into() }, &bridge);
        assert!(matches!(&out[0], Outbound::PreviewError { msg, .. } if msg.contains("二进制")));
    }

    #[test]
    fn cursor_falls_back_to_read_file_without_document() {
        // document 未命中：回落 stat + read_file（现有预览缓存路径）
        let _mock = mock_host();
        let search = TextSearch { matches: vec![text_match("/project/a.rs", 0, "foo")], limit_hit: false };
        let bridge = FakeBridge::new(search).with_file("/project/a.rs", "disk foo line\n");
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        let out = session.handle(Inbound::Cursor { id: "/project/a.rs:0".into() }, &bridge);
        let Some(Outbound::Preview { lines, .. }) = out.first() else {
            panic!("应发 preview，实际 {out:?}");
        };
        assert_eq!(lines.as_slice(), &["disk foo line".to_string()], "回落 read_file");
        assert_eq!(*bridge.document_calls.borrow(), 1, "document 被尝试过一次");
    }

    #[test]
    fn buffers_preview_centers_first_line() {
        // buffers 模式预览居中第 0 行（看文件头）
        let _mock = mock_host();
        let bridge = FakeBridge::new(TextSearch::default()).with_file("/project/a.rs", "l0\nl1\nl2");
        let mut session = buffers_session(vec![open_editor("/project/a.rs", false, false)]);
        // 先查询一次填充结果表（cursor 的 id 查表而来）
        session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        let out = session.handle(Inbound::Cursor { id: "/project/a.rs".into() }, &bridge);
        let Some(Outbound::Preview { line, lines, .. }) = out.first() else {
            panic!("应发 preview，实际 {out:?}");
        };
        assert_eq!(*line, 0, "buffers 模式居中第 0 行");
        assert_eq!(lines.as_slice(), &["l0".to_string(), "l1".to_string(), "l2".to_string()]);
    }

    // ---- 历史 ----

    #[test]
    fn history_open_and_close_record_per_mode() {
        // open 与 record_history（模拟 closed）各记一条；同查询不重复；按模式分键
        let _mock = mock_host();
        let search = TextSearch { matches: vec![text_match("/project/a.rs", 0, "foo")], limit_hit: false };
        let bridge = FakeBridge::new(search).with_file("/project/a.rs", "foo");
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        // open 成功记一条
        session.handle(Inbound::Open { id: "/project/a.rs:0".into() }, &bridge);
        assert_eq!(
            crate::history::parse(bridge.get_storage("history.grep")),
            vec!["foo".to_string()],
            "open 成功后记入 history.grep"
        );
        // 模拟 closed：同 q 不重复
        session.record_history(&bridge);
        assert_eq!(
            crate::history::parse(bridge.get_storage("history.grep")),
            vec!["foo".to_string()],
            "同查询不重复"
        );
        // 换查询再记
        session.handle(Inbound::Query { q: "bar".into(), seq: 2 }, &bridge);
        session.record_history(&bridge);
        assert_eq!(
            crate::history::parse(bridge.get_storage("history.grep")),
            vec!["foo".to_string(), "bar".to_string()]
        );
        // 按模式分键：buffers 会话写 history.buffers，不污染 history.grep
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = buffers_session(vec![open_editor("/project/b.rs", false, false)]);
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        session.record_history(&bridge);
        assert_eq!(
            crate::history::parse(bridge.get_storage("history.buffers")),
            vec!["foo".to_string()],
            "buffers 模式分键 history.buffers"
        );
        assert_eq!(bridge.get_storage("history.grep"), None, "模式分键互不污染");
    }

    // ---- resume / init ----

    #[test]
    fn resume_replays_last_results_without_host_call() {
        // resume：init(resume=true, q, active=下标) + 上次 results；不调宿主不重算
        let _mock = mock_host();
        let search = TextSearch { matches: vec![text_match("/project/a.rs", 0, "foo")], limit_hit: false };
        let bridge = FakeBridge::new(search).with_file("/project/a.rs", "foo");
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Query { q: "foo".into(), seq: 3 }, &bridge);
        session.handle(Inbound::Cursor { id: "/project/a.rs:0".into() }, &bridge);
        assert_eq!(session.active_id.as_deref(), Some("/project/a.rs:0"));
        // open 成功记入历史（resume 的 init.history 应带上）
        session.handle(Inbound::Open { id: "/project/a.rs:0".into() }, &bridge);
        session.set_resuming();
        let calls_before = *bridge.search_calls.borrow();
        let out = session.initial_messages(&bridge);
        assert_eq!(out.len(), 2, "init + results，实际 {out:?}");
        let Some(Outbound::Init { resume, q, active, history, .. }) = out.first() else {
            panic!("应有 init，实际 {out:?}");
        };
        assert!(*resume);
        assert_eq!(q.as_deref(), Some("foo"), "恢复上次查询");
        assert_eq!(*active, Some(0), "active_id 在 last_results 里的下标");
        assert_eq!(history.as_slice(), &["foo".to_string()], "open 时已记历史");
        let Some(Outbound::Results { seq, items, more, note, .. }) = out.last() else {
            panic!("应有 results，实际 {out:?}");
        };
        assert_eq!(*seq, 3, "resume 用会话当前 seq");
        let (expected_items, expected_more, expected_note) = session.last_results.clone().unwrap();
        assert_eq!((items.clone(), *more, note.clone()), (expected_items, expected_more, expected_note));
        assert_eq!(*bridge.search_calls.borrow(), calls_before, "resume 不调宿主");
        // active_id 不在结果里时 active 为 None
        session.active_id = Some("gone".into());
        let out = session.initial_messages(&bridge);
        let Some(Outbound::Init { active, .. }) = out.first() else {
            panic!("应有 init，实际 {out:?}");
        };
        assert_eq!(*active, None, "找不到 active_id 时 active 为 None");
    }

    #[test]
    fn resume_skips_init_error() {
        // resume 路径不发 init_error、不重算：只有 Init + Results
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = Session::new(
            Mode::Grep,
            default_settings(),
            "/project".into(),
            empty_index(),
            None,
            SessionExtra { init_error: Some("编辑器读取失败：boom".into()), ..SessionExtra::default() },
        );
        session.last_results = Some((Vec::new(), false, None));
        session.set_resuming();
        let out = session.initial_messages(&bridge);
        assert_eq!(out.len(), 2, "resume 不发 init_error，实际 {out:?}");
        assert!(matches!(out.first(), Some(Outbound::Init { resume: true, .. })));
        assert!(matches!(out.last(), Some(Outbound::Results { .. })));
    }

    #[test]
    fn init_error_suppresses_first_results() {
        // 修正 1：普通路径 init_error 有值时只发 Init + Error——空 results 会用
        // 「无匹配」盖掉错误，故 buffers / files / diagnostics 的首批一并抑制
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = Session::new(
            Mode::Buffers,
            default_settings(),
            "/project".into(),
            empty_index(),
            None,
            SessionExtra { init_error: Some("boom".into()), ..SessionExtra::default() },
        );
        assert_eq!(init_shapes(&mut session, &bridge), vec!["init", "error"], "buffers 首批 results 被抑制");
    }

    #[test]
    fn hidden_updates_last_results_for_resume() {
        // 修正 A：hidden 重发路径与各 compute_* 一致，发 Results 前同步
        // last_results（否则 hidden 切换后 resume 重放旧结果）
        let _mock = mock_host(); // 耗时日志走 host::log，需要 mock
        let bridge = FakeBridge::new(TextSearch {
            matches: vec![text_match("/project/a.rs", 0, "foo"), text_match("/project/.env", 0, "foo")],
            limit_hit: false,
        });
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        // 默认隐藏关：.env 是 dotfile，首次查询就只剩 a.rs
        assert_eq!(session.last_results.as_ref().map(|(i, _, _)| i.len()), Some(1), "查询后记录 1 条");
        // 开隐藏：.env 回来，last_results 必须同步为 2 条
        session.handle(Inbound::Hidden { on: true }, &bridge);
        let Some((items, more, note)) = session.last_results.clone() else {
            panic!("hidden 后 last_results 应有值");
        };
        assert_eq!((items.len(), more, note), (2, false, None), "hidden 后同步为新结果");
        assert!(
            items.iter().any(|i| i.id == "/project/.env:0"),
            "重放内容含开隐藏后回归的 .env，实际 {items:?}"
        );
    }

    #[test]
    fn snapshot_lines_reuses_cache_across_calls() {
        // 修正 B：snapshot_lines 首次拆行入缓存，之后直接返回缓存引用（不重拆）。
        // 用「污染缓存」验证：若第二次调用重拆，污染会被覆盖
        let mut session = lines_session("a\nb");
        let first = session.snapshot_lines().cloned();
        assert_eq!(first.as_deref(), Some(&["a".to_string(), "b".to_string()][..]), "首次调用拆行");
        session.snap_lines.as_mut().unwrap().push("POLLUTED".into());
        let second = session.snapshot_lines().cloned();
        assert_eq!(
            second.as_deref(),
            Some(&["a".to_string(), "b".to_string(), "POLLUTED".to_string()][..]),
            "第二次调用直接返回缓存，不重拆"
        );
        // 无快照：返回 None 且不 panic
        let mut session = extra_session(Mode::Lines);
        assert!(session.snapshot_lines().is_none(), "无快照返回 None");
    }

    #[test]
    fn lines_query_reuses_snapshot_cache() {
        // compute_lines 走 snapshot_lines：查询后的拆行缓存就位（首次拆行，后续
        // 查询复用同一份，污染标记不被覆盖）
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = lines_session("foo\nbar");
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        assert_eq!(session.snap_lines.as_deref(), Some(&["foo".to_string(), "bar".to_string()][..]), "查询后缓存就位");
        session.snap_lines.as_mut().unwrap().insert(0, "POLLUTED".into());
        session.handle(Inbound::Query { q: "bar".into(), seq: 2 }, &bridge);
        assert_eq!(
            session.snap_lines.as_deref(),
            Some(&["POLLUTED".to_string(), "foo".to_string(), "bar".to_string()][..]),
            "第二次查询复用缓存，不重拆"
        );
    }

    #[test]
    fn set_resuming_clears_live_and_preview_cache() {
        // 修正 C：关闭到恢复之间文件可能被改，set_resuming 失效实时预览与
        // 磁盘预览缓存（resume 后的 cursor 重新取内容）
        let _mock = mock_host();
        let search = TextSearch { matches: vec![text_match("/project/a.rs", 0, "foo")], limit_hit: false };
        let bridge = FakeBridge::new(search)
            .with_file("/project/a.rs", "disk foo")
            .with_document("a.rs", Document { version: 7, text: "doc foo".into() });
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        session.handle(Inbound::Cursor { id: "/project/a.rs:0".into() }, &bridge);
        assert_eq!(session.live_lines.len(), 1, "cursor 后实时预览缓存就位");
        session.handle(Inbound::Cursor { id: "/project/a.rs:0".into() }, &bridge);
        // live 命中后 read_file 未发生，preview_cache 仍空；手动塞一条验证被清
        session.preview_cache.insert("/project/a.rs".into(), None, "stale".into());
        session.set_resuming();
        assert!(session.live_lines.is_empty(), "set_resuming 清空 live_lines");
        assert!(
            !session.preview_cache.get("/project/a.rs", None).is_some(),
            "set_resuming 清空 preview_cache"
        );
    }

    #[test]
    fn mode_switch_between_new_modes_is_ignored() {
        // 修正 2：buffers 收到 Mode{Grep} —— 不切模式、不出站、不调宿主
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = buffers_session(vec![open_editor("/project/a.rs", false, false)]);
        let out = session.handle(Inbound::Mode { mode: Mode::Grep }, &bridge);
        assert!(out.is_empty(), "实际 {out:?}");
        assert_eq!(session.mode, Mode::Buffers, "模式不变");
        assert_eq!(*bridge.search_calls.borrow(), 0, "不重算不调宿主");
    }

    // ---- 审查修正批次（2026-12-19）：R2 / R3 / R10 / R12 ----

    #[test]
    fn init_error_repeats_on_every_query_for_data_sources() {
        // R2/H2：数据源加载失败时每次查询都回 error，不得以空 results 盖掉提示
        //（与 compute_files 对 find_error 的既有模式一致）
        let bridge = FakeBridge::new(TextSearch::default());
        for mode in [Mode::Buffers, Mode::Diagnostics] {
            let mut session = Session::new(
                mode,
                default_settings(),
                "/project".into(),
                empty_index(),
                None,
                SessionExtra {
                    init_error: Some("需要授权 editor.read：Settings › Plugins › Vim Picker".into()),
                    ..SessionExtra::default()
                },
            );
            let out = session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
            assert_eq!(out.len(), 1, "mode={mode:?} 只发 error，实际 {out:?}");
            assert!(
                matches!(&out[0], Outbound::Error { msg } if msg.contains("需要授权 editor.read")),
                "mode={mode:?} 实际 {out:?}"
            );
            assert_eq!(session.last_results, Some((Vec::new(), false, None)), "错误路径清 last_results");
            // 再查一次仍回 error（每次查询都可见）
            let out = session.handle(Inbound::Query { q: "x".into(), seq: 2 }, &bridge);
            assert!(matches!(&out[0], Outbound::Error { .. }), "mode={mode:?} 第二次查询仍回 error");
        }
        // lines 无快照 + init_error：用 init_error 文案（撤权时不误导）
        let mut session = Session::new(
            Mode::Lines,
            default_settings(),
            "/project".into(),
            empty_index(),
            None,
            SessionExtra {
                init_error: Some("需要授权 editor.read：Settings › Plugins › Vim Picker".into()),
                ..SessionExtra::default()
            },
        );
        let out = session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        assert!(
            matches!(&out[0], Outbound::Error { msg } if msg.contains("需要授权 editor.read")),
            "lines 用 init_error 文案，实际 {out:?}"
        );
        // 无 init_error 的 lines 无快照：仍提示聚焦编辑器
        let mut session = extra_session(Mode::Lines);
        let out = session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        assert!(
            matches!(&out[0], Outbound::Error { msg } if msg.contains("需要先聚焦一个编辑器")),
            "实际 {out:?}"
        );
    }

    #[test]
    fn error_paths_clear_last_results() {
        // R3/M1：错误路径统一清 last_results——出错后关闭再 resume 不得重放
        // 上一条成功查询的结果
        let _mock = mock_host();
        // grep 正则错误：foo 成功 → ( 报错 → resume 重放空 results
        let search = TextSearch { matches: vec![text_match("/project/a.rs", 0, "foo")], limit_hit: false };
        let bridge = FakeBridge::new(search).with_file("/project/a.rs", "foo");
        let mut session = grep_session(&bridge);
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        assert_eq!(session.last_results.as_ref().map(|(i, _, _)| i.len()), Some(1), "前置：foo 有结果");
        let out = session.handle(Inbound::Query { q: "(".into(), seq: 2 }, &bridge);
        assert!(matches!(&out[0], Outbound::Error { msg } if msg.contains("正则错误")), "实际 {out:?}");
        assert_eq!(session.last_results, Some((Vec::new(), false, None)), "正则错误清 last_results");
        session.set_resuming();
        let out = session.initial_messages(&bridge);
        assert_eq!(out.len(), 2, "init + 重放 results，实际 {out:?}");
        let Some(Outbound::Init { resume, q, .. }) = out.first() else {
            panic!("应有 init，实际 {out:?}");
        };
        assert!(*resume, "resume 标记");
        assert_eq!(q.as_deref(), Some("("), "恢复出错时的查询");
        let Some(Outbound::Results { items, more, note, .. }) = out.last() else {
            panic!("应有重放 results，实际 {out:?}");
        };
        assert!(items.is_empty() && !more && note.is_none(), "重放空 results（不重放 foo 的旧结果），实际 {items:?}");

        // symbols 宿主错误同款
        let mut bridge =
            FakeBridge::new(TextSearch::default()).with_symbols(vec![symbol("main", "function", "/project/a.rs", 0, 0)]);
        let mut session = extra_session(Mode::Symbols);
        session.handle(Inbound::Query { q: "ma".into(), seq: 1 }, &bridge);
        assert_eq!(session.last_results.as_ref().map(|(i, _, _)| i.len()), Some(1), "前置：symbols 有结果");
        bridge.symbols_err = Some(Error::Failed("boom".into()));
        let out = session.handle(Inbound::Query { q: "x".into(), seq: 2 }, &bridge);
        assert!(out.iter().any(|m| matches!(&m, Outbound::Error { msg } if msg.contains("搜索失败"))));
        assert_eq!(session.last_results, Some((Vec::new(), false, None)), "symbols 宿主错误清 last_results");

        // files 的 find_error 分支同款（grep 成功后 Tab 到 files）
        let bridge = FakeBridge::new(TextSearch { matches: vec![text_match("/project/a.rs", 0, "foo")], limit_hit: false });
        let mut session = Session::new(
            Mode::Grep,
            default_settings(),
            "/project".into(),
            empty_index(),
            Some("文件列表获取失败：boom".into()),
            SessionExtra::default(),
        );
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        assert!(!session.table.is_empty(), "前置：grep 结果表非空");
        let out = session.handle(Inbound::Mode { mode: Mode::Files }, &bridge);
        assert!(out.iter().any(|m| matches!(&m, Outbound::Error { msg } if msg.contains("文件列表获取失败"))));
        assert!(session.table.is_empty(), "find_error 分支清结果表");
        assert_eq!(session.last_results, Some((Vec::new(), false, None)), "find_error 分支清 last_results");
    }

    #[test]
    fn buffers_dirty_flag_carries_warning_tone() {
        // R10/L6：dirty 编辑器的 ● 用 warning 色（tone-warning），非 dirty 无 tone
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = buffers_session(vec![
            open_editor("/project/dirty.rs", true, false),
            open_editor("/project/clean.rs", false, false),
            open_editor("/project/active.rs", false, true),
            open_editor("/project/both.rs", true, true),
        ]);
        let out = session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        let Some(Outbound::Results { items, .. }) = out.first() else {
            panic!("应有 results，实际 {out:?}");
        };
        let tones: Vec<Option<Tone>> = items.iter().map(|i| i.tone).collect();
        assert_eq!(
            tones,
            vec![Some(Tone::Warning), None, None, Some(Tone::Warning)],
            "dirty → Some(Warning)，其余 None"
        );
    }

    #[test]
    fn cursor_lines_mode_previews_from_snapshot() {
        // R12a：Lines 预览借用快照（不调宿主）、居中命中行、hl 取自 last_results
        // 里该 item 的区间
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = lines_session("fn main() {}\nlet foo = 1;\nfoo bar\nzzz\nfoo");
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        let out = session.handle(Inbound::Cursor { id: "/project/a.rs:1".into() }, &bridge);
        let Some(Outbound::Preview { path, line, first, lines, hl, big, .. }) = out.first() else {
            panic!("应发 preview，实际 {out:?}");
        };
        assert_eq!(path, "a.rs");
        assert_eq!((*line, *first, *big), (1, 0, false), "居中命中行 1，小文件全文开窗");
        assert_eq!(
            lines.as_slice(),
            &["fn main() {}".to_string(), "let foo = 1;".to_string(), "foo bar".to_string(), "zzz".to_string(), "foo".to_string()],
            "预览来自快照全文"
        );
        // hl 取自 last_results 里该 item 的区间，且落在命中行上
        let item = session
            .last_results
            .as_ref()
            .and_then(|(items, _, _)| items.iter().find(|i| i.id == "/project/a.rs:1"))
            .expect("last_results 里有该 item");
        let got: Vec<(u32, u32)> = hl.iter().map(|h| (h.col, h.col + h.len)).collect();
        assert_eq!(got, item.hl, "hl 与该 item 的区间一致");
        assert!(hl.iter().all(|h| h.line == 1), "hl 落在行 1");
        // 快照路径不触宿主：document / read_file 都未被调用（read_file 未预置
        // 文件，走回落必然 PreviewError，能拿到 Preview 即未回落）
        assert_eq!(*bridge.document_calls.borrow(), 0, "Lines 预览不调 document");
    }

    #[test]
    fn cursor_lines_mode_big_snapshot_windowed() {
        // R12a：大快照 big=true、窗口居中且 ≤601 行
        let bridge = FakeBridge::new(TextSearch::default());
        let text: String = (0..1200)
            .map(|i| format!("L{i:05} {}", "x".repeat(190)))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.len() > 200_000, "前置：快照超过大文件阈值");
        let mut session = lines_session(&text);
        session.handle(Inbound::Query { q: "L01000".into(), seq: 1 }, &bridge);
        let out = session.handle(Inbound::Cursor { id: "/project/a.rs:1000".into() }, &bridge);
        let Some(Outbound::Preview { line, first, lines, big, .. }) = out.first() else {
            panic!("应发 preview，实际 {out:?}");
        };
        assert_eq!((*line, *big), (1000, true), "居中行 1000、big=true");
        assert_eq!(*first, 700, "窗口起点 = 行号 - 300");
        assert!(lines.len() <= 601, "窗口 ≤601 行，实际 {}", lines.len());
    }

    #[test]
    fn cursor_diagnostics_and_symbols_live_and_fallback_paths() {
        // R12b：document 有值走 live 路径（第二次不调宿主）；无值回落 read_file；
        // symbols 模式同路径复用
        let bridge = FakeBridge::new(TextSearch::default())
            .with_document("b.rs", Document { version: 5, text: "doc b0\nerr line\n".into() })
            .with_file("/project/b.rs", "disk b0\nerr line\n");
        let mut session = diag_session(vec![flat("/project/b.rs", 1, 0, Severity::Error, "err b")]);
        session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        let out = session.handle(Inbound::Cursor { id: "/project/b.rs:1:0".into() }, &bridge);
        let Some(Outbound::Preview { lines, .. }) = out.first() else {
            panic!("应发 preview，实际 {out:?}");
        };
        assert_eq!(
            lines.as_slice(),
            &["doc b0".to_string(), "err line".to_string()],
            "document 实时内容优先于磁盘"
        );
        assert_eq!(*bridge.document_calls.borrow(), 1);
        let out = session.handle(Inbound::Cursor { id: "/project/b.rs:1:0".into() }, &bridge);
        assert!(matches!(out.first(), Some(Outbound::Preview { .. })), "二次 cursor 仍出预览");
        assert_eq!(*bridge.document_calls.borrow(), 1, "同路径复用 live_lines，不再调宿主");

        // 无 document：回落磁盘 read_file
        let bridge = FakeBridge::new(TextSearch::default()).with_file("/project/b.rs", "disk b0\nerr line\n");
        let mut session = diag_session(vec![flat("/project/b.rs", 1, 0, Severity::Error, "err b")]);
        session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        let out = session.handle(Inbound::Cursor { id: "/project/b.rs:1:0".into() }, &bridge);
        let Some(Outbound::Preview { lines, .. }) = out.first() else {
            panic!("应发 preview，实际 {out:?}");
        };
        assert_eq!(lines.as_slice(), &["disk b0".to_string(), "err line".to_string()], "无 document 回落 read_file");

        // symbols 模式：live 命中同路径第二次不调宿主
        let bridge = FakeBridge::new(TextSearch::default())
            .with_document("a.rs", Document { version: 1, text: "fn main() {}\n".into() });
        let mut session = extra_session(Mode::Symbols);
        session.table.insert("/project/a.rs:0:3".into(), ("/project/a.rs".into(), 0, 3));
        assert!(matches!(
            session.handle(Inbound::Cursor { id: "/project/a.rs:0:3".into() }, &bridge).first(),
            Some(Outbound::Preview { .. })
        ));
        assert!(matches!(
            session.handle(Inbound::Cursor { id: "/project/a.rs:0:3".into() }, &bridge).first(),
            Some(Outbound::Preview { .. })
        ));
        assert_eq!(*bridge.document_calls.borrow(), 1, "symbols live 复用");
    }

    #[test]
    fn live_lines_cleared_at_capacity() {
        // R12b：live_lines 到容量 8 再插入 → 整体清空再插（留下最新一条）
        let mut bridge = FakeBridge::new(TextSearch::default());
        for i in 0..9 {
            bridge = bridge.with_document(&format!("d{i}.rs"), Document { version: 1, text: format!("line {i}") });
        }
        let problems: Vec<_> = (0..9)
            .map(|i| flat(&format!("/project/d{i}.rs"), 0, 0, Severity::Error, &format!("err {i}")))
            .collect();
        let mut session = diag_session(problems);
        session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        for i in 0..8 {
            session.handle(Inbound::Cursor { id: format!("/project/d{i}.rs:0:0") }, &bridge);
        }
        assert_eq!(session.live_lines.len(), 8, "容量 8");
        session.handle(Inbound::Cursor { id: "/project/d8.rs:0:0".into() }, &bridge);
        assert_eq!(session.live_lines.len(), 1, "第 9 条触发整体清空再插");
        assert!(session.live_lines.contains_key("/project/d8.rs"), "留下的是最新一条");
    }

    #[test]
    fn data_error_maps_snap_errors_to_messages() {
        // R12c：三类 SnapErr 的文案映射（Other → 「获取数据失败：」前缀）
        use crate::editor::SnapErr;
        assert_eq!(crate::data_error(SnapErr::NoEditor), "需要先聚焦一个编辑器");
        assert_eq!(
            crate::data_error(SnapErr::Denied("editor.read".into())),
            "需要授权 editor.read：Settings › Plugins › Vim Picker"
        );
        assert_eq!(
            crate::data_error(SnapErr::Other(Error::Failed("boom".into()))),
            "获取数据失败：boom"
        );
    }

    #[test]
    fn record_history_keys_per_new_mode() {
        // R12e：lines / diagnostics / symbols 分键 history.<mode>
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = lines_session("foo\nbar");
        session.handle(Inbound::Query { q: "foo".into(), seq: 1 }, &bridge);
        session.record_history(&bridge);
        assert_eq!(
            crate::history::parse(bridge.get_storage("history.lines")),
            vec!["foo".to_string()],
            "lines 分键 history.lines"
        );
        let mut session = diag_session(vec![flat("/project/b.rs", 0, 0, Severity::Error, "err")]);
        session.handle(Inbound::Query { q: "err".into(), seq: 1 }, &bridge);
        session.record_history(&bridge);
        assert_eq!(
            crate::history::parse(bridge.get_storage("history.diagnostics")),
            vec!["err".to_string()],
            "diagnostics 分键 history.diagnostics"
        );
        let bridge =
            FakeBridge::new(TextSearch::default()).with_symbols(vec![symbol("main", "function", "/project/a.rs", 0, 0)]);
        let mut session = extra_session(Mode::Symbols);
        session.handle(Inbound::Query { q: "main".into(), seq: 1 }, &bridge);
        session.record_history(&bridge);
        assert_eq!(
            crate::history::parse(bridge.get_storage("history.symbols")),
            vec!["main".to_string()],
            "symbols 分键 history.symbols"
        );
        assert_eq!(bridge.get_storage("history.grep"), None, "模式分键互不污染");
    }

    #[test]
    fn resume_replays_empty_when_last_results_missing() {
        // R12f：last_results == None 的会话 resume 重放空 Results（不报错不重算）
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = grep_session(&bridge);
        session.set_resuming();
        let out = session.initial_messages(&bridge);
        assert_eq!(out.len(), 2, "init + 空 results，实际 {out:?}");
        assert!(matches!(out.first(), Some(Outbound::Init { resume: true, .. })));
        let Some(Outbound::Results { items, more, note, .. }) = out.last() else {
            panic!("应有重放 results，实际 {out:?}");
        };
        assert!(items.is_empty() && !more && note.is_none(), "重放空 results，实际 {out:?}");
    }

    #[test]
    fn resume_buffers_replay_keeps_flags_and_tone() {
        // R12f：buffers 会话的 resume 重放保留 flag 与 tone
        let bridge = FakeBridge::new(TextSearch::default());
        let mut session = buffers_session(vec![open_editor("/project/dirty.rs", true, false)]);
        session.handle(Inbound::Query { q: String::new(), seq: 1 }, &bridge);
        session.set_resuming();
        let out = session.initial_messages(&bridge);
        let Some(Outbound::Results { items, .. }) = out.last() else {
            panic!("应有重放 results，实际 {out:?}");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].flag.as_deref(), Some("●"), "重放保留 flag");
        assert_eq!(items[0].tone, Some(Tone::Warning), "重放保留 tone");
    }

    #[test]
    fn hidden_after_host_error_only_echoes() {
        // R12g：grep 缓存未命中（宿主失败后换查询，无新缓存）→ hidden 只回显
        // 不出 Results
        let mut bridge = FakeBridge::new(TextSearch::default());
        bridge.search_err = Some(Error::Failed("boom".into()));
        let mut session = grep_session(&bridge);
        let out = session.handle(Inbound::Query { q: "bar".into(), seq: 1 }, &bridge);
        assert!(out.iter().any(|m| matches!(m, Outbound::Error { .. })), "前置：宿主失败报错");
        let out = session.handle(Inbound::Hidden { on: true }, &bridge);
        assert_eq!(out.len(), 1, "只回显 hidden，实际 {out:?}");
        assert!(matches!(&out[0], Outbound::Hidden { on: true }));
    }
}
