# openidea-vim-picker

A [Telescope](https://github.com/nvim-telescope/telescope.nvim)-style search popup for [OpenIDEA](https://github.com/l0ng-ai/openidea): live regex grep over the project and a fuzzy file finder, results on the left and the file preview on the right, opened from your Vim leader mappings.

[中文说明](README.zh-CN.md)

## What it does

- `<leader>/` — **grep**: live regex search across the project (smart case) while you type; the right pane shows the file with the match line centred and every match highlighted.
- `<leader><leader>` — **files**: fuzzy file-name search with the same matcher helix and Telescope's fzf-native use, matched characters highlighted; the preview shows the file from the top.
- `Enter` opens the match in the editor at the match column and closes the popup; `Esc` or a click outside closes it.
- Honours `.gitignore`; hidden files are hidden by default and toggled with `Ctrl+g`; a `filesExclude` setting adds your own globs.
- Everything runs inside the plugin's WASM on top of OpenIDEA's built-in search — no `rg` / `fzf` binaries needed.

## Requirements

- OpenIDEA ≥ 0.1.61 (plugin API 1.24; the popup needs API 1.21) with the built-in Vim mode enabled.
- Rust stable with the `wasm32-wasip2` target and the `openidea-plugin` CLI:
  `cargo install --locked --git https://github.com/l0ng-ai/openidea --tag v0.1.61 ide-host --bin openidea-plugin`

## Install

### From a GitHub release

1. Download `viscum.picker-<version>.oiplugin` from [Releases](https://github.com/Miragefl/openidea-vim-picker/releases).
2. OpenIDEA → **Settings › Plugins → Install Plugin from Package File…** → pick the `.oiplugin` → accept. The package is unsigned, so the install page says so.
3. Grant the two low-risk capabilities (`project.read`, `storage`) → **Reload**, then add the mappings below.

### From source

```sh
git clone https://github.com/Miragefl/openidea-vim-picker
cd openidea-vim-picker
cargo test                # optional: 75 tests against the SDK's mock host
openidea-plugin build     # → dist/plugin.wasm
openidea-plugin link      # load this folder in the IDE
```

In OpenIDEA: **Settings › Plugins** → enable *Vim Picker* → grant the two low-risk capabilities (`project.read`, `storage`) → **Reload**.

Add the mappings to `~/.openideavimrc` (or `~/.ideavimrc`):

```vim
let mapleader = " "                                            " LazyVim's leader
nnoremap <leader><leader> <Action>(plugin.viscum.picker.files)   " find files
nnoremap <leader>/        <Action>(plugin.viscum.picker.grep)    " live grep
```

`:source ~/.openideavimrc` or restart. The mappings fire while an editor has focus; from anywhere else use Find Action → *Vim Picker: Grep* / *Vim Picker: Files*.

## Keys (inside the popup)

| Key | Action |
|---|---|
| `Ctrl+j` / `Ctrl+k`, `↑` / `↓` | move in the result list |
| `Ctrl+n` / `Ctrl+p`, `Ctrl+d` / `Ctrl+u` | scroll the preview down / up half a screen |
| `Enter` | open the match in the current editor and close |
| `Esc` | close |
| `Tab` / `Shift+Tab` | switch grep ⇄ files (keeps the query) |
| `Ctrl+g` | show / hide hidden (dot) files |

The first keystroke after the popup opens goes to the query field — no click needed.

## Settings (Settings › Plugins › Vim Picker)

| Key | Default | Meaning |
|---|---|---|
| `showHidden` | `false` | include dot-files when the popup opens |
| `caseMode` | `smart` | grep case handling: `smart` / `sensitive` / `insensitive` |
| `maxResults` | `200` | results per query (50–2000) |
| `filesExclude` | `[]` | extra project-relative globs to exclude in both modes |

The left / right split ratio is remembered between sessions.

## Known limitations

- No opening in a split or a new tab (the host API only opens in the current editor); no quickfix or multi-select.
- Colours follow OpenIDEA's **UI theme**; the Editor Color Scheme is not exposed to plugin pages, and the preview has no syntax highlighting.
- Grep latency is whatever OpenIDEA's own search takes on your project; queries are debounced and never queue up.
- Leader mappings only fire while an editor has focus.
- Only project files are searched — nothing outside the project, no open / recent files.

## Development

```
plugin.toml               manifest: commands, popup dialog, capabilities, settings schema
src/lib.rs                Plugin + Views: commands open the popup, page messages → session
src/session.rs            session state machine (query / mode / hidden / cursor / open)
src/search.rs             regex compile (smart case), grep filtering, nucleo fuzzy ranking
src/preview.rs            preview windowing, highlight, LRU cache
src/proto.rs              page ↔ plugin JSON protocol
web/picker.{html,css,js}  the popup page: DOM rendering, keys, split handle, watchdog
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
