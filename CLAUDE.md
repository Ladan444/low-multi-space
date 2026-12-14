# LOW-MULTI-SPACE — Architecture & Engineering Constitution

## 1. Core Vision
100% Native Rust (`eframe` / `egui` + `wgpu`) spatial desktop workspace uniting:
1. Infinite 2D Canvas with Semantic Zoom (LOD 0/1/2) & Viewport Frustum Culling (targeting 180 FPS).
2. Obsidian-compatible Markdown Vault (direct `.md` & `.canvas` files, YAML frontmatter, `#tags`, `[[wikilinks]]`, live watcher, `tantivy` search).
3. Unified Internal Spotlight Omnibar (`Ctrl+Space` / `Ctrl+K` / `/`): split-pane live preview, spatial radar, prefix modes (`@`, `#`, `>`, `?`), smooth camera fly-to.
4. Quick Scratchpad (`Alt+S`): instant thought buffer convertible to `.md` notes, prompts, or workflow inputs.
5. Dual-Mode Terminal & CLI AI Runtime: interactive VTE terminal card (`alacritty_terminal`) + headless async runner (`tokio::process::Command`) with Zero-MCP data bus (`Arc<NodeValue>`).
6. Spatial Graph Links: left/right card ports, Bezier connectors, selection and deletion, persisted as JSON Canvas edges with an `lms` port extension. Links are declarative — they never execute anything.
7. Context Menus: right-click on the canvas, on a card header/body and inside a terminal (copy / paste / clear) with no cross-talk between the three menus.

## 2. Strict Rules
- PURE RUST (`eframe`/`egui` + `wgpu`). No WebView/Tauri/Electron, no MCP servers.
- ZERO I/O ON RENDER THREAD: `App::update()` must never block. Disk I/O, `tantivy`, `notify`, and `petgraph` run on `tokio` / worker threads via non-blocking channels + `ctx.request_repaint()`.
- LOOP GUARD: Every internal atomic file write registers its `blake3` hash in `WriteSuppressionRegistry` before rename so `notify-debouncer-full` tags it `Origin::Internal` without re-triggering workflows.
- FONTS: Configure full Cyrillic + Nerd Font support at startup.
- WORKSPACE CRATES: `crates/lms-types`, `crates/lms-vault`, `crates/lms-pty`, `crates/lms-workflow`, `crates/lms-canvas`, `crates/lms-app`.
- QUALITY: Zero `.unwrap()` in runtime paths. Every task must pass `cargo check --workspace` and `cargo test --workspace`.
