#[cfg(not(windows))]
fn main() {
    eprintln!("preview_smoke is a Windows-only COM + WebView2 smoke test harness.");
    std::process::exit(1);
}

#[cfg(windows)]
fn main() {
    if let Err(err) = win::run() {
        eprintln!("preview_smoke FAILED: {err}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod win {
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2, ICoreWebView2_13, COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
        COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK, COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT,
    };
    use webview2_com::{CapturePreviewCompletedHandler, ExecuteScriptCompletedHandler};
    use windows::Win32::Foundation::{FreeLibrary, HWND, LPARAM, LRESULT, RECT, S_OK, WPARAM};
    use windows::Win32::Graphics::Gdi::UpdateWindow;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, IClassFactory, IStream,
        CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, STGM_READ, STREAM_SEEK_SET,
    };
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Ole::IOleWindow;
    use windows::Win32::UI::Shell::PropertiesSystem::IInitializeWithFile;
    use windows::Win32::UI::Shell::{
        AssocQueryStringW, IInitializeWithItem, IPreviewHandler, IShellItem,
        SHCreateItemFromParsingName, SHCreateMemStream, ASSOCF_NONE, ASSOCSTR_SHELLEXTENSION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumChildWindows,
        FindWindowExW, GetClassNameW, GetClientRect, GetWindowRect, GetWindowTextW,
        GetWindowThreadProcessId, IsWindowVisible, PeekMessageW, RegisterClassW, ShowWindow,
        TranslateMessage, HWND_MESSAGE, MSG, PM_REMOVE, SW_SHOWNOACTIVATE, WNDCLASSW,
        WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    use windows_core::{s, w, Interface, BOOL, GUID, HRESULT, PCWSTR, PWSTR};

    const CLSID_MD_PREVIEW_HANDLER: GUID =
        GUID::from_u128(0xe8b7a4f1_6c3d_4a92_9f5e_2b8c1d4e7a30);

    type DllGetClassObjectFn =
        unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
    type DllCanUnloadNowFn = unsafe extern "system" fn() -> HRESULT;
    type MdPreviewerTestGetStateFn =
        unsafe extern "system" fn(*mut *mut c_void, *mut u64) -> HRESULT;

    enum Mode {
        InProcess { out_dir: PathBuf, dll_path: PathBuf },
        Surrogate,
    }

    #[derive(Debug, Clone)]
    struct ChildWindowInfo {
        hwnd: usize,
        class_name: String,
        pid: u32,
        visible: bool,
        rect: RECT,
        text: String,
    }

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn pump_messages_once() {
        let mut msg = MSG::default();
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    fn pump_for(duration: Duration) {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            pump_messages_once();
            std::thread::sleep(Duration::from_millis(15));
        }
        pump_messages_once();
    }

    fn pump_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            pump_messages_once();
            if pred() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        pump_messages_once();
        if pred() {
            Ok(())
        } else {
            Err(format!("timed out after {}s", timeout.as_secs()))
        }
    }

    fn eval_script(webview: &ICoreWebView2, js: &str, timeout: Duration) -> Result<String, String> {
        let result: Rc<RefCell<Option<Result<String, String>>>> = Rc::new(RefCell::new(None));
        let result_cb = Rc::clone(&result);
        let handler = ExecuteScriptCompletedHandler::create(Box::new(move |hr, json| {
            let val = match hr {
                Ok(()) => Ok(json),
                Err(e) => Err(format!("ExecuteScript failed: {e}")),
            };
            *result_cb.borrow_mut() = Some(val);
            Ok(())
        }));

        let js_w = to_wide(js);
        unsafe { webview.ExecuteScript(PCWSTR(js_w.as_ptr()), &handler) }
            .map_err(|e| format!("ExecuteScript call failed: {e}"))?;

        pump_until(timeout, || result.borrow().is_some())?;
        let out = result
            .borrow_mut()
            .take()
            .unwrap_or_else(|| Err("missing ExecuteScript result".to_string()));
        out
    }

    unsafe extern "system" fn smoke_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    unsafe extern "system" fn enum_child_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let list = &mut *(lparam.0 as *mut Vec<ChildWindowInfo>);

        let mut class_buf = [0u16; 256];
        let class_len = GetClassNameW(hwnd, &mut class_buf).max(0) as usize;
        let class_name = String::from_utf16_lossy(&class_buf[..class_len]);

        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let visible = IsWindowVisible(hwnd).as_bool();

        let mut rect = RECT::default();
        let _ = GetWindowRect(hwnd, &mut rect);

        let mut text_buf = [0u16; 512];
        let text_len = GetWindowTextW(hwnd, &mut text_buf).max(0) as usize;
        let text = String::from_utf16_lossy(&text_buf[..text_len]);

        list.push(ChildWindowInfo {
            hwnd: hwnd.0 as usize,
            class_name,
            pid,
            visible,
            rect,
            text,
        });
        BOOL(1)
    }

    fn collect_child_windows(parent: HWND) -> Vec<ChildWindowInfo> {
        let mut children = Vec::new();
        unsafe {
            let _ = EnumChildWindows(
                Some(parent),
                Some(enum_child_proc),
                LPARAM(&mut children as *mut Vec<ChildWindowInfo> as isize),
            );
        }
        children
    }

    fn format_children(children: &[ChildWindowInfo]) -> String {
        if children.is_empty() {
            return "  (no child windows)".to_string();
        }
        children
            .iter()
            .map(|c| {
                let text_suffix = if c.text.is_empty() {
                    String::new()
                } else {
                    format!(" text={:?}", c.text)
                };
                format!(
                    "  hwnd=0x{:x} class={:?} pid={} visible={} rect=({},{},{},{}){}",
                    c.hwnd,
                    c.class_name,
                    c.pid,
                    c.visible,
                    c.rect.left,
                    c.rect.top,
                    c.rect.right,
                    c.rect.bottom,
                    text_suffix
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn create_visible_host_window() -> Result<HWND, String> {
        let hinst = unsafe { GetModuleHandleW(None) }
            .map_err(|e| format!("GetModuleHandleW failed: {e}"))?;
        let class_name = w!("MDPreviewerSmokeHost");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(smoke_wnd_proc),
            hInstance: hinst.into(),
            lpszClassName: class_name,
            ..WNDCLASSW::default()
        };
        unsafe { RegisterClassW(&wc) };

        let host_hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                class_name,
                w!("MD Previewer Smoke Host"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                40,
                40,
                1040,
                860,
                None,
                None,
                Some(hinst.into()),
                None,
            )
        }
        .map_err(|e| format!("CreateWindowExW failed: {e}"))?;
        unsafe {
            let _ = ShowWindow(host_hwnd, SW_SHOWNOACTIVATE);
            let _ = UpdateWindow(host_hwnd);
        }
        Ok(host_hwnd)
    }

    fn query_md_preview_assoc() -> String {
        let mut cch = 0u32;
        let hr = unsafe {
            AssocQueryStringW(
                ASSOCF_NONE,
                ASSOCSTR_SHELLEXTENSION,
                w!(".md"),
                w!("{8895b1c6-b41f-4c1c-a562-0d564250836f}"),
                None,
                &mut cch,
            )
        };
        if cch == 0 {
            return format!("<AssocQueryStringW probe hr={hr:?}>");
        }
        let mut buf = vec![0u16; cch as usize];
        let hr = unsafe {
            AssocQueryStringW(
                ASSOCF_NONE,
                ASSOCSTR_SHELLEXTENSION,
                w!(".md"),
                w!("{8895b1c6-b41f-4c1c-a562-0d564250836f}"),
                Some(PWSTR(buf.as_mut_ptr())),
                &mut cch,
            )
        };
        if hr.is_err() {
            return format!("<AssocQueryStringW read hr={hr:?}>");
        }
        let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..nul])
    }

    fn read_all_stream(stream: &IStream) -> Result<Vec<u8>, String> {
        unsafe { stream.Seek(0, STREAM_SEEK_SET, None) }
            .map_err(|e| format!("IStream::Seek failed: {e}"))?;
        let mut out = Vec::new();
        let mut chunk = [0u8; 64 * 1024];
        loop {
            let mut bytes_read = 0u32;
            let hr = unsafe {
                stream.Read(
                    chunk.as_mut_ptr() as *mut c_void,
                    chunk.len() as u32,
                    Some(&mut bytes_read),
                )
            };
            if hr.is_err() {
                return Err(format!("IStream::Read failed: {hr:?}"));
            }
            if bytes_read == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..bytes_read as usize]);
        }
        Ok(out)
    }

    fn capture_png(webview: &ICoreWebView2, out_path: &Path) -> Result<(), String> {
        let stream = unsafe { SHCreateMemStream(None) }
            .ok_or_else(|| "SHCreateMemStream failed".to_string())?;
        let done: Rc<RefCell<Option<Result<(), String>>>> = Rc::new(RefCell::new(None));
        let done_cb = Rc::clone(&done);
        let handler = CapturePreviewCompletedHandler::create(Box::new(move |hr| {
            let val = hr.map_err(|e| format!("CapturePreview completed with error: {e}"));
            *done_cb.borrow_mut() = Some(val);
            Ok(())
        }));

        unsafe {
            webview.CapturePreview(
                COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
                &stream,
                &handler,
            )
        }
        .map_err(|e| format!("CapturePreview call failed: {e}"))?;

        pump_until(Duration::from_secs(15), || done.borrow().is_some())?;
        done.borrow_mut()
            .take()
            .unwrap_or_else(|| Err("missing CapturePreview callback".to_string()))?;

        let bytes = read_all_stream(&stream)?;
        if bytes.len() < 1024 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err(format!(
                "invalid PNG captured for {} ({} bytes)",
                out_path.display(),
                bytes.len()
            ));
        }
        fs::write(out_path, &bytes)
            .map_err(|e| format!("failed to write {}: {e}", out_path.display()))?;
        println!("Captured {} ({} bytes)", out_path.display(), bytes.len());
        Ok(())
    }

    struct TempFixture(PathBuf);

    impl TempFixture {
        fn create() -> Result<Self, String> {
            let dir = std::env::temp_dir().join(format!(
                "md-previewer-smoke-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).map_err(|e| format!("create temp dir: {e}"))?;

            let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="140" height="32" viewBox="0 0 140 32">
  <rect width="140" height="32" rx="6" fill="#0969da"/>
  <text x="70" y="21" text-anchor="middle" fill="#ffffff" font-family="Segoe UI, sans-serif" font-size="13" font-weight="600">Offline Local SVG</text>
</svg>"##;
            fs::write(dir.join("badge.svg"), svg).map_err(|e| format!("write badge.svg: {e}"))?;
            fs::write(dir.join("linked.md"), "# Linked Guide\n\nSecond document.\n")
                .map_err(|e| format!("write linked.md: {e}"))?;

            let sample_md = r#"---
title: MD Previewer
platform: Windows 11 (x64 & ARM64)
engine: Rust + WebView2
---

# MD Previewer for Windows

![Offline local SVG badge](badge.svg)

> [!TIP]
> Press <kbd>Alt</kbd>+<kbd>P</kbd> in File Explorer to preview `.md` files offline with zero remote requests. See [Linked Guide](linked.md).

## Architecture

```mermaid
flowchart LR
    A[Explorer Preview Pane] --> B[prevhost.exe COM DLL]
    B --> C[markdown_core GFM]
    C --> D[WebView2 Offline Sandbox]
```

## Code & Checklists

- [x] Offline Mermaid diagrams & Highlight.js syntax highlighting
- [x] Strict CSP + HTML sanitizer + local image containment
- [ ] Remote tracking pixels (blocked)

| Feature | Engine | Mode |
| :--- | :---: | ---: |
| Markdown | `comrak` | Offline |
| Diagrams | Mermaid 11 | Local |

```terraform
resource "aws_s3_bucket" "docs" {
  bucket = "md-previewer-offline"
}
```

```bash
regsvr32 md_previewer_handler.dll
```

## Security Verification

<script>window.__xss = 1;</script>
"#;
            fs::write(dir.join("sample.md"), sample_md)
                .map_err(|e| format!("write sample.md: {e}"))?;

            Ok(Self(dir))
        }

        fn sample_md(&self) -> PathBuf {
            self.0.join("sample.md")
        }
    }

    impl Drop for TempFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn parse_args() -> Result<Mode, String> {
        let mut out_dir = PathBuf::from("dist/screenshots");
        let mut dll_path: Option<PathBuf> = None;
        let mut surrogate = false;

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--surrogate" => surrogate = true,
                "--out-dir" => {
                    out_dir = PathBuf::from(
                        args.next()
                            .ok_or_else(|| "--out-dir requires a path".to_string())?,
                    );
                }
                "--dll" => {
                    dll_path = Some(PathBuf::from(
                        args.next()
                            .ok_or_else(|| "--dll requires a path".to_string())?,
                    ));
                }
                other => return Err(format!("unknown argument: {other}")),
            }
        }

        if surrogate {
            if dll_path.is_some() {
                return Err("--surrogate and --dll are mutually exclusive".to_string());
            }
            return Ok(Mode::Surrogate);
        }

        let dll = match dll_path {
            Some(p) => p,
            None => std::env::current_exe()
                .map_err(|e| format!("current_exe: {e}"))?
                .parent()
                .ok_or_else(|| "exe has no parent directory".to_string())?
                .join("md_previewer_handler.dll"),
        };

        Ok(Mode::InProcess {
            out_dir,
            dll_path: dll,
        })
    }

    pub fn run() -> Result<(), String> {
        let mode = parse_args()?;
        let fixture = TempFixture::create()?;

        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
            .ok()
            .map_err(|e| format!("CoInitializeEx failed: {e}"))?;

        let outcome = match mode {
            Mode::Surrogate => run_surrogate_smoke(&fixture.sample_md()),
            Mode::InProcess { out_dir, dll_path } => {
                if !dll_path.is_file() {
                    Err(format!("missing handler DLL at {}", dll_path.display()))
                } else {
                    // Canonicalize paths before the handler resets process CWD for WebView2.
                    let dll_path = fs::canonicalize(&dll_path)
                        .map_err(|e| format!("canonicalize dll {}: {e}", dll_path.display()))?;
                    let assets_dir = dll_path
                        .parent()
                        .ok_or_else(|| "DLL has no parent dir".to_string())?
                        .join("assets");
                    for asset in ["mermaid.min.js", "highlight.min.js"] {
                        let p = assets_dir.join(asset);
                        if !p.is_file() {
                            return Err(format!("missing required asset at {}", p.display()));
                        }
                    }
                    fs::create_dir_all(&out_dir)
                        .map_err(|e| format!("create out_dir {}: {e}", out_dir.display()))?;
                    let out_dir = fs::canonicalize(&out_dir)
                        .map_err(|e| format!("canonicalize out_dir {}: {e}", out_dir.display()))?;
                    run_com_smoke(&dll_path, &fixture.sample_md(), &out_dir)
                }
            }
        };

        unsafe { CoUninitialize() };
        outcome
    }

    fn inspect_dispatchers() -> String {
        let mut lines = Vec::new();
        let mut after: Option<HWND> = None;
        loop {
            let Ok(hwnd) = (unsafe {
                FindWindowExW(Some(HWND_MESSAGE), after, w!("MDPreviewerDispatcher"), None)
            }) else {
                break;
            };
            if hwnd.0.is_null() {
                break;
            }
            let mut pid = 0u32;
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            let mut buf = [0u16; 512];
            let len = unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize;
            let text = String::from_utf16_lossy(&buf[..len]);
            lines.push(format!("  hwnd=0x{:x} pid={} text={:?}", hwnd.0 as usize, pid, text));
            after = Some(hwnd);
        }
        if lines.is_empty() {
            "  (none found)".to_string()
        } else {
            lines.join("\n")
        }
    }

    fn surrogate_diagnostics(host_hwnd: HWND, preview: Option<&IPreviewHandler>) -> String {
        let children = collect_child_windows(host_hwnd);
        let ole_hwnd = preview
            .and_then(|p| p.cast::<IOleWindow>().ok())
            .map(|ow| unsafe { ow.GetWindow() })
            .map(|r| match r {
                Ok(h) => format!("0x{:x} (matches host={})", h.0 as usize, h == host_hwnd),
                Err(e) => format!("Err({e})"),
            })
            .unwrap_or_else(|| "<n/a>".to_string());
        let tasklist = std::process::Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq prevhost.exe"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|e| format!("<tasklist error: {e}>"));
        let integrity = std::process::Command::new("whoami")
            .args(["/groups"])
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .filter(|l| l.contains("Mandatory"))
                    .collect::<Vec<_>>()
                    .join(" | ")
            })
            .unwrap_or_default();

        let udf = std::env::var_os("USERPROFILE")
            .map(|p| PathBuf::from(p).join("AppData").join("LocalLow").join("MDPreviewer").join("WebView2"));
        let udf_listing = match udf {
            Some(ref dir) if dir.exists() => {
                let entries: Vec<String> = fs::read_dir(dir)
                    .map(|rd| {
                        rd.filter_map(|e| e.ok())
                            .map(|e| e.file_name().to_string_lossy().to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                format!("{} -> {:?}", dir.display(), entries)
            }
            Some(ref dir) => format!("{} (does not exist)", dir.display()),
            None => "<USERPROFILE unset>".to_string(),
        };

        format!(
            "Caller integrity: {integrity}\nIOleWindow::GetWindow(): {ole_hwnd}\nMDPreviewerDispatcher windows:\n{}\nChild windows under host_hwnd:\n{}\nprevhost.exe processes:\n{}\nWebView2 UDF:\n  {}",
            inspect_dispatchers(),
            format_children(&children),
            tasklist,
            udf_listing
        )
    }

    /// Exercises the registered production DLL out-of-process inside real `prevhost.exe`
    /// (`CLSCTX_LOCAL_SERVER`), matching File Explorer's exact COM activation flow.
    fn run_surrogate_smoke(sample_md: &Path) -> Result<(), String> {
        println!("Surrogate smoke starting (caller pid={})", std::process::id());
        let assoc_clsid = query_md_preview_assoc();
        println!("AssocQueryStringW(.md, IPreviewHandler) => {assoc_clsid}");

        let host_hwnd = create_visible_host_window()?;
        let result = (|| -> Result<(), String> {
            let t0 = Instant::now();
            let preview: IPreviewHandler = unsafe {
                CoCreateInstance(&CLSID_MD_PREVIEW_HANDLER, None, CLSCTX_LOCAL_SERVER)
            }
            .map_err(|e| {
                format!(
                    "CoCreateInstance(CLSCTX_LOCAL_SERVER) failed after {}ms: {e}\n{}",
                    t0.elapsed().as_millis(),
                    surrogate_diagnostics(host_hwnd, None)
                )
            })?;
            println!(
                "CoCreateInstance(CLSCTX_LOCAL_SERVER) succeeded in {}ms",
                t0.elapsed().as_millis()
            );

            let sample_w = to_wide(&sample_md.to_string_lossy());
            let item: IShellItem =
                unsafe { SHCreateItemFromParsingName(PCWSTR(sample_w.as_ptr()), None) }
                    .map_err(|e| format!("SHCreateItemFromParsingName failed: {e}"))?;

            let init_item: IInitializeWithItem = preview
                .cast()
                .map_err(|e| format!("QueryInterface(IInitializeWithItem) failed: {e}"))?;

            let t_init = Instant::now();
            unsafe { init_item.Initialize(&item, STGM_READ.0) }
                .map_err(|e| format!("IInitializeWithItem::Initialize failed: {e}"))?;
            println!(
                "IInitializeWithItem::Initialize succeeded in {}ms",
                t_init.elapsed().as_millis()
            );

            let mut rc = RECT::default();
            unsafe { GetClientRect(host_hwnd, &mut rc) }
                .map_err(|e| format!("GetClientRect failed: {e}"))?;
            let smaller_rc = RECT {
                left: rc.left,
                top: rc.top,
                right: (rc.right - 40).max(200),
                bottom: (rc.bottom - 40).max(200),
            };

            let t_setwin = Instant::now();
            unsafe { preview.SetWindow(host_hwnd, &rc) }
                .map_err(|e| format!("SetWindow failed: {e}"))?;
            println!("SetWindow succeeded in {}ms", t_setwin.elapsed().as_millis());

            let t_preview = Instant::now();
            unsafe { preview.DoPreview() }.map_err(|e| format!("DoPreview failed: {e}"))?;
            let preview_ms = t_preview.elapsed().as_millis();
            println!("DoPreview returned S_OK in {preview_ms}ms");
            if preview_ms > 2000 {
                return Err(format!("DoPreview blocked for {preview_ms}ms (> 2000ms)"));
            }

            let ebwebview_dir = std::env::var_os("USERPROFILE").map(|p| {
                PathBuf::from(p)
                    .join("AppData")
                    .join("LocalLow")
                    .join("MDPreviewer")
                    .join("WebView2")
                    .join("EBWebView")
            });

            let deadline = Instant::now() + Duration::from_secs(20);
            let mut last_snapshot = String::new();
            let mut passed = false;

            while Instant::now() < deadline {
                pump_for(Duration::from_millis(250));
                let children = collect_child_windows(host_hwnd);
                let snapshot = format_children(&children);
                if snapshot != last_snapshot {
                    println!("Child HWND tree updated:\n{snapshot}");
                    last_snapshot = snapshot;
                }

                // Surface any WebView2 initialization error written to MDPreviewerWebView2Host text.
                if let Some(err_win) = children
                    .iter()
                    .find(|c| c.class_name == "MDPreviewerWebView2Host" && !c.text.is_empty())
                {
                    return Err(format!(
                        "MDPreviewerWebView2Host reported error: {:?}\n{}",
                        err_win.text,
                        surrogate_diagnostics(host_hwnd, Some(&preview))
                    ));
                }

                let has_host = children
                    .iter()
                    .any(|c| c.class_name == "MDPreviewerWebView2Host" && c.visible);
                let has_chrome = children.iter().any(|c| {
                    (c.class_name == "Chrome_WidgetWin_0" || c.class_name == "Chrome_WidgetWin_1")
                        && c.visible
                });
                let has_udf = ebwebview_dir
                    .as_ref()
                    .map(|p| p.exists())
                    .unwrap_or(false);

                if has_host && has_chrome && has_udf {
                    println!(
                        "Surrogate WebView2 live! host + Chromium child visible and {} exists",
                        ebwebview_dir.as_ref().unwrap().display()
                    );
                    passed = true;
                    break;
                }
            }

            if !passed {
                return Err(format!(
                    "Surrogate WebView2 did not become ready within 20s.\n{}",
                    surrogate_diagnostics(host_hwnd, Some(&preview))
                ));
            }

            // Exercise live SetRect + Unload timing on real prevhost.exe.
            unsafe { preview.SetRect(&smaller_rc) }
                .map_err(|e| format!("surrogate SetRect(smaller) failed: {e}"))?;
            pump_for(Duration::from_millis(150));
            unsafe { preview.SetRect(&rc) }
                .map_err(|e| format!("surrogate SetRect(full) failed: {e}"))?;
            pump_for(Duration::from_millis(150));

            let t_unload = Instant::now();
            unsafe { preview.Unload() }.map_err(|e| format!("surrogate Unload failed: {e}"))?;
            let unload_ms = t_unload.elapsed().as_millis();
            println!("Surrogate Unload returned S_OK in {unload_ms}ms");
            if unload_ms > 2000 {
                return Err(format!("surrogate Unload blocked for {unload_ms}ms (> 2000ms)"));
            }

            drop(init_item);
            drop(preview);
            pump_for(Duration::from_millis(250));
            Ok(())
        })();

        unsafe {
            let _ = DestroyWindow(host_hwnd);
            pump_for(Duration::from_millis(100));
        }
        result
    }

    fn run_com_smoke(dll_path: &Path, sample_md: &Path, out_dir: &Path) -> Result<(), String> {
        let host_hwnd = create_visible_host_window()?;

        // Load the compiled COM DLL dynamically and resolve exports.
        let dll_w = to_wide(&dll_path.to_string_lossy());
        let hmod = unsafe { LoadLibraryW(PCWSTR(dll_w.as_ptr())) }
            .map_err(|e| format!("LoadLibraryW({}) failed: {e}", dll_path.display()))?;

        let get_class_obj: DllGetClassObjectFn = unsafe {
            let proc = GetProcAddress(hmod, s!("DllGetClassObject"))
                .ok_or_else(|| "missing DllGetClassObject export".to_string())?;
            std::mem::transmute(proc)
        };
        let can_unload: DllCanUnloadNowFn = unsafe {
            let proc = GetProcAddress(hmod, s!("DllCanUnloadNow"))
                .ok_or_else(|| "missing DllCanUnloadNow export".to_string())?;
            std::mem::transmute(proc)
        };
        let get_test_state: MdPreviewerTestGetStateFn = unsafe {
            let proc = GetProcAddress(hmod, s!("MdPreviewerTestGetState"))
                .ok_or_else(|| {
                    "missing MdPreviewerTestGetState export (build DLL with --features test-hooks)"
                        .to_string()
                })?;
            std::mem::transmute(proc)
        };

        let result = (|| -> Result<(), String> {
            // Instantiate handler via DllGetClassObject -> IClassFactory::CreateInstance.
            let mut factory_raw: *mut c_void = std::ptr::null_mut();
            let hr = unsafe {
                get_class_obj(
                    &CLSID_MD_PREVIEW_HANDLER,
                    &IClassFactory::IID,
                    &mut factory_raw,
                )
            };
            hr.ok()
                .map_err(|e| format!("DllGetClassObject failed: {e}"))?;
            let factory = unsafe { IClassFactory::from_raw(factory_raw) };

            let preview: IPreviewHandler = unsafe { factory.CreateInstance(None) }
                .map_err(|e| format!("IClassFactory::CreateInstance failed: {e}"))?;
            let init_file: IInitializeWithFile = preview
                .cast()
                .map_err(|e| format!("QueryInterface(IInitializeWithFile) failed: {e}"))?;

            let sample_w = to_wide(&sample_md.to_string_lossy());
            unsafe { init_file.Initialize(PCWSTR(sample_w.as_ptr()), STGM_READ.0) }
                .map_err(|e| format!("IInitializeWithFile::Initialize failed: {e}"))?;

            let mut rc = RECT::default();
            unsafe { GetClientRect(host_hwnd, &mut rc) }
                .map_err(|e| format!("GetClientRect failed: {e}"))?;
            let smaller_rc = RECT {
                left: rc.left,
                top: rc.top,
                right: (rc.right - 40).max(200),
                bottom: (rc.bottom - 40).max(200),
            };

            // Exercise SetWindow + SetRect resize stress before and after DoPreview.
            unsafe { preview.SetWindow(host_hwnd, &rc) }
                .map_err(|e| format!("SetWindow failed: {e}"))?;
            unsafe { preview.SetRect(&smaller_rc) }
                .map_err(|e| format!("SetRect(smaller) failed: {e}"))?;
            unsafe { preview.SetRect(&rc) }
                .map_err(|e| format!("SetRect(full) failed: {e}"))?;
            unsafe { preview.DoPreview() }.map_err(|e| format!("DoPreview failed: {e}"))?;

            // Wait up to 30s for WebView2 + Mermaid `mdReady`.
            pump_until(Duration::from_secs(30), || {
                let mut ready_gen = 0u64;
                let _ = unsafe { get_test_state(std::ptr::null_mut(), &mut ready_gen) };
                ready_gen >= 1
            })
            .map_err(|e| format!("waiting for WebView2 + mdReady: {e}"))?;

            let mut wv_raw: *mut c_void = std::ptr::null_mut();
            let mut first_gen = 0u64;
            unsafe { get_test_state(&mut wv_raw, &mut first_gen) }
                .ok()
                .map_err(|e| format!("MdPreviewerTestGetState failed: {e}"))?;
            if wv_raw.is_null() {
                return Err("ICoreWebView2 handle was null after mdReady".to_string());
            }
            let webview = unsafe { ICoreWebView2::from_raw(wv_raw) };

            // Exercise live SetRect resize (WM_SIZE + controller.SetBounds + RefCell re-entrancy).
            unsafe { preview.SetRect(&smaller_rc) }
                .map_err(|e| format!("live SetRect(smaller) failed: {e}"))?;
            pump_for(Duration::from_millis(150));
            unsafe { preview.SetRect(&rc) }
                .map_err(|e| format!("live SetRect(full) failed: {e}"))?;
            pump_for(Duration::from_millis(150));

            // Verify live DOM assertions (waiting briefly for async local SVG image load).
            let probe_js = r#"(() => {
                const imgs = Array.from(document.querySelectorAll('img'));
                return {
                    hasSvg: document.querySelector('pre.mermaid svg') !== null,
                    hasHljs: document.querySelector('code.hljs') !== null,
                    hasLocalImg: imgs.length > 0 && imgs.every(i => i.complete && i.naturalWidth > 0),
                    xssBlocked: typeof window.__xss === 'undefined',
                    copyButtonPresent: document.querySelector('button.copy-btn') !== null,
                    tocPresent: document.querySelector('details.toc') !== null,
                    calloutPresent: document.querySelector('.callout-tip') !== null,
                    frontMatterPresent: document.querySelector('section.front-matter') !== null,
                    hasLocalLink: document.querySelector('a[href^="https://mdlink.invalid/doc/"]') !== null
                };
            })()"#;

            let dom_deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let last_probe = eval_script(&webview, probe_js, Duration::from_secs(5))?;
                let parsed: serde_json::Value = serde_json::from_str(&last_probe)
                    .map_err(|e| format!("invalid probe JSON `{last_probe}`: {e}"))?;
                let all_ok = [
                    "hasSvg",
                    "hasHljs",
                    "hasLocalImg",
                    "xssBlocked",
                    "copyButtonPresent",
                    "tocPresent",
                    "calloutPresent",
                    "frontMatterPresent",
                    "hasLocalLink",
                ]
                .iter()
                .all(|k| parsed.get(*k).and_then(|v| v.as_bool()) == Some(true));

                if all_ok {
                    println!("DOM assertions passed: {last_probe}");
                    break;
                }
                if Instant::now() >= dom_deadline {
                    return Err(format!("DOM assertions failed: {last_probe}"));
                }
                pump_for(Duration::from_millis(200));
            }

            // Capture Dark and Light PNG screenshots via ICoreWebView2_13 Profile + CapturePreview.
            let webview13: ICoreWebView2_13 = webview
                .cast()
                .map_err(|e| format!("QueryInterface(ICoreWebView2_13) failed: {e}"))?;
            let profile = unsafe { webview13.Profile() }
                .map_err(|e| format!("ICoreWebView2_13::Profile failed: {e}"))?;

            unsafe { profile.SetPreferredColorScheme(COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK) }
                .map_err(|e| format!("SetPreferredColorScheme(DARK) failed: {e}"))?;
            pump_for(Duration::from_millis(600));
            capture_png(&webview, &out_dir.join("preview-dark.png"))?;

            unsafe { profile.SetPreferredColorScheme(COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT) }
                .map_err(|e| format!("SetPreferredColorScheme(LIGHT) failed: {e}"))?;
            pump_for(Duration::from_millis(600));
            capture_png(&webview, &out_dir.join("preview-light.png"))?;

            // Exercise handler reuse on the same COM instance (Unload -> re-Initialize -> SetWindow -> DoPreview).
            drop(profile);
            drop(webview13);
            drop(webview);
            unsafe { preview.Unload() }
                .map_err(|e| format!("Unload (before reuse) failed: {e}"))?;
            pump_for(Duration::from_millis(150));

            unsafe { init_file.Initialize(PCWSTR(sample_w.as_ptr()), STGM_READ.0) }
                .map_err(|e| format!("reuse IInitializeWithFile::Initialize failed: {e}"))?;
            unsafe { preview.SetWindow(host_hwnd, &rc) }
                .map_err(|e| format!("reuse SetWindow failed: {e}"))?;
            unsafe { preview.DoPreview() }.map_err(|e| format!("reuse DoPreview failed: {e}"))?;

            let mut reuse_gen = 0u64;
            pump_until(Duration::from_secs(30), || {
                let mut gen = 0u64;
                let _ = unsafe { get_test_state(std::ptr::null_mut(), &mut gen) };
                if gen > first_gen {
                    reuse_gen = gen;
                    true
                } else {
                    false
                }
            })
            .map_err(|e| {
                format!("waiting for reused handler WebView2 + mdReady (first_gen={first_gen}): {e}")
            })?;
            println!("Reuse Unload -> DoPreview succeeded (gen {first_gen} -> {reuse_gen})");

            // Clean COM teardown and assert DllCanUnloadNow() == S_OK.
            unsafe { preview.Unload() }.map_err(|e| format!("final Unload failed: {e}"))?;
            drop(init_file);
            drop(preview);
            drop(factory);
            pump_for(Duration::from_millis(250));
            let _ = pump_until(Duration::from_secs(5), || unsafe { can_unload() } == S_OK);

            let unload_hr = unsafe { can_unload() };
            println!("DllCanUnloadNow after teardown: {unload_hr:?} (S_OK = {S_OK:?})");
            if unload_hr != S_OK {
                return Err(format!(
                    "DllCanUnloadNow returned {unload_hr:?}, expected {S_OK:?}"
                ));
            }
            Ok(())
        })();

        unsafe {
            let _ = DestroyWindow(host_hwnd);
            pump_for(Duration::from_millis(100));
            let _ = FreeLibrary(hmod);
        }
        result
    }
}
