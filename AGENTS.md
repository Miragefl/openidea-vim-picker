# openidea-vim-picker

OpenIDEA 插件：Telescope 式搜索弹窗——grep（全文正则）与 files（文件名模糊）双模式，左列表右预览；入口是 `~/.ideavimrc` 里的 leader 映射（编辑器聚焦时生效）。

- 插件 id：`viscum.picker`
- 架构：Rust WASM 插件（wasm32-wasip2，OpenIDEA plugin API）；全部逻辑（过滤、打分、排序、预览开窗、协议状态机）在 Rust，`web/picker.html` 只做 DOM 渲染与按键转消息
- 目标 IDE：OpenIDEA ≥ 0.1.61（plugin API 1.24，popup 需 1.21）；Rust SDK 固定 tag `v0.1.61`
- 仓库：https://github.com/Miragefl/openidea-vim-picker（默认分支 `main`）

## 知识库归属

- 业务项目：openidea-vim-picker（OpenIDEA Telescope 式搜索弹窗插件）
- 知识库位置：`~/Obsidian/10-Projects/openidea-vim-picker/<分支尾段>/`
- 分支映射：feature/vim-picker → vim-picker
- 分支映射：main → vim-picker（main 即本需求；新需求从 main 开分支）
- 分支映射：feature/telescope-port → telescope-port

## 开发约束

- 源码/测试/构建配置的改动派发给 `coder` 子代理；设计、计划、评审由主会话负责
- skill 产物（计划、设计、评审、测试日志）一律进知识库需求目录，代码仓库内不留
- 提交前另起 glm-5.4 会话审 diff
