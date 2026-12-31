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
        CoInitializeEx, CoUninitialize, IClassFactory, IStream, COINIT_APARTMENTTHREADED,
        STGM_READ, STREAM_SEEK_SET,
    };
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
    use windows::Win32::UI::Shell::PropertiesSystem::IInitializeWithFile;
    use windows::Win32::UI::Shell::{IPreviewHandler, SHCreateMemStream};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect,
        PeekMessageW, RegisterClassW, ShowWindow, TranslateMessage, MSG, PM_REMOVE,
        SW_SHOWNOACTIVATE, WNDCLASSW, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
    };
    use windows_core::{s, w, Interface, GUID, HRESULT, PCWSTR};

    const CLSID_MD_PREVIEW_HANDLER: GUID =
        GUID::from_u128(0xe8b7a4f1_6c3d_4a92_9f5e_2b8c1d4e7a30);

    type DllGetClassObjectFn =
        unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
    type DllCanUnloadNowFn = unsafe extern "system" fn() -> HRESULT;
    type MdPreviewerTestGetStateFn =
        unsafe extern "system" fn(*mut *mut c_void, *mut u64) -> HRESULT;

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

    fn parse_args() -> Result<(PathBuf, PathBuf), String> {
        let mut out_dir = PathBuf::from("dist/screenshots");
        let mut dll_path: Option<PathBuf> = None;

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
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

        let dll = match dll_path {
            Some(p) => p,
            None => std::env::current_exe()
                .map_err(|e| format!("current_exe: {e}"))?
                .parent()
                .ok_or_else(|| "exe has no parent directory".to_string())?
                .join("md_previewer_handler.dll"),
        };

        Ok((out_dir, dll))
    }

    pub fn run() -> Result<(), String> {
        let (out_dir, dll_path) = parse_args()?;
        if !dll_path.is_file() {
            return Err(format!("missing handler DLL at {}", dll_path.display()));
        }
        // Canonicalize paths before the handler resets process CWD to %TEMP% for WebView2.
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

        let fixture = TempFixture::create()?;

        unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
            .ok()
            .map_err(|e| format!("CoInitializeEx failed: {e}"))?;

        let outcome = run_com_smoke(&dll_path, &fixture.sample_md(), &out_dir);
        unsafe { CoUninitialize() };
        outcome
    }

    fn run_com_smoke(dll_path: &Path, sample_md: &Path, out_dir: &Path) -> Result<(), String> {
        // 1. Create a real visible top-level host window (CapturePreview requires a visible HWND).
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

        // 2. Load the compiled COM DLL dynamically and resolve exports.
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
            // 3. Instantiate handler via DllGetClassObject -> IClassFactory::CreateInstance.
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

            // 4. Exercise SetWindow + SetRect resize stress before and after DoPreview.
            unsafe { preview.SetWindow(host_hwnd, &rc) }
                .map_err(|e| format!("SetWindow failed: {e}"))?;
            unsafe { preview.SetRect(&smaller_rc) }
                .map_err(|e| format!("SetRect(smaller) failed: {e}"))?;
            unsafe { preview.SetRect(&rc) }
                .map_err(|e| format!("SetRect(full) failed: {e}"))?;
            unsafe { preview.DoPreview() }.map_err(|e| format!("DoPreview failed: {e}"))?;

            // 5. Wait up to 30s for WebView2 + Mermaid `mdReady`.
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

            // 6. Verify live DOM assertions (waiting briefly for async local SVG image load).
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

            // 7. Capture Dark and Light PNG screenshots via ICoreWebView2_13 Profile + CapturePreview.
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

            // 8. Exercise handler reuse on the same COM instance (Unload -> re-Initialize -> SetWindow -> DoPreview).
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

            // 9. Clean COM teardown and assert DllCanUnloadNow() == S_OK.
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
