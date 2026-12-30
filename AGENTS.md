# AGENTS.md — MD Previewer for Windows

Concise engineering invariants for maintaining this Windows 11 COM Preview Handler + WebView2 codebase.

## Workspace Layout

- `crates/markdown_core`: Pure cross-platform Rust library (tested natively on macOS/Linux/Windows). Contains GFM rendering (`comrak`), strict HTML allowlist, YAML front matter, local asset containment/downscaling (`image`), 10 MB-capped multi-encoding file reader, and CSS/JS assets.
- `crates/preview_handler`: Produces `md_previewer_handler.dll` (`cdylib`). `navigation.rs` is cross-platform and unit-tested everywhere; `lib.rs` (`com_server`), `registry.rs`, `handler.rs`, and `webview.rs` are `#[cfg(windows)]`.

## Non-Negotiable Windows `prevhost.exe` / COM / WebView2 Invariants

1. **Initialization interface order (`IInitializeWithItem` + `IInitializeWithFile`, NOT `IInitializeWithStream`):**
   - Windows File Explorer queries Preview Handlers in strict order: `IInitializeWithStream` -> `IInitializeWithItem` -> `IInitializeWithFile`.
   - Do **not** implement `IInitializeWithStream` on `MarkdownPreviewHandler`: Explorer would always choose `IInitializeWithStream` and withhold the directory path, breaking relative images and clickable `.md` links on local files.
   - `IInitializeWithItem` gives us the full disk path via `IShellItem::GetDisplayName(SIGDN_FILESYSPATH)` for local/OneDrive files **and** falls back to `IShellItem::BindToHandler(None, &BHID_Stream)` for ZIP/virtual shell items. `IInitializeWithFile` covers hosts that pass a raw file path directly.
2. **Low-Integrity (`prevhost.exe`) compatibility:**
   - Register the CLSID with `AppID = {6d2b5079-2f0b-48dd-ab7f-97cec514d30b}` (`prevhost.exe` 64-bit surrogate) and `ThreadingModel = Apartment` under `HKCU\Software\Classes` (no Admin needed).
   - Always place WebView2's `userDataFolder` in `FOLDERID_LocalAppDataLow\MDPreviewer\WebView2` (`%USERPROFILE%\AppData\LocalLow\...`) — Low-IL `prevhost.exe` cannot write to `%LOCALAPPDATA%`.
   - Always call `SetCurrentDirectoryW` to `%TEMP%` before initializing WebView2 so `prevhost.exe` never holds a directory lock on folders the user browses in Explorer.
3. **WebView2 security & script lifecycle:**
   - Keep `IsScriptEnabled(false)`, `AreDefaultScriptDialogsEnabled(false)`, `AreDevToolsEnabled(false)`, `IsStatusBarEnabled(false)`, `AreHostObjectsAllowed(false)`, and `IsWebMessageEnabled(true)`.
   - Inject scripts via `AddScriptToExecuteOnDocumentCreated` (which runs at document start, even when `IsScriptEnabled == false`). All init scripts must guard `document.readyState === 'loading'` and wait for `DOMContentLoaded` before querying DOM elements.
   - Track every registered script ID and remove stale IDs before each navigation (and immediately remove late-arriving IDs whose generation was superseded).
   - Keep `sanitize_url` and `decide_navigation` blocking raw Markdown links/navigations to `*.invalid` so untrusted Markdown cannot spoof internal `https://mdlocal.invalid`, `https://mdlink.invalid`, or `https://mdpreview.invalid` tokens.
4. **In-memory virtual document serving:**
   - Serve HTML from memory via `WebResourceRequested` at `https://mdpreview.invalid/doc/<generation>` using `SHCreateMemStream`. Never write rendered HTML to temp files and avoid `NavigateToString` (which truncates around ~1.5–2 MB).
   - Serve pre-validated local images at `https://mdlocal.invalid/img/<token>` using a `GetDeferral()` + single serialized background worker thread, posting `WM_APP_IMAGE_READY` back to the child host `HWND` so COM calls (`SetResponse`, `Complete`) always execute on the STA UI thread.
5. **No re-entrant `RefCell` borrows & panic safety:**
   - Never call `Navigate` or mutate navigation state synchronously inside `NavigationStarting` or `WebMessageReceived`; post `WM_APP_NAVIGATE_LOCAL` / `WM_APP_NAVIGATE_BACK` to the child host `HWND`.
   - Wrap all exported `extern "system"` COM DLL entry points (`DllGetClassObject`, `DllRegisterServer`, `DllUnregisterServer`) in `std::panic::catch_unwind`.
   - Keep `CLSID` `{E8B7A4F1-6C3D-4A92-9F5E-2B8C1D4E7A30}` identical across `crates/preview_handler/src/lib.rs`, `installer/md-previewer.iss`, and `msix/AppxManifest.xml`.

## Verification Commands

```bash
# Run all cross-platform unit & integration tests (macOS / Linux / Windows)
cargo test --workspace

# Cross-check all Windows COM / Win32 / WebView2 code from macOS/Linux
cargo check --workspace --target x86_64-pc-windows-msvc

# Lint everything cleanly
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --target x86_64-pc-windows-msvc -- -D warnings
```
