---
title: MD Previewer for Windows
platform: Windows 11 (x64 & ARM64)
license: MIT
---

# MD Previewer for Windows

**Stop staring at raw `#`, `**`, and `|` pipes in the Windows 11 File Explorer Preview Pane (<kbd>Alt</kbd>+<kbd>P</kbd>).**

By default, Windows File Explorer shows Markdown files as unformatted plain text (or refuses to preview them at all). **MD Previewer** is a fast, free, offline Windows 11 COM Preview Handler powered by Rust and Microsoft Edge WebView2 that renders `.md` files as clean GitHub-style documents — complete with Mermaid diagrams, syntax-highlighted code, tables, checklists, local images, clickable relative Markdown links, and automatic Light & Dark Mode.

![MD Previewer for Windows Dark Mode showing front matter, collapsible TOC, local SVG image, GitHub callout, Mermaid diagram, and read-only checklists](docs/screenshots/preview-dark.png)

![MD Previewer for Windows Light Mode showing automatic theme switching and Mermaid re-rendering](docs/screenshots/preview-light.png)

> Looking for macOS? See [md-previewer](https://github.com/michaelbrewer/md-previewer) for the native macOS Quick Look version.

## Why MD Previewer?

- **Read Markdown right inside File Explorer** — Press <kbd>Alt</kbd>+<kbd>P</kbd> in File Explorer and click any `.md`, `.markdown`, `.mdown`, `.mkd`, or `.mkdn` file to skim READMEs, specs, runbooks, and notes without launching an editor.
- **Diagrams actually draw** — Embedded Mermaid flowcharts, sequence diagrams, and architecture maps render locally on the spot.
- **Readable code, one-click copy** — Offline syntax highlighting via Highlight.js (including custom `tf`/`hcl` Terraform and `dockerfile` grammars) with a hover **Copy** button on every code block.
- **Built for real GitHub docs** — Documents with 3+ headings automatically get a collapsible **Contents** outline, working `#section` jump links, and clickable relative `.md` links (with a sticky **← Back** bar and <kbd>Alt</kbd>+<kbd>←</kbd> / <kbd>Ctrl</kbd>+<kbd>[</kbd>), alongside GitHub callouts (`NOTE`, `TIP`, `IMPORTANT`, `WARNING`, `CAUTION`), aligned tables, read-only checklists, YAML front matter cards, and safe README HTML (`<details>`, `<summary>`, `<a id>`, `<div>`, `<kbd>`, `<br>`, `<sub>`, `<sup>`).
- **Native Windows 11 feel, zero tracking** — Automatically follows Windows Light & Dark mode, uses native Segoe UI Variable & Cascadia Code typography, runs inside `prevhost.exe` Low-Integrity isolation, requires no Administrator privileges to install, and renders 100% offline.

## Requirements

- **Windows 11 (x64 or ARM64)** with the built-in **Microsoft Edge WebView2 Runtime** (preinstalled on Windows 11). Native ARM64 builds are provided for Snapdragon Copilot+ PCs and Apple Silicon VMs because Windows 11 ARM64's `prevhost.exe` requires a native ARM64 DLL.

## Install

### Option 1 — Per-User Installer (Recommended)

Download `MDPreviewer-<version>-windows-x64-setup.exe` (or `MDPreviewer-<version>-windows-arm64-setup.exe` for Windows on ARM) from [Releases](https://github.com/michaelbrewer/md-previewer-windows/releases) and run it. No Administrator elevation is required — it installs into `%LOCALAPPDATA%\MDPreviewer` and registers the Preview Handler under `HKCU`.

Silent install (for scripts or `winget`):

```powershell
.\MDPreviewer-0.1.0-windows-x64-setup.exe /VERYSILENT /NORESTART
```

### Option 2 — Portable ZIP

1. Download and extract `MDPreviewer-<version>-windows-x64-portable.zip` (or `-arm64-portable.zip`) to a permanent folder (keeping `md_previewer_handler.dll` next to `assets\mermaid.min.js` and `assets\highlight.min.js`).
2. Register per-user (no Admin needed):
   ```powershell
   regsvr32 .\md_previewer_handler.dll
   ```
3. To unregister later:
   ```powershell
   regsvr32 /u .\md_previewer_handler.dll
   ```

### Option 3 — Build from Source

Requires **Rust (stable MSVC toolchain)** and PowerShell:

```powershell
git clone https://github.com/michaelbrewer/md-previewer-windows.git
cd md-previewer-windows
cargo test --workspace
pwsh ./scripts/fetch-assets.ps1
cargo build --release --workspace
```

Place `assets\mermaid.min.js` and `assets\highlight.min.js` in an `assets\` subfolder beside `md_previewer_handler.dll`, then run `regsvr32` on the DLL.

### Troubleshooting

- **Preview Pane not visible:** Press <kbd>Alt</kbd>+<kbd>P</kbd> in File Explorer (or **View → Show → Preview pane**).
- **Another preview handler owns `.md` (e.g., PowerToys):** Disable the competing Markdown preview handler in PowerToys **File Explorer add-ons** and re-run `regsvr32` (or reinstall MD Previewer).
- **Changes not picked up yet:** Restart Explorer (`taskkill /f /im prevhost.exe` or restart **Windows Explorer** in Task Manager).

## Security & Offline Design

- **Strict CSP + HTML sanitizer + hardened WebView2:** Every rendered document carries `Content-Security-Policy: default-src 'none'; img-src https://mdlocal.invalid data:; style-src 'unsafe-inline'; font-src data:;`, and our canonical HTML allowlist escapes all untrusted tags and inline event handlers (`on*`). WebView2 keeps `IsScriptEnabled(true)` so host-injected Mermaid, Highlight.js, Copy, and Back event listeners/timers run reliably in Blink while CSP `default-src 'none'` blocks page `<script>` and inline handlers; dialogs, DevTools, status bar, and host objects are disabled, and `--host-resolver-rules="MAP * ~NOTFOUND"` prevents Chromium from emitting outbound DNS queries.
- **In-memory virtual origins:** Rendered HTML is streamed directly from memory via `WebResourceRequested` on `https://mdpreview.invalid/doc/<generation>` (no temporary HTML files on disk and no `NavigateToString` size limit). Any outbound or unrecognized request is blocked with `403 Forbidden`.
- **No remote tracking pixels:** Remote `http://` / `https://` images are never fetched and render as clean `.img-placeholder` badges.
- **Bounded local assets:** Local relative images are symlink-resolved (`canonicalize`) strictly inside the `.md` file's own folder, capped at 30 per document (2 MB SVG/AVIF, 25 MB PNG/JPEG/GIF/WebP), decoded off the UI thread on a single serialized worker, and automatically downscaled to ≤1920px. Clickable relative `.md` links are symlink-resolved inside `%USERPROFILE%` (or inside the file's own folder for repos outside `%USERPROFILE%`, such as `D:\projects\`), restricted to Markdown extensions, and mapped to opaque `https://mdlink.invalid/doc/<token>` URLs (raw Markdown links to `*.invalid`, protocol-relative `//`, and backslash spoofs are neutered to `#`).
- **Low-IL `prevhost.exe` isolation:** Runs inside Windows' default `prevhost.exe` surrogate (`{6d2b5079-2f0b-48dd-ab7f-97cec514d30b}`) with WebView2's `userDataFolder` placed in `%USERPROFILE%\AppData\LocalLow\MDPreviewer\WebView2` and working directory reset to `%TEMP%` so browsed folders are never locked.
- **Memory caps:** Markdown reads are capped at 10 MB (with UTF-8, UTF-16 LE/BE BOM, and Latin-1 decoding plus a truncation callout).

## Architecture

| Path | Role |
| --- | --- |
| `crates/markdown_core/` | Cross-platform Rust GFM renderer (`comrak`), HTML sanitizer, front matter parser, local image downscaler (`image`), and Windows stylesheet/scripts |
| `crates/preview_handler/` | Windows 11 COM Preview Handler DLL (`md_previewer_handler.dll`) hosting WebView2 inside `prevhost.exe` |
| `scripts/fetch-assets.ps1` | Downloads SHA-256-verified `mermaid.min.js` (11.17.2) and `highlight.min.js` (11.13.0) |
| `installer/md-previewer.iss` | Inno Setup per-user Windows 11 installer (silent `/VERYSILENT` / `winget`-ready) |

## License

MIT — see [LICENSE](LICENSE) and [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
