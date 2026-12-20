//! `viscum.picker`：Telescope 式搜索弹窗（grep 全文正则 + files 文件名模糊）。
//!
//! 职责切分（设计稿 §3 / §8.1）：全部逻辑（过滤、打分、排序、预览开窗、
//! 协议状态机）在 `session` / `search` / `preview` 等模块；本文件只做
//! 接线——命令建会话并打开弹窗、把页面消息喂给会话、把出站消息发回页面。

pub mod editor;
pub mod history;
pub mod mru;
pub mod preview;
pub mod problems;
pub mod proto;
pub mod search;
pub mod session;
pub mod settings;

use openidea_plugin::views::{View, ViewEvent, Viewport, Views};
use openidea_plugin::{Context, Error, Event, EventKind, Invocation, LogLevel, NotificationLevel, Plugin, Range, host, register_plugin};

use crate::editor::SnapErr;
use proto::{Inbound, Mode, Outbound, Scope};
use session::{HostBridge, Session, SessionExtra, FIND_LIMIT};
use settings::Settings;

/// 弹窗 id（与 plugin.toml 的 `[[contributes.dialogs]]` 一致）。
const DIALOG_ID: &str = "picker";

/// 命令入口的取数需求：[`VimPicker::build_session`] 按它决定建会话前要取样
/// 哪些宿主数据（编辑器快照 / 打开编辑器 / 诊断）。任何取数失败都降级为
/// `SessionExtra.init_error`（仍建会话并打开弹窗，首批只发 Init + Error）。
enum Launch {
    /// 无附加取数（grep / files / symbols）。
    Plain,
    /// 取焦点编辑器快照并预填光标词 / 选区（grep-word；命中词同时开整词）。
    GrepWord,
    /// 列出本窗口打开中的编辑器（buffers 候选）。
    Buffers,
    /// 取焦点编辑器快照但不预填（lines 数据源）。
    Lines,
    /// 取诊断（diagnostics 两入口）。
    Diagnostics {
        /// true：文件入口——只取当前编辑器 path（不调快照、不读文本，没有
        /// `editor.read` 也能用）。
        file: bool,
    },
    /// 取当前文件的文档符号（docsymbols 数据源；只经编辑器 path，
    /// `code.semantics` 由宿主门控）。
    DocSymbols,
}

/// 命令 id → (初始模式, 取数需求)。
/// - 返回：解析结果；未知 id 报 `Error::NotFound`
fn launch_of(id: &str) -> Result<(Mode, Launch), Error> {
    let mapped = match id {
        "grep" => (Mode::Grep, Launch::Plain),
        "files" => (Mode::Files, Launch::Plain),
        "symbols" => (Mode::Symbols, Launch::Plain),
        "grep-word" => (Mode::Grep, Launch::GrepWord),
        "buffers" => (Mode::Buffers, Launch::Buffers),
        "lines" => (Mode::Lines, Launch::Lines),
        "diagnostics" => (Mode::Diagnostics, Launch::Diagnostics { file: false }),
        "diagnostics-file" => (Mode::Diagnostics, Launch::Diagnostics { file: true }),
        "document-symbols" => (Mode::DocSymbols, Launch::DocSymbols),
        other => return Err(Error::NotFound(format!("command {other}"))),
    };
    Ok(mapped)
}

/// 宿主 `Error` 折进 [`SnapErr`]（`Denied` 载荷是能力 id 时单独识别给授权
/// 指引，其余包 `Other`）；host 通道（problems / open_editors）不返回 SnapErr，
/// 统一经这里进入 [`data_error`]。
fn snap_err_of(e: Error) -> SnapErr {
    match e {
        // 能力 id（如 editor.read）→ 授权指引；非能力载荷（如受限项目的
        // "project is not trusted"）包 Other，由 data_error 给专属文案（M1）
        Error::Denied(c) if is_capability_id(&c) => SnapErr::Denied(c),
        other => SnapErr::Other(other),
    }
}

/// true：载荷形如能力 id `^[a-z][a-z0-9.]*$`（如 `editor.read`）；含空格等
/// 的描述文案（如 "project is not trusted"）不算。
/// - `s`: `Error::Denied` 的载荷
fn is_capability_id(s: &str) -> bool {
    let mut chars = s.chars();
    // 首字符必须是小写字母
    if !matches!(chars.next(), Some(c) if c.is_ascii_lowercase()) {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.')
}

/// 取数失败的统一文案映射：未授权给可操作的授权指引，无编辑器给聚焦提示，
/// 受限项目给信任指引，其余原样透传。
/// - `e`: 快照或宿主桥的错误
/// - 返回：可直接展示的中文文案（`SessionExtra.init_error`）
fn data_error(e: SnapErr) -> String {
    match e {
        SnapErr::Denied(c) => format!("需要授权 {c}：Settings › Plugins › Vim Picker"),
        SnapErr::NoEditor => "需要先聚焦一个编辑器".into(),
        SnapErr::Other(e) => match e {
            // 受限项目（未信任）：非能力问题，引导信任项目而非去 Settings
            // 找不存在的权限（M1）
            Error::Denied(_) => "当前项目处于受限模式，信任项目后可用".into(),
            other => format!("获取数据失败：{other}"),
        },
    }
}

/// 插件实例：持有一个可选会话，弹窗 `closed` 时整体丢弃。
#[derive(Default)]
pub struct VimPicker {
    /// 当前弹窗会话（`None`：弹窗未打开或已关闭）。
    session: Option<Session>,
    /// 上一次关闭的会话（resume 命令的恢复源）：closed 时从 `session` 挪入并
    /// 记一次历史；再次 resume 后取走（`None`：无可恢复会话）。
    last_session: Option<Session>,
}

/// 真实宿主桥：全部走 `openidea_plugin::host`（`cargo test` 下即 MockHost）。
/// 项目句柄来自消息事件的调用上下文；项目缺失时各调用返回 NotFound。
/// `Project` 是宿主资源句柄、不实现 `Clone`，故持借用而非 owned。
struct RealHost<'a> {
    /// 当前窗口的项目（`None`：项目已关闭）。
    project: Option<&'a openidea_plugin::Project>,
}

impl RealHost<'_> {
    /// 项目缺失时统一报错。
    fn project(&self) -> Result<&openidea_plugin::Project, Error> {
        self.project.ok_or_else(|| Error::NotFound("project closed".into()))
    }
}

impl HostBridge for RealHost<'_> {
    fn search_text(&self, query: &openidea_plugin::TextQuery, limit: u32) -> Result<openidea_plugin::TextSearch, Error> {
        self.project()?.search_text(query, limit)
    }

    fn read_file(&self, path: &str) -> Result<String, Error> {
        self.project()?.read_file(path)
    }

    fn stat(&self, path: &str) -> Result<openidea_plugin::FileStat, Error> {
        self.project()?.stat(path)
    }

    fn open_location(&self, path: &str, line: u32, column: u32) -> Result<(), Error> {
        host::open_location(path, line, column)
    }

    fn storage_get(&self, key: &str) -> Result<Option<String>, Error> {
        host::storage::get(key)
    }

    fn storage_set(&self, key: &str, value: &str) -> Result<(), Error> {
        host::storage::set(key, value)
    }

    fn open_editors(&self) -> Result<Vec<openidea_plugin::OpenEditor>, Error> {
        // 走全局宿主函数（窗口作用域由调用上下文决定，不需要项目句柄）
        host::open_editors()
    }

    fn problems(&self, path: Option<&str>) -> Result<Vec<openidea_plugin::FileProblems>, Error> {
        host::problems(path)
    }

    fn symbols(&self, query: &str, limit: u32) -> Result<Vec<openidea_plugin::SymbolInfo>, Error> {
        // 走项目句柄：符号索引挂在项目上，无项目报 NotFound
        self.project()?.symbols(query, limit)
    }

    fn open_editor(&self, path: &str, selection: Option<Range>) -> Result<(), Error> {
        host::open_editor(path, selection)
    }

    fn document(&self, path: &str) -> Result<openidea_plugin::Document, Error> {
        self.project()?.document(path)
    }
}

impl VimPicker {
    /// 会话退役（R4/M2）：记录查询历史后挪入 `last_session`（resume 命令的
    /// 恢复源）。closed、弹窗已开时再运行命令、弹窗已开时 resume 三处共用
    /// ——任何替换路径都不得静默丢弃当前会话（设计稿 §4.7 只保留最近一次）。
    /// - `session`: 被替换的旧会话
    /// - `ctx`: 调用上下文（record_history 的 storage 通道不需要项目句柄）
    fn retire(&mut self, mut session: Session, ctx: &Invocation) {
        let project = ctx.project();
        let bridge = RealHost { project: project.as_ref() };
        // storage 通道不需要项目句柄；保存失败静默（历史丢失不影响主流程）
        session.record_history(&bridge);
        self.last_session = Some(session);
    }

    /// 命令入口：无项目报错（resume 除外——会话里已有 root，不要求当前有
    /// 项目）；未知 id 报 NotFound；有项目时按命令的取数需求建会话并打开弹窗。
    /// - `id`: 命令 id（grep / files / symbols / grep-word / buffers / lines /
    ///   diagnostics / diagnostics-file / resume）
    /// - `ctx`: 调用上下文（取当前项目与焦点编辑器）
    /// - 返回：`Ok(None)`（命令不向用户展示文本）或 `Err`
    fn open_picker(&mut self, id: &str, ctx: &Invocation) -> Result<Option<String>, Error> {
        // resume 恢复上次会话（查询 / 结果 / 活动行原样重放）：不要求项目在开，
        // 放在无项目检查与未知 id 判断之前
        if id == "resume" {
            return self.resume_last_session(ctx);
        }
        let (mode, launch) = launch_of(id)?;
        // 无打开的项目：直接报错，不弹窗
        let Some(project) = ctx.project() else {
            return Err("没有打开的项目".into());
        };
        let session = self.build_session(mode, &project, ctx, launch)?;
        // 弹窗是否已开着（closed 事件才置 None）
        let reopened = self.session.is_some();
        if reopened {
            // 弹窗已打开时再次运行命令（设计稿 §8）：先退役当前会话（R4/M2：
            // 记历史、挪入 last_session，不静默丢弃），再 post init + 首批
            // results——宿主对已打开弹窗 reveal 无效果、页面不会重发 ready
            if let Some(old) = self.session.take() {
                self.retire(old, ctx);
            }
            self.post_initial(session, Some(project))?;
        } else {
            self.session = Some(session);
            host::reveal_view(DIALOG_ID)?;
        }
        Ok(None)
    }

    /// resume 命令：恢复上一次关闭的会话。无可恢复会话时发 Info 通知（通知
    /// 失败静默，不影响命令结果）；弹窗仍开时先退役当前会话再直接 post
    /// init + results，否则接管为当前会话并 reveal（页面 ready 后走会话的
    /// resume 路径）。
    /// - `ctx`: 调用上下文（弹窗仍开时 post_initial 需要项目句柄读 storage）
    fn resume_last_session(&mut self, ctx: &Invocation) -> Result<Option<String>, Error> {
        let Some(mut session) = self.last_session.take() else {
            host::notify(NotificationLevel::Info, "Vim Picker", "没有可恢复的会话");
            return Ok(None);
        };
        // 标记 resume：init 将重放上次的查询、结果与活动行（不调宿主不重算）
        session.set_resuming();
        if self.session.is_some() {
            // 弹窗已开：先退役当前会话（R4/M2：不静默丢弃），不 reveal，直接
            // 把 resume 的 init + results post 给页面
            if let Some(current) = self.session.take() {
                self.retire(current, ctx);
            }
            self.post_initial(session, ctx.project())?;
        } else {
            self.session = Some(session);
            host::reveal_view(DIALOG_ID)?;
        }
        Ok(None)
    }

    /// 载入设置、find_files 一次、按取数需求取样附加数据并建会话（命令入口
    /// 与页面 Ready 重连共用）。
    /// - `mode`: 初始模式
    /// - `project`: 当前项目句柄（取根目录、读文件列表、history 的 bridge）
    /// - `inv`: 调用上下文（焦点编辑器快照）
    /// - `launch`: 命令的取数需求（决定 SessionExtra 内容）
    /// - 返回：新会话；find_files / 附加取数的失败都降级为会话内错误文案
    fn build_session(
        &self,
        mode: Mode,
        project: &openidea_plugin::Project,
        inv: &Invocation,
        launch: Launch,
    ) -> Result<session::Session, Error> {
        let settings = Settings::load();
        let root = project.root()?;
        // find_files 只有 grep / files（grep-word 同为 grep 模式）用到索引：
        // 其余模式 Tab 不可达，白名单 / 候选 / 截断标志都用不上——跳过目录
        // 遍历（R5/L1），find_error 也不设（filesTruncated 不渗到这些模式的页脚）
        let (index, find_error) = if matches!(mode, Mode::Grep | Mode::Files) {
            match project.find_files("**/*", FIND_LIMIT) {
                // 成功 → 经纯函数拆出 (allowlist, 候选, 截断标志)
                Ok(files) => (
                    session::build_file_index(&files, &root, &settings.exclude, FIND_LIMIT),
                    None,
                ),
                // 失败 → allowlist=None（grep 退回宿主语义），files 模式发 error
                Err(e) => (
                    session::FileIndex {
                        allowlist: None,
                        candidates: Vec::new(),
                        candidate_abs: Vec::new(),
                        truncated: false,
                    },
                    Some(format!("文件列表获取失败：{e}")),
                ),
            }
        } else {
            // 非 grep / files 入口：空索引（白名单 None、候选空、未截断）
            (
                session::FileIndex {
                    allowlist: None,
                    candidates: Vec::new(),
                    candidate_abs: Vec::new(),
                    truncated: false,
                },
                None,
            )
        };
        let extra = self.sample_extra(mode, project, inv, &root, launch);
        Ok(Session::new(mode, settings, root, index, find_error, extra))
    }

    /// 按 launch 取样 [`SessionExtra`]：历史必取（storage 通道），其余按需取数。
    /// 取数失败统一降级为 `init_error`——会话仍建立、弹窗仍打开，首批只发
    /// Init + Error（`initial_messages` 的修正行为）。
    /// - `mode`: 初始模式（历史分键用）
    /// - `project`: 项目句柄（bridge 的项目；storage 通道不需要它）
    /// - `inv`: 调用上下文（焦点编辑器）
    /// - `root`: 项目根（快照展示路径）
    /// - `launch`: 命令的取数需求
    fn sample_extra(
        &self,
        mode: Mode,
        project: &openidea_plugin::Project,
        inv: &Invocation,
        root: &str,
        launch: Launch,
    ) -> SessionExtra {
        let bridge = RealHost { project: Some(project) };
        // 历史与模式相关：全部入口都下发（页面上/下键召回）
        let mut extra = SessionExtra {
            history: crate::history::load(&bridge, mode),
            ..SessionExtra::default()
        };
        match launch {
            Launch::Plain => {}
            Launch::GrepWord => match crate::editor::snapshot(inv, root) {
                Ok(snap) => {
                    // 非空选区优先：预填选区摘要（不开整词）；单点光标落在词上
                    // → 预填光标词并打开整词（Telescope 光标词语义）；空白 /
                    // 标点上不预填
                    match &snap.selection {
                        Some(text) => extra.prefill = Some(text.clone()),
                        None => {
                            if let Some(word) =
                                snap.caret.and_then(|caret| crate::editor::word_at(&snap.text, caret))
                            {
                                extra.prefill = Some(word);
                                extra.whole_word = true;
                            }
                        }
                    }
                    extra.editor = Some(snap);
                }
                Err(e) => extra.init_error = Some(data_error(e)),
            },
            Launch::Buffers => match bridge.open_editors() {
                // MRU 排序（设计稿 §9.2）：按 editor-focused 事件记录的最近使用
                // 顺序排、当前文件最后；表读不到 / 未授权时退回标签页顺序
                //（load Err 按空表处理，只影响排序，L1）
                Ok(list) => {
                    let mru = crate::mru::load(&bridge).unwrap_or_default();
                    extra.open_editors = crate::mru::sort_editors(list, &mru);
                }
                Err(e) => extra.init_error = Some(data_error(snap_err_of(e))),
            },
            Launch::Lines => match crate::editor::snapshot(inv, root) {
                // 只放快照（lines 数据源），不预填
                Ok(snap) => extra.editor = Some(snap),
                Err(e) => extra.init_error = Some(data_error(e)),
            },
            Launch::Diagnostics { file } => {
                // 文件入口先标记 scope（无焦点编辑器的早退分支也要带上——页面
                // 标题提示「当前文件」，配合聚焦指引不矛盾）
                if file {
                    extra.scope = Scope::File;
                }
                // 文件入口只取当前编辑器 path（不调 snapshot、不读文本——没有
                // editor.read 也能列出当前文件诊断）；无焦点编辑器降级 init_error
                let filter = if file {
                    match inv.editor() {
                        Some(editor) => Some(editor.path()),
                        None => {
                            extra.init_error = Some(data_error(SnapErr::NoEditor));
                            return extra;
                        }
                    }
                } else {
                    None
                };
                // file 入口宿主已按文件过滤（problems(Some(path))），flatten 仍传 None
                match bridge.problems(filter.as_deref()) {
                    Ok(list) => extra.problems = crate::problems::flatten(list, None),
                    Err(e) => extra.init_error = Some(data_error(snap_err_of(e))),
                }
            }
            Launch::DocSymbols => {
                // 数据源只经编辑器 path（无需 editor.read）；无焦点编辑器降级
                // init_error（与 diagnostics 文件入口同款）
                let Some(editor) = inv.editor() else {
                    extra.init_error = Some(data_error(SnapErr::NoEditor));
                    return extra;
                };
                match project.lsp_document_symbols(&editor.path()) {
                    // 大纲顺序 = 行号升序（宿主乱序时在此排；同行保持宿主序）
                    Ok(mut list) => {
                        list.sort_by_key(|s| s.location.range.start.line);
                        extra.doc_symbols = list;
                    }
                    Err(e) => extra.init_error = Some(data_error(snap_err_of(e))),
                }
            }
        }
        extra
    }

    /// 把新会话的 init + 首批 results post 给页面（init / 首批 results 由
    /// [`Session::initial_messages`] 产生），并接管为当前会话。弹窗已开时
    /// 再运行命令与页面 Ready 重连（N2）两条路径共用。
    /// - `session`: 新建的会话
    /// - `project`: 项目句柄（initial_messages 里读 storage 的分栏比例）
    fn post_initial(
        &mut self,
        mut session: session::Session,
        project: Option<openidea_plugin::Project>,
    ) -> Result<(), Error> {
        // owned 句柄只被借用（bridge 存活期内），结束后照常接管会话
        let bridge = RealHost { project: project.as_ref() };
        for out in session.initial_messages(&bridge) {
            host::post_view_message(DIALOG_ID, &Outbound::encode(&out))?;
        }
        self.session = Some(session);
        Ok(())
    }

    /// 无会话时收到 Ready 的重建路径（N2）：缺省 mode 视为 Grep；无项目报错
    /// （与命令入口一致）。不 reveal——弹窗本来就开着。
    /// - `mode`: ready 携带的期望模式
    /// - `ctx`: 调用上下文（取当前项目与焦点编辑器）
    fn rebuild_from_ready(&mut self, mode: Option<Mode>, ctx: &Invocation) -> Result<(), Error> {
        let Some(project) = ctx.project() else {
            return Err("没有打开的项目".into());
        };
        let mode = mode.unwrap_or(Mode::Grep);
        // 重连后无法区分是否文件入口：diagnostics 退化为工作区入口（重连
        // 场景可接受，见派发方案）
        let launch = match mode {
            Mode::Grep | Mode::Files | Mode::Symbols => Launch::Plain,
            Mode::Buffers => Launch::Buffers,
            Mode::Lines => Launch::Lines,
            Mode::Diagnostics => Launch::Diagnostics { file: false },
            Mode::DocSymbols => Launch::DocSymbols,
        };
        let session = self.build_session(mode, &project, ctx, launch)?;
        self.post_initial(session, Some(project))
    }
}

impl Plugin for VimPicker {
    fn run_command(&mut self, id: &str, ctx: &Invocation, _arg: Option<&str>) -> Result<Option<String>, Error> {
        self.open_picker(id, ctx)
    }

    /// 激活：订阅编辑器焦点切换（buffers MRU 的数据来源，设计稿 §9.2）。
    /// `events` 是可选权限：未授权时订阅失败静默——MRU 表不会更新，buffers
    /// 退回标签页顺序，不因可选权限而挂掉插件激活。
    fn activate(&mut self, _ctx: &Context) -> Result<(), Error> {
        let _ = host::subscribe(EventKind::EditorFocused);
        Ok(())
    }

    /// 宿主事件批：只关心编辑器焦点切换——把聚焦文件的绝对路径记进 MRU 表
    /// （storage 持久化，实例被回收后可重建）。整批一次读、有变化一次写
    /// （L2）；读失败整批不写（L1）。写失败 / 无变化都静默。
    fn handle_events(&mut self, events: &[Event], ctx: &Invocation) {
        // 先收集本批的焦点路径（None / 其他事件跳过），再交给 mru::record_batch
        let paths: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                Event::EditorFocused(Some(path)) => Some(path.as_str()),
                _ => None,
            })
            .collect();
        if paths.is_empty() {
            return;
        }
        // owned 句柄只被借用（bridge 存活期内）；storage 通道不需要项目句柄
        let project = ctx.project();
        let bridge = RealHost { project: project.as_ref() };
        crate::mru::record_batch(&bridge, &paths);
    }
}

impl Views for VimPicker {
    /// web 弹窗不走 render（页面内容来自包内 web/picker.html）。
    fn render(&mut self, view: &str, _viewport: Option<Viewport>, _ctx: &Invocation) -> Result<View, Error> {
        Err(Error::NotFound(format!("view {view}")))
    }

    /// 弹窗事件分发：`closed` 丢弃会话；页面文本解析为协议消息喂给会话，
    /// 出站消息逐条 post 回页面。无会话时收到 Ready（页面看门狗重连，N2）
    /// 按 `ready.mode` 重建会话（不 reveal）；diag 消息（N3）只写日志。
    fn handle(&mut self, view: &str, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        if view != DIALOG_ID {
            return Err(Error::NotFound(format!("view {view}")));
        }
        // 弹窗关闭（Esc / 点外部 / dialog.close()）：会话退役（R4/M2——记一次
        // 历史后暂存为 last_session，与重入 / resume 共用 retire），当前会话清空
        if event.closed() {
            if let Some(session) = self.session.take() {
                self.retire(session, ctx);
            }
            return Ok(());
        }
        let ViewEvent::Message(text) = event else {
            // 弹窗只有 Message 与 closed 两类事件，其余忽略
            return Ok(());
        };
        let Some(msg) = Inbound::decode(&text) else {
            // 非 JSON / 未知 t：忽略
            return Ok(());
        };
        // 页面诊断快照（N3）：只写 Info 日志便于从 IDE 日志定位主题/字体问题，
        // 不回消息、不动会话（无会话也照收）
        if let Inbound::Diag(value) = &msg {
            host::log(LogLevel::Info, &format!("picker diag: {value}"));
            return Ok(());
        }
        let Some(session) = self.session.as_mut() else {
            // 无会话收到 Ready：插件实例崩溃重启后页面看门狗重连（N2）——
            // 按 ready.mode 走与命令相同的建会话路径（弹窗本来就开着，不
            // reveal），再按常规回 init + 首批 results。其余消息是弹窗已
            // 关闭后的迟到消息：忽略
            if let Inbound::Ready { mode } = msg {
                return self.rebuild_from_ready(mode, ctx);
            }
            return Ok(());
        };
        let project = ctx.project();
        let bridge = RealHost { project: project.as_ref() };
        for out in session.handle(msg, &bridge) {
            host::post_view_message(DIALOG_ID, &Outbound::encode(&out))?;
        }
        Ok(())
    }
}

register_plugin!(VimPicker, views);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snap_err_of_keeps_capability_denials_and_wraps_rest() {
        // 能力 id 的 Denied → Denied（授权指引）；非能力载荷（受限项目）与其余
        // 错误 → Other（M1）
        assert!(
            matches!(snap_err_of(Error::Denied("editor.read".into())), SnapErr::Denied(c) if c == "editor.read"),
            "能力 id 载荷应进 Denied"
        );
        assert!(
            matches!(snap_err_of(Error::Denied("code.semantics".into())), SnapErr::Denied(c) if c == "code.semantics"),
            "能力 id 载荷应进 Denied"
        );
        assert!(
            matches!(snap_err_of(Error::Denied("project is not trusted".into())), SnapErr::Other(Error::Denied(_))),
            "含空格的载荷不是能力 id"
        );
        assert!(matches!(snap_err_of(Error::Cancelled), SnapErr::Other(Error::Cancelled)));
        assert!(matches!(snap_err_of(Error::NotFound("x".into())), SnapErr::Other(Error::NotFound(_))));
        assert!(matches!(snap_err_of(Error::Invalid("x".into())), SnapErr::Other(Error::Invalid(_))));
    }

    #[test]
    fn is_capability_id_follows_host_pattern() {
        // `^[a-z][a-z0-9.]*$`：能力 id 形态逐位核对
        assert!(is_capability_id("editor.read"));
        assert!(is_capability_id("code.semantics"));
        assert!(is_capability_id("a"));
        assert!(is_capability_id("v2.read"));
        assert!(!is_capability_id("project is not trusted"), "含空格");
        assert!(!is_capability_id(""), "空串");
        assert!(!is_capability_id("1abc"), "数字开头");
        assert!(!is_capability_id("Editor.read"), "大写开头");
        assert!(!is_capability_id("read-me"), "连字符不在字符集内");
    }

    #[test]
    fn data_error_maps_each_class() {
        // 四类文案：授权指引 / 聚焦提示 / 受限模式（M1）/ 其余透传
        assert_eq!(
            data_error(SnapErr::Denied("editor.read".into())),
            "需要授权 editor.read：Settings › Plugins › Vim Picker"
        );
        assert_eq!(data_error(SnapErr::NoEditor), "需要先聚焦一个编辑器");
        assert_eq!(data_error(SnapErr::Other(Error::Denied("project is not trusted".into()))), "当前项目处于受限模式，信任项目后可用");
        // lsp_document_symbols 的 Cancelled / Invalid / NotFound → 获取数据失败
        assert_eq!(data_error(SnapErr::Other(Error::Cancelled)), "获取数据失败：cancelled");
        assert_eq!(data_error(SnapErr::Other(Error::Invalid("bad path".into()))), "获取数据失败：invalid: bad path");
        assert_eq!(data_error(SnapErr::Other(Error::NotFound("no lsp".into()))), "获取数据失败：not found: no lsp");
    }
}
