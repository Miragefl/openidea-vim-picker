//! `viscum.picker`：Telescope 式搜索弹窗（grep 全文正则 + files 文件名模糊）。
//!
//! 职责切分（设计稿 §3 / §8.1）：全部逻辑（过滤、打分、排序、预览开窗、
//! 协议状态机）在 `session` / `search` / `preview` 等模块；本文件只做
//! 接线——命令建会话并打开弹窗、把页面消息喂给会话、把出站消息发回页面。

pub mod preview;
pub mod proto;
pub mod search;
pub mod session;
pub mod settings;

use openidea_plugin::views::{View, ViewEvent, Viewport, Views};
use openidea_plugin::{Error, Invocation, Plugin, host, register_plugin};

use proto::{Inbound, Mode, Outbound};
use session::{HostBridge, Session, FIND_LIMIT};
use settings::Settings;

/// 弹窗 id（与 plugin.toml 的 `[[contributes.dialogs]]` 一致）。
const DIALOG_ID: &str = "picker";

/// 插件实例：持有一个可选会话，弹窗 `closed` 时整体丢弃。
#[derive(Default)]
pub struct VimPicker {
    /// 当前弹窗会话（`None`：弹窗未打开或已关闭）。
    session: Option<Session>,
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
}

impl VimPicker {
    /// 命令入口（grep / files）：无项目报错；有项目时载入设置、取文件列表、
    /// 建会话并打开弹窗。
    /// - `id`: 命令 id，`grep` 或 `files`
    /// - `ctx`: 调用上下文（取当前项目）
    /// - 返回：`Ok(None)`（命令不向用户展示文本）或 `Err`
    fn open_picker(&mut self, id: &str, ctx: &Invocation) -> Result<Option<String>, Error> {
        let mode = match id {
            "grep" => Mode::Grep,
            "files" => Mode::Files,
            other => return Err(Error::NotFound(format!("command {other}"))),
        };
        // 无打开的项目：直接报错，不弹窗
        let Some(project) = ctx.project() else {
            return Err("没有打开的项目".into());
        };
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
        // 弹窗是否已开着（closed 事件才置 None）
        let reopened = self.session.is_some();
        let session = Session::new(mode, settings, root, index, find_error);
        if reopened {
            // 弹窗已打开时再次运行命令（设计稿 §8）：宿主对已打开弹窗 reveal
            // 无效果、页面不会重发 ready —— 直接用本次调用的项目句柄把
            // init + 首批 results post 给页面
            let bridge = RealHost { project: Some(project) };
            let mut session = session;
            for out in session.initial_messages(&bridge) {
                host::post_view_message(DIALOG_ID, &Outbound::encode(&out))?;
            }
            self.session = Some(session);
        } else {
            self.session = Some(session);
            host::reveal_view(DIALOG_ID)?;
        }
        Ok(None)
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
    /// 出站消息逐条 post 回页面。
    fn handle(&mut self, view: &str, event: ViewEvent, ctx: &Invocation) -> Result<(), Error> {
        if view != DIALOG_ID {
            return Err(Error::NotFound(format!("view {view}")));
        }
        // 弹窗关闭（Esc / 点外部 / dialog.close()）：整个会话作废
        if event.closed() {
            self.session = None;
            return Ok(());
        }
        let ViewEvent::Message(text) = event else {
            // 弹窗只有 Message 与 closed 两类事件，其余忽略
            return Ok(());
        };
        let Some(session) = self.session.as_mut() else {
            // 没有会话（弹窗已关闭后迟到的消息）：忽略
            return Ok(());
        };
        let Some(msg) = Inbound::decode(&text) else {
            // 非 JSON / 未知 t：忽略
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
