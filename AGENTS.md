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
   - `unregister_per_user` must only remove `.md`..`.mkdn` `shellex\{8895b1c6-...}` keys when their default value equals our CLSID (never clobber PowerToys or another handler).
   - Always place WebView2's `userDataFolder` in `FOLDERID_LocalAppDataLow\MDPreviewer\WebView2` (`%USERPROFILE%\AppData\LocalLow\...`) — Low-IL `prevhost.exe` cannot write to `%LOCALAPPDATA%`.
   - Always call `SetCurrentDirectoryW` to `%TEMP%` before initializing WebView2 so `prevhost.exe` never holds a directory lock on folders the user browses in Explorer.
3. **WebView2 security & script lifecycle:**
   - Keep `IsScriptEnabled(true)` (Chromium/Blink disables Main-World `addEventListener`/`setTimeout` callbacks when `IsScriptEnabled(false)`, breaking `DOMContentLoaded`, Copy, Back, `matchMedia`, and Mermaid timers). Page `<script>` and inline `on*` handlers are blocked by our strict `html_sanitizer` + `Content-Security-Policy: default-src 'none'; img-src https://mdlocal.invalid data:; style-src 'unsafe-inline'; font-src data:;`.
   - Keep `AreDefaultScriptDialogsEnabled(false)`, `AreDevToolsEnabled(false)`, `IsStatusBarEnabled(false)`, `AreHostObjectsAllowed(false)`, `IsWebMessageEnabled(true)`, and pass `--host-resolver-rules="MAP * ~NOTFOUND"` via `CoreWebView2EnvironmentOptions` so Chromium never emits outbound DNS queries.
   - Join all required scripts for a render into one `AddScriptToExecuteOnDocumentCreated` call (removing the prior single ID first) and invoke `Navigate()` inside its completion callback so navigation never races script registration. All init scripts must guard `document.readyState === 'loading'` and wait for `DOMContentLoaded`.
   - Keep `sanitize_url` and `decide_navigation` rejecting control chars, protocol-relative prefixes (`//`, `\\`, `/\`, `\/`), backslash host tricks (`https:\\host`, `https://host\path`), and `*.invalid` hosts so untrusted Markdown cannot spoof internal tokens.
4. **In-memory virtual document serving:**
   - Serve HTML from memory via `WebResourceRequested` at `https://mdpreview.invalid/doc/<generation>` using `SHCreateMemStream`. Return an explicit `403`/`404`/`500` empty response on every blocked or failed path so internal requests never fall through to live DNS.
   - Serve pre-validated local images at `https://mdlocal.invalid/img/<token>` using a `GetDeferral()` + single serialized background worker thread, posting `WM_APP_IMAGE_READY` back to the child host `HWND` so COM calls (`SetResponse`, `Complete`) always execute on the STA UI thread.
5. **No re-entrant `RefCell` borrows, lifetime guards & panic safety:**
   - NEVER hold a `RefCell` borrow across any Win32 or COM call (`MoveWindow`, `DestroyWindow`, `controller.Close()`, `SetResponse`, `deferral.Complete()`, `Navigate()`, `ExecuteScript()`, etc.): extract/clone handles in a short block, drop the borrow, then call Win32/COM.
   - Never call `Navigate` or mutate navigation state synchronously inside `NavigationStarting` or `WebMessageReceived`; post `WM_APP_NAVIGATE_LOCAL` / `WM_APP_NAVIGATE_BACK` to the child host `HWND`.
   - Hold an `ObjectGuard` in `PreviewHandlerClassFactory`, `MarkdownPreviewHandler`, `WebViewHost`, and the `"md-image-loader"` worker thread so `DllCanUnloadNow()` never returns `S_OK` while any host or background thread is alive, and unregister `HOST_WINDOW_CLASS` on `DLL_PROCESS_DETACH` (`reserved.is_null()`).
   - Wrap `host_wnd_proc` and exported COM entry points (`DllGetClassObject`, `DllRegisterServer`, `DllUnregisterServer`) in `std::panic::catch_unwind`.
   - Keep `CLSID` `{E8B7A4F1-6C3D-4A92-9F5E-2B8C1D4E7A30}` identical across `crates/preview_handler/src/lib.rs` and `installer/md-previewer.iss`.

## Verification Commands

```bash
# Run all cross-platform unit & integration tests (macOS / Linux / Windows)
cargo test --workspace

# Cross-check all Windows COM / Win32 / WebView2 code (x64 & ARM64, clean & test-hooks)
cargo check --workspace --target x86_64-pc-windows-msvc
cargo check --workspace --features md_previewer_handler/test-hooks --target x86_64-pc-windows-msvc
cargo check --workspace --target aarch64-pc-windows-msvc
cargo check --workspace --features md_previewer_handler/test-hooks --target aarch64-pc-windows-msvc

# Lint everything cleanly across host, x64, and ARM64
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --target x86_64-pc-windows-msvc -- -D warnings
cargo clippy --workspace --features md_previewer_handler/test-hooks --target x86_64-pc-windows-msvc -- -D warnings
cargo clippy --workspace --target aarch64-pc-windows-msvc -- -D warnings
cargo clippy --workspace --features md_previewer_handler/test-hooks --target aarch64-pc-windows-msvc -- -D warnings
```
