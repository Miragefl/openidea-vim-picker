//! `viscum.picker`：Telescope 式搜索弹窗（grep 全文正则 + files 文件名模糊）。
//!
//! 职责切分（设计稿 §3 / §8.1）：全部逻辑（过滤、打分、排序、预览开窗、
//! 协议状态机）在 `session` / `search` / `preview` 等模块；本文件只做
//! 接线——命令建会话并打开弹窗、把页面消息喂给会话、把出站消息发回页面。

pub mod editor;
pub mod history;
pub mod preview;
pub mod problems;
pub mod proto;
pub mod search;
pub mod session;
pub mod settings;

use openidea_plugin::views::{View, ViewEvent, Viewport, Views};
use openidea_plugin::{Error, Invocation, LogLevel, NotificationLevel, Plugin, Range, host, register_plugin};

use proto::{Inbound, Mode, Outbound};
use session::{HostBridge, Session, SessionExtra, FIND_LIMIT};
use settings::Settings;

/// 弹窗 id（与 plugin.toml 的 `[[contributes.dialogs]]` 一致）。
const DIALOG_ID: &str = "picker";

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
struct RealHost {
    /// 当前窗口的项目（`None`：项目已关闭）。
    project: Option<openidea_plugin::Project>,
}

impl RealHost {
    /// 项目缺失时统一报错。
    fn project(&self) -> Result<&openidea_plugin::Project, Error> {
        self.project.as_ref().ok_or_else(|| Error::NotFound("project closed".into()))
    }
}

impl HostBridge for RealHost {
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
    /// 命令入口（grep / files / resume）：无项目报错（resume 除外——会话里
    /// 已有 root，不要求当前有项目）；有项目时载入设置、取文件列表、建会话
    /// 并打开弹窗。
    /// - `id`: 命令 id，`grep` / `files` / `resume`
    /// - `ctx`: 调用上下文（取当前项目）
    /// - 返回：`Ok(None)`（命令不向用户展示文本）或 `Err`
    fn open_picker(&mut self, id: &str, ctx: &Invocation) -> Result<Option<String>, Error> {
        // resume 恢复上次会话（查询 / 结果 / 活动行原样重放）：不要求项目在开，
        // 放在无项目检查之前
        if id == "resume" {
            return self.resume_last_session(ctx);
        }
        let mode = match id {
            "grep" => Mode::Grep,
            "files" => Mode::Files,
            other => return Err(Error::NotFound(format!("command {other}"))),
        };
        // 无打开的项目：直接报错，不弹窗
        let Some(project) = ctx.project() else {
            return Err("没有打开的项目".into());
        };
        let session = self.build_session(mode, &project)?;
        // 弹窗是否已开着（closed 事件才置 None）
        let reopened = self.session.is_some();
        if reopened {
            // 弹窗已打开时再次运行命令（设计稿 §8）：宿主对已打开弹窗 reveal
            // 无效果、页面不会重发 ready —— 直接把 init + 首批 results post 给页面
            self.post_initial(session, Some(project))?;
        } else {
            self.session = Some(session);
            host::reveal_view(DIALOG_ID)?;
        }
        Ok(None)
    }

    /// resume 命令：恢复上一次关闭的会话。无可恢复会话时发 Info 通知（通知
    /// 失败静默，不影响命令结果）；弹窗仍开时直接 post init + results，否则
    /// 接管为当前会话并 reveal（页面 ready 后走会话的 resume 路径）。
    /// - `ctx`: 调用上下文（弹窗仍开时 post_initial 需要项目句柄读 storage）
    fn resume_last_session(&mut self, ctx: &Invocation) -> Result<Option<String>, Error> {
        let Some(mut session) = self.last_session.take() else {
            host::notify(NotificationLevel::Info, "Vim Picker", "没有可恢复的会话");
            return Ok(None);
        };
        // 标记 resume：init 将重放上次的查询、结果与活动行（不调宿主不重算）
        session.set_resuming();
        if self.session.is_some() {
            // 弹窗已开：不 reveal，直接把 resume 的 init + results post 给页面
            self.post_initial(session, ctx.project())?;
        } else {
            self.session = Some(session);
            host::reveal_view(DIALOG_ID)?;
        }
        Ok(None)
    }

    /// 载入设置、find_files 一次并建会话（命令入口与页面 Ready 重连共用）。
    /// - `mode`: 初始模式
    /// - `project`: 当前项目句柄（取根目录、读文件列表）
    /// - 返回：新会话；无项目 / find_files 的索引产物见 [`session::build_file_index`]
    fn build_session(&self, mode: Mode, project: &openidea_plugin::Project) -> Result<session::Session, Error> {
        let settings = Settings::load();
        let root = project.root()?;
        // find_files 一次：成功 → 经纯函数拆出 (allowlist, 候选, 截断标志)；
        // 失败 → allowlist=None（grep 退回宿主语义），files 模式发 error
        let (index, find_error) = match project.find_files("**/*", FIND_LIMIT) {
            Ok(files) => {
                (session::build_file_index(&files, &root, &settings.exclude, FIND_LIMIT), None)
            }
            Err(e) => (
                session::FileIndex {
                    allowlist: None,
                    candidates: Vec::new(),
                    candidate_abs: Vec::new(),
                    truncated: false,
                },
                Some(format!("文件列表获取失败：{e}")),
            ),
        };
        Ok(Session::new(mode, settings, root, index, find_error, SessionExtra::default()))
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
        let bridge = RealHost { project };
        for out in session.initial_messages(&bridge) {
            host::post_view_message(DIALOG_ID, &Outbound::encode(&out))?;
        }
        self.session = Some(session);
        Ok(())
    }

    /// 无会话时收到 Ready 的重建路径（N2）：缺省 mode 视为 Grep；无项目报错
    /// （与命令入口一致）。不 reveal——弹窗本来就开着。
    /// - `mode`: ready 携带的期望模式
    /// - `ctx`: 调用上下文（取当前项目）
    fn rebuild_from_ready(&mut self, mode: Option<Mode>, ctx: &Invocation) -> Result<(), Error> {
        let Some(project) = ctx.project() else {
            return Err("没有打开的项目".into());
        };
        let session = self.build_session(mode.unwrap_or(Mode::Grep), &project)?;
        self.post_initial(session, Some(project))
    }
}

impl Plugin for VimPicker {
    fn run_command(&mut self, id: &str, ctx: &Invocation, _arg: Option<&str>) -> Result<Option<String>, Error> {
        self.open_picker(id, ctx)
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
        // 弹窗关闭（Esc / 点外部 / dialog.close()）：会话记一次历史后暂存为
        // last_session（resume 命令的恢复源），当前会话清空
        if event.closed() {
            if let Some(mut session) = self.session.take() {
                let bridge = RealHost { project: ctx.project() };
                // storage 通道不需要项目句柄；保存失败静默（历史丢失不影响主流程）
                session.record_history(&bridge);
                self.last_session = Some(session);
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
        let bridge = RealHost { project: ctx.project() };
        for out in session.handle(msg, &bridge) {
            host::post_view_message(DIALOG_ID, &Outbound::encode(&out))?;
        }
        Ok(())
    }
}

register_plugin!(VimPicker, views);
