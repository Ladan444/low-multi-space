<div align="center">

# LOW-MULTI-SPACE

**A native Rust spatial workspace: an infinite 2D canvas where your Obsidian vault, a real terminal and CLI AI agents sit side by side.**

[English](README.md) · [Русская версия](README.ru.md)

`Rust 2024` · `egui + wgpu` · `no Electron` · `no MCP servers`

</div>

> **Status: Phase 3 of 4.** The canvas, vault, Spotlight, scratchpad, terminal card and headless CLI runner are implemented. The node workflow engine is next.

## Why

Notes, terminal and AI agents usually live in separate windows. LOW-MULTI-SPACE puts them on one infinite canvas and lets them exchange data through the file system and an in-process bus, without an MCP server for every tool.

## What is inside

| Module | What it does |
| :-- | :-- |
| **Infinite canvas** | Pan, zoom, minimap, three levels of detail. Cards for notes, scratchpad, terminal and runner. The workspace is saved to `workspace.canvas` in the vault root with `Ctrl+S`. |
| **Obsidian-compatible vault** | Plain `.md` files on disk, YAML frontmatter, `#tags`, `[[wikilinks]]` and backlinks. A file watcher picks up external edits. |
| **Spotlight** | `Ctrl+Space` or `Ctrl+K` opens search with tabs for notes, canvas, tags and commands, plus a preview pane. |
| **Scratchpad** | `Alt+S` opens a quick buffer with autosave. One click turns it into a note or sends it to an agent. |
| **Terminal card** | A real terminal on the canvas (`alacritty_terminal`, ConPTY on Windows): ANSI colours, resize with the card, scrollback. While it is focused the keyboard goes to the shell; `Ctrl+Esc` or a click outside gives the canvas back. |
| **Agent presets** | The terminal header switches between `Default Shell`, `Claude Code`, `Aider`, `Ollama` and `Custom Command`. Presets are read from `<vault>/.low-multi-space/agents.toml`. |
| **Send to Terminal / Agent** | The `Send` button on Scratchpad and Markdown cards types the text into the focused terminal, or opens a terminal card with the default agent and sends it there. |
| **Headless runner** | Runs a command without a terminal: `stdin`, line-by-line `stdout` and `stderr`, timeout, cancellation that kills the whole process tree. Context is passed through `LMS_VAULT_ROOT`, `LMS_ACTIVE_DIR` and `LMS_CONTEXT_FILE`. |

## Quick start

Requirements: Rust 1.95 or newer and a GPU with DirectX 12 or Vulkan. Windows 11 is the tested platform. The interface is currently in Russian.

```powershell
git clone https://github.com/Ladan444/low-multi-space
cd low-multi-space
$env:LMS_VAULT = "C:\path\to\your\vault"
cargo run --release
```

`LMS_VAULT` points the app at the folder that holds your notes. The first release build takes a while; the binary lands in `target\release\low-multi-space.exe`.

## Appearance

The native UI uses one fixed LOW **DITHER NOIR** style: grayscale, local monospace fonts, and square corners. Terminal output still supports ANSI colors.

## Windows releases and updates

Download the portable Windows x64 `.exe` from [GitHub Releases](https://github.com/Ladan444/low-multi-space/releases/latest) into a writable directory. In the top bar, open **Обновления → Проверить**. When a newer stable release is available, **Скачать и установить** verifies and replaces the executable; close and reopen the app to run it. Vault and configuration files are not replaced. See [release instructions](docs/RELEASING.md) for packaging.

## Agent presets

`<vault>/.low-multi-space/agents.toml`:

```toml
default_shell = "pwsh"
default_agent = "Claude Code"
custom = "pwsh -NoLogo"

[[agents]]
name = "Claude Code"
command = "claude"

[[agents]]
name = "Aider"
command = "aider"

[[agents]]
name = "Ollama"
command = "ollama run llama3"
```

The presets call the tools installed on your machine; the app does not bundle them.

## Keyboard

| Shortcut | Action |
| :-- | :-- |
| `Ctrl+Space`, `Ctrl+K` | Open Spotlight |
| `Alt+S` | Open the scratchpad |
| `Ctrl+S` | Save the workspace |
| `Ctrl+Esc` | Release the terminal focus |
| `Esc` | Close Spotlight |

## Project layout

| Crate | Responsibility |
| :-- | :-- |
| `lms-types` | Shared types, canvas model, IDs |
| `lms-vault` | Markdown parsing, BM25 index, file watcher, write suppression |
| `lms-pty` | Terminal session, agent presets, headless runner |
| `lms-workflow` | Workflow bus |
| `lms-canvas` | Canvas state, camera, cards, levels of detail, minimap |
| `lms-app` | Window, Spotlight, core bridge |

## Roadmap

- [x] Phase 1: canvas, cards, scratchpad, workspace persistence
- [x] Phase 2: vault sync, search index, Spotlight
- [x] Phase 3: terminal card, agent presets, headless runner
- [ ] Phase 4: node workflow engine (Input, Vault Query, CLI Agent, Router, Loop, Vault Write)

## License

MIT
