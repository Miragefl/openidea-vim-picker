# openidea-vim-picker

A [Telescope](https://github.com/nvim-telescope/telescope.nvim)-style search popup for [OpenIDEA](https://github.com/l0ng-ai/openidea): project-wide regex grep, fuzzy file finding, open editors (buffers), current-file lines (lines), diagnostics, workspace symbols (symbols) and current-file document symbols, results on the left and a live preview on the right, opened from your Vim leader mappings.

[中文说明](README.zh-CN.md)

## What it does

- `<leader>/` — **grep**: live regex search across the project (smart case) while you type; the right pane shows the file with the match line centred and every match highlighted.
- `<leader><leader>` — **files**: fuzzy file-name search with the same matcher helix and Telescope's fzf-native use, matched characters highlighted; the preview shows the file from the top.
- `Enter` opens the match in the editor at the match column and closes the popup; `Esc` or a click outside closes it.
- Honours `.gitignore`; hidden files are hidden by default and toggled with `Ctrl+g`; a `filesExclude` setting adds your own globs.
- Everything runs inside the plugin's WASM on top of OpenIDEA's built-in search — no `rg` / `fzf` binaries needed.
- `<leader>,` — **buffers**: your open editors ordered by most recent use (recently focused files first, the current file last); unsaved ones are marked `●`, the active one is marked "current"; the preview uses the editor's live content; `Enter` switches to it without moving the cursor.
- `<leader>sw` — **cursor word / selection grep**: in normal mode it takes the word under the cursor and matches whole words (the footer shows "whole word"); in visual mode it prefills the selected text and searches it with the grep rules (as a regex when meta-characters are present); the prefilled query stays editable.
- `<leader>sb` — **lines**: fuzzy search over the lines of the current file; `Enter` jumps to the first match column on that line.
- `<leader>ss` — **document symbols**: the classes / functions / methods of the current file (the language server outline); an empty query lists them all and typing filters by name, each row shows its line number; `Enter` jumps to the definition.
- `<leader>sd` / `<leader>sD` — **diagnostics**: workspace / current-file Problems, sorted by error > warning > info > hint, then by path and line.
- `<leader>sS` — **symbols**: fuzzy search over the workspace symbols from the host's index.
- `<leader>sR` — **resume**: reopens the popup you just closed exactly as it was (mode, query, results, active row).

## Requirements

- OpenIDEA ≥ 0.1.61 (plugin API 1.24; the popup needs API 1.21) with the built-in Vim mode enabled.
- Rust stable with the `wasm32-wasip2` target and the `openidea-plugin` CLI:
  `cargo install --locked --git https://github.com/l0ng-ai/openidea --tag v0.1.61 ide-host --bin openidea-plugin`

## Install

### From a GitHub release

1. Download `viscum.picker-<version>.oiplugin` from [Releases](https://github.com/Miragefl/openidea-vim-picker/releases).
2. OpenIDEA → **Settings › Plugins → Install Plugin from Package File…** → pick the `.oiplugin` → accept. The package is unsigned, so the install page says so.
3. Grant the required `project.read` and `storage` capabilities plus the optional `editor.read`, `code.semantics` and `events` (declining the optional ones keeps grep, files and current-file diagnostics working; buffers, lines and cursor-word grep will ask for `editor.read`, document symbols ask for `code.semantics`, and `events` records the most-recently-used order for buffers) → **Reload**, then add the mappings below. Upgrading from 0.1.0 to 0.2.0, the IDE asks about the three new optional capabilities one by one.

### From source

```sh
git clone https://github.com/Miragefl/openidea-vim-picker
cd openidea-vim-picker
cargo test                # optional: 197 tests against the SDK's mock host
openidea-plugin build     # → dist/plugin.wasm
openidea-plugin link      # load this folder in the IDE
```

In OpenIDEA: **Settings › Plugins** → enable *Vim Picker* → grant the required `project.read` and `storage` capabilities plus the optional `editor.read`, `code.semantics` and `events` → **Reload**.

Add the mappings to `~/.openideavimrc` (or `~/.ideavimrc`):

```vim
let mapleader = " "                                                " same as LazyVim
nnoremap <leader><leader> <Action>(plugin.viscum.picker.files)      " find files
nnoremap <leader>/        <Action>(plugin.viscum.picker.grep)       " live grep
nnoremap <leader>,        <Action>(plugin.viscum.picker.buffers)    " open editors
nnoremap <leader>sw       <Action>(plugin.viscum.picker.grep-word)  " grep cursor word (whole word)
xnoremap <leader>sw       <Action>(plugin.viscum.picker.grep-word)  " grep selection
nnoremap <leader>sb       <Action>(plugin.viscum.picker.lines)      " current file lines
nnoremap <leader>ss       <Action>(plugin.viscum.picker.document-symbols) " document symbols
nnoremap <leader>sd       <Action>(plugin.viscum.picker.diagnostics)     " workspace diagnostics
nnoremap <leader>sD       <Action>(plugin.viscum.picker.diagnostics-file) " current-file diagnostics
nnoremap <leader>sS       <Action>(plugin.viscum.picker.symbols)    " workspace symbols
nnoremap <leader>sR       <Action>(plugin.viscum.picker.resume)     " resume last popup
```

`:source ~/.openideavimrc` or restart. The mappings fire while an editor has focus; from anywhere else use Find Action → *Vim Picker: Grep* / *Files* / *Grep Word* / *Buffers* / *Buffer Lines* / *Document Symbols* / *Diagnostics* / *Buffer Diagnostics* / *Symbols* / *Resume*.

## Keys (inside the popup)

| Key | Action |
|---|---|
| `Ctrl+j` / `Ctrl+k`, `↑` / `↓` | move in the result list (wraps at both ends) |
| `Ctrl+d` / `Ctrl+u` / `Ctrl+n` / `Ctrl+p` / `Ctrl+f` / `Ctrl+b` | scroll the preview down / up half a screen |
| `Ctrl+↑` / `Ctrl+↓` | query history: older / newer (kept per mode, up to 50 entries, survives a restart) |
| `Enter` | open the active row and close (buffers switches to that editor) |
| `Esc` | Close (closes the help overlay first when it is open) |
| `Tab` / `Shift+Tab` | switch grep ⇄ files (keeps the query; these two modes only) |
| `Ctrl+g` | show / hide hidden (dot) files (grep / files only) |
| `Ctrl+/` | key help overlay (includes the leader entry keys for each mode) |
| click / double-click a result row | select / open |

The first keystroke after the popup opens goes to the query field — no click needed.

## Settings (Settings › Plugins › Vim Picker)

| Key | Default | Meaning |
|---|---|---|
| `showHidden` | `false` | include dot-files when the popup opens |
| `caseMode` | `smart` | grep case handling: `smart` / `sensitive` / `insensitive` |
| `maxResults` | `200` | results per query (50–2000) |
| `filesExclude` | `[]` | extra project-relative globs to exclude in both modes |

The left / right split ratio is remembered between sessions. The per-mode query history is remembered too.

## Known limitations

- No opening in a split or a new tab (it would need the high-risk `ide.commands` capability, which this plugin does not request); no quickfix or multi-select, and no normal mode.
- Colours follow OpenIDEA's **UI theme**; the Editor Color Scheme is not exposed to plugin pages, and the preview has no syntax highlighting.
- Grep latency is whatever OpenIDEA's own search takes on your project; queries are debounced and never queue up.
- Leader mappings only fire while an editor has focus.
- Recent files have no host API and are not supported for now.

## Development

```
plugin.toml               manifest: commands, popup dialog, capabilities, settings schema
src/lib.rs                Plugin + Views: commands open the popup, page messages → session
src/session.rs            session state machine (query / mode / hidden / cursor / open)
src/editor.rs             editor snapshot, cursor-word / selection pure functions
src/history.rs            per-mode query history
src/mru.rs                most-recently-used order for buffers (editor-focused events → storage)
src/problems.rs           diagnostics flattening and sorting
src/search.rs             regex compile (smart case), grep filtering, nucleo fuzzy ranking
src/preview.rs            preview windowing, highlight, LRU cache
src/proto.rs              page ↔ plugin JSON protocol
web/picker.{html,css,js}  the popup page: DOM rendering, keys, split handle, watchdog, help overlay
tests/                    integration tests against the SDK's MockHost
```

```sh
cargo test && cargo clippy --all-targets
openidea-plugin build && openidea-plugin check
```

## Credits

- [telescope.nvim](https://github.com/nvim-telescope/telescope.nvim), [LazyVim](https://github.com/LazyVim/LazyVim) and [fzf-lua](https://github.com/ibhagwan/fzf-lua) for the interaction and key habits.
- [nucleo-matcher](https://github.com/helix-editor/nucleo) — the fuzzy scorer.
- [OpenIDEA](https://github.com/l0ng-ai/openidea) plugin SDK.

## License

MIT © Miragefl
