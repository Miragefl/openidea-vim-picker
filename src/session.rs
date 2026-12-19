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
use crate::proto::{Inbound, Item, Mode, Outbound};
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
            whole_word: false,
            prefill: None,
            history: Vec::new(),
            init_error: None,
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
    /// 最近一次 `(q, TextSearch)` 缓存：hidden / mode 切换不重调宿主。
    pub grep_cache: Option<(String, TextSearch)>,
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
}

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
            whole_word: extra.whole_word,
            prefill: extra.prefill,
            history: extra.history,
            init_error: extra.init_error,
            last_results: None,
            active_id: None,
            resuming: false,
        }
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

    /// 弹窗打开后的首批出站消息：init（模式、隐藏开关、分栏比例、
    /// filesTruncated、预填 q、整词开关、历史、resume 标志），files 模式
    /// 再带首批 results（find_files 失败则由 compute_files 发 error）；
    /// buffers / diagnostics 随 init 带首批占位 results；init_error 有值时
    /// init 后紧跟一条 error。页面 ready 与 lib.rs 的重入路径（弹窗已开时
    /// 再运行命令）两条路径共用。
    pub fn initial_messages(&mut self, bridge: &dyn HostBridge) -> Vec<Outbound> {
        let mut out = vec![Outbound::Init {
            mode: self.mode,
            show_hidden: self.show_hidden,
            split: read_split(bridge),
            files_truncated: self.files_truncated,
            q: self.prefill.clone(),
            whole_word: self.whole_word,
            history: self.history.clone(),
            resume: self.resuming,
            active: None,
        }];
        // init_error 紧跟 init（建会话期间的附加错误，如编辑器快照失败）
        if let Some(err) = self.init_error.clone() {
            out.push(Outbound::Error { msg: err });
        }
        if self.mode == Mode::Files {
            out.extend(self.compute_files());
        }
        // buffers / diagnostics 的候选在会话里（建会话时取样），随 init 出首批；
        // lines / symbols 骨架期不带首批（查询驱动）
        match self.mode {
            Mode::Buffers => out.extend(self.compute_buffers()),
            Mode::Diagnostics => out.extend(self.compute_diagnostics()),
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
        }
    }

    /// mode：切换后用当前 q 在新模式下重算并重发（seq 不变）。
    fn on_mode(&mut self, mode: Mode, bridge: &dyn HostBridge) -> Vec<Outbound> {
        if mode == self.mode {
            return Vec::new();
        }
        self.mode = mode;
        match mode {
            // files：候选在会话里，直接重算
            Mode::Files => self.compute_files(),
            // grep：空查询发空 results；有缓存不调宿主；缓存缺失才调
            Mode::Grep => self.compute_grep(bridge),
            // buffers / lines / diagnostics / symbols：骨架期不重算不出站
            //（首批只在 init / query 驱动，见 compute_* 占位）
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
                // 仅当有当前 q 的缓存时重过滤重发（按原 seq）
                let cached = self
                    .grep_cache
                    .as_ref()
                    .filter(|(q, _)| *q == self.q)
                    .cloned()
                    .map(|(_, s)| s);
                if let (Some(search), Some(regex)) = (cached, self.regex.clone()) {
                    let (items, more) = self.grep_items(&search, &regex);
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

    /// cursor：查表 → 读文件（LRU 缓存，mtime 失效）→ 开窗 → 高亮 → preview。
    fn on_cursor(&mut self, id: &str, bridge: &dyn HostBridge) -> Vec<Outbound> {
        let Some(&(ref path, line, _)) = self.table.get(id) else {
            // 未知 id 静默忽略（设计稿 §6）：迟到的旧 id 对用户不可操作，
            // 报错只会把正常弹窗变成错误态
            return Vec::new();
        };
        let path = path.clone();
        let rel = rel_to_root(&path, &self.root).unwrap_or(&path).to_string();
        // mtime 失效缓存：stat 失败按 None 处理（缓存键一致仍可命中）
        let mtime = bridge.stat(&path).ok().and_then(|s| s.modified);
        let text = match self.preview_cache.get(&path, mtime) {
            Some(text) => text.to_string(),
            None => match bridge.read_file(&path) {
                Ok(text) => {
                    self.preview_cache.insert(path.clone(), mtime, text.clone());
                    text
                }
                Err(e) => {
                    return vec![Outbound::PreviewError { id: id.to_string(), msg: format!("读取失败：{e}") }];
                }
            },
        };
        // 含 NUL 字节视为二进制（read_file 只能回 UTF-8，NUL 是二进制的信号）
        if text.contains('\0') {
            return vec![Outbound::PreviewError { id: id.to_string(), msg: "二进制文件".into() }];
        }
        let lines = split_lines(&text);
        // files 模式固定看文件头；grep 模式居中到匹配行
        let center = if self.mode == Mode::Files { 0 } else { line };
        let win = window(&text, &lines, center);
        // grep 模式用同一份本地正则只对窗口内行算 hl（行号加 first 偏移）；
        // files 模式无高亮
        let hl = match (self.mode, &self.regex) {
            (Mode::Grep, Some(regex)) => highlight_all(regex, &win.lines, win.first),
            _ => Vec::new(),
        };
        vec![Outbound::Preview {
            id: id.to_string(),
            path: rel,
            line: center,
            first: win.first,
            lines: win.lines,
            hl,
            big: win.big,
        }]
    }

    /// open：查表 → open_location(path, line, col)（定位到首个匹配列，Telescope 行为）
    /// → opened / error。open 是用户主动动作，未知 id 仍报错提示。
    fn on_open(&mut self, id: &str, bridge: &dyn HostBridge) -> Vec<Outbound> {
        let Some(&(ref path, line, col)) = self.table.get(id) else {
            return vec![Outbound::Error { msg: "未知的结果 id".into() }];
        };
        match bridge.open_location(path, line, col) {
            Ok(()) => vec![Outbound::Opened],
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
            return vec![Outbound::Results { seq: self.seq, mode: Mode::Grep, items: Vec::new(), more: false, note: None }];
        }
        let case_sensitive = self.settings.case_mode.resolve(&self.q);
        let matcher = match search::build_matcher(&self.q, case_sensitive) {
            Ok(matcher) => matcher,
            // 非法正则：发 error 且不调宿主；结果表一并清空
            Err(e) => {
                self.regex = None;
                self.table.clear();
                return vec![Outbound::Error { msg: format!("正则错误：{e}") }];
            }
        };
        self.regex = Some(matcher.regex.clone());
        let mut out = Vec::new();
        let cached = self
            .grep_cache
            .as_ref()
            .filter(|(q, _)| *q == self.q)
            .cloned()
            .map(|(_, s)| s);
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
                whole_word: false,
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
                    self.grep_cache = Some((self.q.clone(), search.clone()));
                    search
                }
                Err(e) => {
                    // 宿主失败：结果表清空，只收转圈后按错误类别发文案
                    self.table.clear();
                    out.push(Outbound::Busy { on: false });
                    match e {
                        // 用户主动取消（弹窗切换 / 新查询打断）：不是故障，不报错
                        Error::Cancelled => {}
                        // 未授权：给出可操作的中文指引
                        Error::Denied(_) => {
                            out.push(Outbound::Error {
                                msg: "需要在 Settings › Plugins 授权 project.read".into(),
                            });
                        }
                        other => {
                            // 搜索失败：附细化关键词提示（T8，真机验收修正）
                            out.push(Outbound::Error { msg: format!("搜索失败：{other}（请细化关键词）") })
                        }
                    }
                    return out;
                }
            }
        };
        let (items, more) = self.grep_items(&search, &matcher.regex);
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
        // find_files 失败：每次进入 files 模式都要可见（不只 ready 那一次）
        if let Some(err) = self.find_error.clone() {
            return vec![Outbound::Error { msg: err }];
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
        vec![Outbound::Results { seq: self.seq, mode: Mode::Files, items, more, note: None }]
    }

    /// buffers 占位（骨架）：清空结果表回空 results；真实候选（open_editors）
    /// 的过滤打分在后续任务接入。
    fn compute_buffers(&mut self) -> Vec<Outbound> {
        self.table.clear();
        vec![Outbound::Results { seq: self.seq, mode: self.mode, items: vec![], more: false, note: None }]
    }

    /// lines 占位（骨架）：清空结果表回空 results；真实数据源（editor 快照）
    /// 的行匹配在后续任务接入。
    fn compute_lines(&mut self) -> Vec<Outbound> {
        self.table.clear();
        vec![Outbound::Results { seq: self.seq, mode: self.mode, items: vec![], more: false, note: None }]
    }

    /// diagnostics 占位（骨架）：清空结果表回空 results；真实数据源
    /// （扁平化诊断）的过滤打分在后续任务接入。
    fn compute_diagnostics(&mut self) -> Vec<Outbound> {
        self.table.clear();
        vec![Outbound::Results { seq: self.seq, mode: self.mode, items: vec![], more: false, note: None }]
    }

    /// symbols 占位（骨架）：清空结果表回空 results；真实数据源（宿主
    /// `Project::symbols`）的查询在后续任务接入——签名带 bridge 但本任务不调用。
    fn compute_symbols(&mut self, _bridge: &dyn HostBridge) -> Vec<Outbound> {
        self.table.clear();
        vec![Outbound::Results { seq: self.seq, mode: self.mode, items: vec![], more: false, note: None }]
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
        open_calls: std::cell::RefCell<Vec<(String, u32, u32)>>,
        open_editor_calls: std::cell::RefCell<Vec<(String, bool)>>,
        symbols: std::cell::RefCell<Option<Vec<openidea_plugin::SymbolInfo>>>,
        documents: std::cell::RefCell<HashMap<String, openidea_plugin::Document>>,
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
                open_calls: std::cell::RefCell::new(Vec::new()),
                open_editor_calls: std::cell::RefCell::new(Vec::new()),
                symbols: std::cell::RefCell::new(None),
                documents: std::cell::RefCell::new(HashMap::new()),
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
        fn symbols(&self, _query: &str, _limit: u32) -> Result<Vec<openidea_plugin::SymbolInfo>, Error> {
            // 未注入 → NotFound("mock")；注入后原样返回
            self.symbols.borrow().clone().ok_or_else(|| Error::NotFound("mock".into()))
        }
        fn open_editor(&self, path: &str, selection: Option<openidea_plugin::Range>) -> Result<(), Error> {
            // 记录 path 与 selection 是否 Some（open 动作的定位语义测试用）
            self.open_editor_calls.borrow_mut().push((path.to_string(), selection.is_some()));
            Ok(())
        }
        fn document(&self, path: &str) -> Result<openidea_plugin::Document, Error> {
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
        // 四个新模式下发 Mode / Hidden：出站为空（占位骨架期不重算不出站）
        let bridge = FakeBridge::new(TextSearch::default());
        for mode in [Mode::Buffers, Mode::Lines, Mode::Diagnostics, Mode::Symbols] {
            let mut session = extra_session(mode);
            let other = if mode == Mode::Buffers { Mode::Lines } else { Mode::Buffers };
            let out = session.handle(Inbound::Mode { mode: other }, &bridge);
            assert!(out.is_empty(), "mode={mode:?} 切模式不出站，实际 {out:?}");
            let out = session.handle(Inbound::Hidden { on: true }, &bridge);
            assert!(out.is_empty(), "mode={mode:?} hidden 不出站，实际 {out:?}");
            // 切回 grep 仍走原逻辑（空查询 → 空 results）
            let out = session.handle(Inbound::Mode { mode: Mode::Grep }, &bridge);
            assert!(
                matches!(out.as_slice(), [Outbound::Results { .. }]),
                "切回 grep 空查询发空 results，实际 {out:?}"
            );
        }
    }

    #[test]
    fn new_modes_answer_query_with_empty_results() {
        // 四个新模式的 query：占位清表回空 results
        let bridge = FakeBridge::new(TextSearch::default());
        for mode in [Mode::Buffers, Mode::Lines, Mode::Diagnostics, Mode::Symbols] {
            let mut session = extra_session(mode);
            let out = session.handle(Inbound::Query { q: "foo".into(), seq: 7 }, &bridge);
            let Some(Outbound::Results { seq, mode: rmode, items, more, note }) = out.first() else {
                panic!("mode={mode:?} 应回 results，实际 {out:?}");
            };
            assert_eq!((*seq, *rmode, items.len(), *more, note.as_deref()), (7, mode, 0, false, None));
            assert!(session.table.is_empty());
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
}
