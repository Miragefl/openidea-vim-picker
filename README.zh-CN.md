# openidea-vim-picker

[OpenIDEA](https://github.com/l0ng-ai/openidea) 的 [Telescope](https://github.com/nvim-telescope/telescope.nvim) 式搜索弹窗：边输入边跑的项目全文正则搜索（grep）和文件名模糊查找（files），左边结果列表、右边文件预览，用 Vim 的 leader 映射唤起。

[English](README.md)

## 效果

- `<leader>/` —— **grep**：项目全文正则搜索（smart case），边输入边出结果；右侧显示文件内容，匹配行居中、全部匹配高亮。
- `<leader><leader>` —— **files**：文件名模糊查找，打分算法与 helix / Telescope 的 fzf-native 同款，命中的字符高亮；预览从文件头显示。
- `Enter` 在编辑器里打开并定位到匹配列，弹窗关闭；`Esc` 或点击弹窗外部关闭。
- 遵守 `.gitignore`；隐藏文件默认不显示，`Ctrl+g` 切换；`filesExclude` 设置可加自己的排除规则。
- 全部逻辑跑在插件的 WASM 里，搜索用 OpenIDEA 内置能力——不需要 `rg` / `fzf` 等外部程序。

## 环境要求

- OpenIDEA ≥ 0.1.61（plugin API 1.24；弹窗需要 API 1.21），并开启内置 Vim 模式。
- Rust stable + `wasm32-wasip2` 目标，以及 `openidea-plugin` CLI：
  `cargo install --locked --git https://github.com/l0ng-ai/openidea --tag v0.1.61 ide-host --bin openidea-plugin`

## 安装

### 从 GitHub Release 安装

1. 在 [Releases](https://github.com/Miragefl/openidea-vim-picker/releases) 下载 `viscum.picker-<版本>.oiplugin`。
2. OpenIDEA → **Settings › Plugins → Install Plugin from Package File…** → 选那个 `.oiplugin` → 接受。包未签名，安装页会提示。
3. 授权两项低风险权限（`project.read`、`storage`）→ **Reload**，然后加下面的映射。

### 从源码安装

```sh
git clone https://github.com/Miragefl/openidea-vim-picker
cd openidea-vim-picker
cargo test                # 可选：75 个用例，跑在 SDK 的 mock host 上
openidea-plugin build     # → dist/plugin.wasm
openidea-plugin link      # 把这个目录加载进 IDE
```

在 OpenIDEA：**Settings › Plugins** → 启用 *Vim Picker* → 授权两项低风险权限（`project.read`、`storage`）→ **Reload**。

把映射加到 `~/.openideavimrc`（或 `~/.ideavimrc`）：

```vim
let mapleader = " "                                            " 与 LazyVim 一致
nnoremap <leader><leader> <Action>(plugin.viscum.picker.files)   " 找文件
nnoremap <leader>/        <Action>(plugin.viscum.picker.grep)    " 全文搜索
```

`:source ~/.openideavimrc` 或重启。映射在编辑器聚焦时生效；焦点在别处时用 Find Action 搜 *Vim Picker: Grep* / *Vim Picker: Files*。

## 弹窗内键位

| 键 | 动作 |
|---|---|
| `Ctrl+j` / `Ctrl+k`、`↑` / `↓` | 在结果列表里移动 |
| `Ctrl+n` / `Ctrl+p`、`Ctrl+d` / `Ctrl+u` | 预览区下 / 上滚半屏 |
| `Enter` | 在当前编辑器打开匹配位置并关闭 |
| `Esc` | 关闭 |
| `Tab` / `Shift+Tab` | 切换 grep ⇄ files（保留输入） |
| `Ctrl+g` | 显示 / 隐藏隐藏文件 |

弹窗打开后第一个按键直接进输入框，不用先点一下。

## 设置（Settings › Plugins › Vim Picker）

| 键 | 默认 | 含义 |
|---|---|---|
| `showHidden` | `false` | 弹窗打开时是否包含隐藏文件 |
| `caseMode` | `smart` | grep 大小写策略：`smart` / `sensitive` / `insensitive` |
| `maxResults` | `200` | 每次查询的结果条数（50–2000） |
| `filesExclude` | `[]` | 两种模式都额外排除的项目相对路径 glob |

左右分栏比例会记住。

## 已知限制

- 不支持分栏 / 新标签页打开（宿主 API 只能在当前编辑器打开）；没有 quickfix 与多选。
- 配色跟随 OpenIDEA 的 **UI 主题**；编辑器配色方案（Editor Color Scheme）没有暴露给插件页，预览也没有语法高亮。
- grep 的延迟取决于 OpenIDEA 自带搜索在你项目上的耗时；查询有防抖，不会排队堆积。
- leader 映射只在编辑器聚焦时生效。
- 只搜项目内文件——项目外、已打开 / 最近文件都不搜。

## 开发

```
plugin.toml               清单：命令、popup 弹窗、权限、设置 schema
src/lib.rs                Plugin + Views：命令打开弹窗，页面消息 → 会话
src/session.rs            会话状态机（query / mode / hidden / cursor / open）
src/search.rs             正则编译（smart case）、grep 过滤、nucleo 模糊打分
src/preview.rs            预览开窗、高亮、LRU 缓存
src/proto.rs              页面 ↔ 插件的 JSON 协议
web/picker.{html,css,js}  弹窗页：DOM 渲染、键位、分隔条、看门狗
tests/                    基于 SDK MockHost 的集成测试
```

```sh
cargo test && cargo clippy --all-targets
openidea-plugin build && openidea-plugin check
```

## 致谢

- 交互与键位习惯来自 [telescope.nvim](https://github.com/nvim-telescope/telescope.nvim)、[LazyVim](https://github.com/LazyVim/LazyVim) 与 [fzf-lua](https://github.com/ibhagwan/fzf-lua)。
- 模糊打分用 [nucleo-matcher](https://github.com/helix-editor/nucleo)。
- [OpenIDEA](https://github.com/l0ng-ai/openidea) 插件 SDK。

## License

MIT © Miragefl
