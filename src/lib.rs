//! `viscum.picker`：Telescope 式搜索弹窗（grep 全文正则 + files 文件名模糊）。
//!
//! Task 1 骨架：命令只做「无项目报错 + 打开弹窗」，搜索、协议与预览在
//! Task 2（`session` / `search` / `preview` 等模块）补齐。

use openidea_plugin::{Error, Invocation, Plugin, host, register_plugin};

/// 弹窗 id（与 plugin.toml 的 `[[contributes.dialogs]]` 一致）。
const DIALOG_ID: &str = "picker";

pub struct VimPicker;

impl Default for VimPicker {
    fn default() -> Self {
        Self
    }
}

impl VimPicker {
    /// 命令入口（grep / files）：无项目报错；有项目时打开弹窗。
    ///
    /// - `id`: 命令 id，`grep` 或 `files`
    /// - `ctx`: 调用上下文（取当前项目）
    /// - 返回：`Ok(None)`（命令不向用户展示文本）或 `Err`（无项目）
    fn open_picker(&mut self, id: &str, ctx: &Invocation) -> Result<Option<String>, Error> {
        // 命令本身区分 grep / files；骨架阶段先只校验命令名
        match id {
            "grep" | "files" => {}
            other => return Err(Error::NotFound(format!("command {other}"))),
        }
        // 无打开的项目：直接报错，不弹窗
        if ctx.project().is_none() {
            return Err("没有打开的项目".into());
        }
        host::reveal_view(DIALOG_ID)?;
        Ok(None)
    }
}

impl Plugin for VimPicker {
    fn run_command(&mut self, id: &str, ctx: &Invocation, _arg: Option<&str>) -> Result<Option<String>, Error> {
        self.open_picker(id, ctx)
    }
}

register_plugin!(VimPicker);

#[cfg(test)]
mod tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    #[test]
    fn unknown_command_is_not_found() {
        let _mock = MockHost::install();
        let mut plugin = VimPicker;
        assert!(matches!(
            plugin.run_command("no-such", &_mock.invocation(), None),
            Err(Error::NotFound(_))
        ));
    }
}
