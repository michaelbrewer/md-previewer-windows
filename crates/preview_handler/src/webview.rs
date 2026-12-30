use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};

use markdown_core::{
    copy_code_script, highlight_init_script, load_image_data, mermaid_init_script,
    nav_back_script, read_markdown_from_path, render, LocalImageAsset, RenderOptions,
    RenderedMarkdown,
};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2, ICoreWebView2Controller,
    ICoreWebView2Deferral, ICoreWebView2Environment, ICoreWebView2WebResourceRequestedEventArgs,
    COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
};
use webview2_com::{
    take_pwstr, AddScriptToExecuteOnDocumentCreatedCompletedHandler,
    CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    NavigationCompletedEventHandler, NavigationStartingEventHandler,
    NewWindowRequestedEventHandler, WebMessageReceivedEventHandler,
    WebResourceRequestedEventHandler,
};
use windows::Win32::Foundation::{E_FAIL, GlobalFree, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::HBRUSH;
use windows::Win32::Storage::FileSystem::GetTempPathW;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Environment::SetCurrentDirectoryW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::Shell::{
    FOLDERID_LocalAppDataLow, SHCreateMemStream, SHGetKnownFolderPath, ShellExecuteW,
    KNOWN_FOLDER_FLAG,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetWindowLongPtrW, MoveWindow,
    PostMessageW, RegisterClassW, SetParent, SetWindowLongPtrW, CREATESTRUCTW, GWLP_USERDATA,
    SW_SHOWNORMAL, WM_APP, WM_NCCREATE, WM_NCDESTROY, WM_SIZE, WNDCLASSW, WS_CHILD,
    WS_CLIPCHILDREN, WS_VISIBLE,
};
use windows_core::{w, PCWSTR, PWSTR};

use crate::navigation::{
    classify_resource_request, decide_navigation, parse_web_message, preview_document_url,
    scroll_to_fragment_script, NavigationDecision, NavigationHistory, ResourceRequest, WebMessage,
};
use crate::{assets_dir, module_handle};

const HOST_WINDOW_CLASS: PCWSTR = w!("MDPreviewerWebView2Host");
const WM_APP_IMAGE_READY: u32 = WM_APP + 1;
const WM_APP_NAVIGATE_LOCAL: u32 = WM_APP + 2;
const WM_APP_NAVIGATE_BACK: u32 = WM_APP + 3;

static REGISTER_CLASS: OnceLock<()> = OnceLock::new();
static MERMAID_JS: OnceLock<Option<String>> = OnceLock::new();
static HLJS_JS: OnceLock<Option<String>> = OnceLock::new();

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn cached_vendor_script(
    slot: &'static OnceLock<Option<String>>,
    filename: &str,
) -> Option<&'static str> {
    slot.get_or_init(|| {
        let path = assets_dir()?.join(filename);
        std::fs::read_to_string(path).ok()
    })
    .as_deref()
}

/// Resets `prevhost.exe` working directory to `%TEMP%` so Explorer folders are never locked.
fn reset_cwd_to_temp() {
    let mut buf = [0u16; 512];
    let len = unsafe { GetTempPathW(Some(&mut buf)) } as usize;
    if len > 0 && len < buf.len() {
        let _ = unsafe { SetCurrentDirectoryW(PCWSTR(buf.as_ptr())) };
    }
}

/// Resolves `%USERPROFILE%\AppData\LocalLow\MDPreviewer\WebView2` (Low-IL writable for `prevhost.exe`).
fn webview2_user_data_folder() -> Option<PathBuf> {
    let base = unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppDataLow, KNOWN_FOLDER_FLAG(0), None) }
        .ok()
        .map(|pwstr| {
            let s = unsafe { pwstr.to_string().unwrap_or_default() };
            unsafe { CoTaskMemFree(Some(pwstr.0 as *const _)) };
            PathBuf::from(s)
        })
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(|p| PathBuf::from(p).join("AppData").join("LocalLow"))
        })?;

    let udf = base.join("MDPreviewer").join("WebView2");
    let _ = std::fs::create_dir_all(&udf);
    Some(udf)
}

fn copy_text_to_clipboard(hwnd: HWND, text: &str) {
    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = utf16.len() * std::mem::size_of::<u16>();

    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else {
            let _ = CloseClipboard();
            return;
        };
        let ptr = GlobalLock(hmem) as *mut u16;
        if ptr.is_null() {
            let _ = GlobalFree(Some(hmem));
            let _ = CloseClipboard();
            return;
        }
        std::ptr::copy_nonoverlapping(utf16.as_ptr(), ptr, utf16.len());
        let _ = GlobalUnlock(hmem);

        if SetClipboardData(CF_UNICODETEXT.0 as u32, Some(windows::Win32::Foundation::HANDLE(hmem.0))).is_err() {
            let _ = GlobalFree(Some(hmem));
        }
        let _ = CloseClipboard();
    }
}

fn open_external_url(url: &str) {
    let url_w = to_wide(url);
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(url_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

struct ImageJob {
    request_id: u64,
    generation: u64,
    asset: LocalImageAsset,
    host_hwnd: usize,
}

struct CompletedImage {
    request_id: u64,
    generation: u64,
    data: Option<(Vec<u8>, String)>,
}

struct PendingImageRequest {
    generation: u64,
    args: ICoreWebView2WebResourceRequestedEventArgs,
    deferral: ICoreWebView2Deferral,
}

struct ImageDecoderWorker {
    tx: mpsc::Sender<ImageJob>,
    completed: Arc<Mutex<VecDeque<CompletedImage>>>,
}

impl ImageDecoderWorker {
    fn start(active_generation: Arc<AtomicU64>) -> Self {
        let (tx, rx) = mpsc::channel::<ImageJob>();
        let completed = Arc::new(Mutex::new(VecDeque::new()));
        let completed_bg = Arc::clone(&completed);

        std::thread::Builder::new()
            .name("md-image-loader".to_string())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    let loaded = if active_generation.load(Ordering::Acquire) == job.generation {
                        load_image_data(&job.asset)
                    } else {
                        None
                    };
                    if active_generation.load(Ordering::Acquire) == job.generation {
                        if let Ok(mut queue) = completed_bg.lock() {
                            queue.push_back(CompletedImage {
                                request_id: job.request_id,
                                generation: job.generation,
                                data: loaded,
                            });
                        }
                        let hwnd = HWND(job.host_hwnd as *mut _);
                        unsafe {
                            let _ = PostMessageW(Some(hwnd), WM_APP_IMAGE_READY, WPARAM(0), LPARAM(0));
                        }
                    }
                }
            })
            .ok();

        Self { tx, completed }
    }
}

/// Active document payload currently rendered in the WebView2 instance.
pub struct ActiveDocument {
    pub rendered: RenderedMarkdown,
    pub current_file: Option<PathBuf>,
    pub pending_fragment: Option<String>,
    pub waiting_for_mermaid: bool,
}

/// Owns the child host HWND, WebView2 environment/controller, script registrations, and navigation state.
/// Always accessed on the STA UI thread of `prevhost.exe`.
pub struct WebViewHost {
    host_hwnd: Option<HWND>,
    rect: RECT,
    environment: Option<ICoreWebView2Environment>,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    initializing: bool,
    active_generation: Arc<AtomicU64>,
    registered_script_ids: Vec<String>,
    current_doc: Option<ActiveDocument>,
    history: NavigationHistory,
    next_image_request_id: u64,
    pending_images: HashMap<u64, PendingImageRequest>,
    image_worker: Option<ImageDecoderWorker>,
    pending_local_nav: Option<(PathBuf, Option<String>)>,
}

impl WebViewHost {
    pub fn new() -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            host_hwnd: None,
            rect: RECT::default(),
            environment: None,
            controller: None,
            webview: None,
            initializing: false,
            active_generation: Arc::new(AtomicU64::new(0)),
            registered_script_ids: Vec::new(),
            current_doc: None,
            history: NavigationHistory::default(),
            next_image_request_id: 0,
            pending_images: HashMap::new(),
            image_worker: None,
            pending_local_nav: None,
        }))
    }

    pub fn host_hwnd(&self) -> Option<HWND> {
        self.host_hwnd
    }

    pub fn set_window_bounds(&mut self, parent: HWND, rect: RECT) {
        self.rect = rect;
        if let Some(hwnd) = self.host_hwnd {
            unsafe {
                let _ = SetParent(hwnd, Some(parent));
                let _ = MoveWindow(
                    hwnd,
                    rect.left,
                    rect.top,
                    (rect.right - rect.left).max(0),
                    (rect.bottom - rect.top).max(0),
                    true,
                );
            }
            self.sync_controller_bounds();
        }
    }

    pub fn set_rect(&mut self, rect: RECT) {
        self.rect = rect;
        if let Some(hwnd) = self.host_hwnd {
            unsafe {
                let _ = MoveWindow(
                    hwnd,
                    rect.left,
                    rect.top,
                    (rect.right - rect.left).max(0),
                    (rect.bottom - rect.top).max(0),
                    true,
                );
            }
            self.sync_controller_bounds();
        }
    }

    pub fn focus(&self) {
        if let Some(ref controller) = self.controller {
            unsafe {
                let _ = controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
            }
        } else if let Some(hwnd) = self.host_hwnd {
            unsafe {
                let _ = SetFocus(Some(hwnd));
            }
        }
    }

    fn sync_controller_bounds(&self) {
        let (Some(hwnd), Some(ref controller)) = (self.host_hwnd, &self.controller) else {
            return;
        };
        let mut client = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut client) }.is_ok() {
            unsafe {
                let _ = controller.SetBounds(client);
            }
        }
    }

    fn ensure_host_window(host_rc: &Rc<RefCell<Self>>, parent: HWND, rect: RECT) -> windows_core::Result<HWND> {
        if let Some(existing) = host_rc.borrow().host_hwnd {
            host_rc.borrow_mut().set_window_bounds(parent, rect);
            return Ok(existing);
        }

        let hinst = module_handle();
        REGISTER_CLASS.get_or_init(|| {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(host_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: HOST_WINDOW_CLASS,
                hbrBackground: HBRUSH::default(),
                ..WNDCLASSW::default()
            };
            unsafe {
                RegisterClassW(&wc);
            }
        });

        // Ownership of this raw Rc clone is released in `WM_NCDESTROY`.
        let raw_host = Rc::into_raw(Rc::clone(host_rc)) as *const std::ffi::c_void;
        let width = (rect.right - rect.left).max(1);
        let height = (rect.bottom - rect.top).max(1);

        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                HOST_WINDOW_CLASS,
                w!(""),
                WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN,
                rect.left,
                rect.top,
                width,
                height,
                Some(parent),
                None,
                Some(hinst.into()),
                Some(raw_host),
            )
        };

        let hwnd = match hwnd {
            Ok(h) if !h.0.is_null() => h,
            Ok(_) => {
                unsafe { drop(Rc::from_raw(raw_host as *const RefCell<Self>)) };
                return Err(E_FAIL.into());
            }
            Err(e) => {
                unsafe { drop(Rc::from_raw(raw_host as *const RefCell<Self>)) };
                return Err(e);
            }
        };

        {
            let mut h = host_rc.borrow_mut();
            h.host_hwnd = Some(hwnd);
            h.rect = rect;
        }
        Ok(hwnd)
    }

    /// Starts or updates the preview inside `parent` at `rect`.
    pub fn show_document(
        host_rc: &Rc<RefCell<Self>>,
        parent: HWND,
        rect: RECT,
        rendered: RenderedMarkdown,
        current_file: Option<PathBuf>,
        clear_history: bool,
    ) -> windows_core::Result<()> {
        let host_hwnd = Self::ensure_host_window(host_rc, parent, rect)?;

        let generation = {
            let mut host = host_rc.borrow_mut();
            if clear_history {
                host.history.clear();
            }
            host.cancel_pending_images();
            let gen = host.active_generation.fetch_add(1, Ordering::AcqRel) + 1;
            host.current_doc = Some(ActiveDocument {
                rendered,
                current_file,
                pending_fragment: None,
                waiting_for_mermaid: false,
            });
            gen
        };

        let has_webview = host_rc.borrow().webview.is_some();
        let initializing = host_rc.borrow().initializing;

        if has_webview {
            Self::navigate_current_document(host_rc, generation);
        } else if !initializing {
            Self::init_webview2(host_rc, host_hwnd);
        }
        Ok(())
    }

    fn init_webview2(host_rc: &Rc<RefCell<Self>>, host_hwnd: HWND) {
        let init_generation = {
            let mut host = host_rc.borrow_mut();
            host.initializing = true;
            host.active_generation.load(Ordering::Acquire)
        };

        reset_cwd_to_temp();
        let udf_wide = webview2_user_data_folder().map(|p| to_wide(&p.to_string_lossy()));
        let udf_ptr = udf_wide
            .as_ref()
            .map(|w| PCWSTR(w.as_ptr()))
            .unwrap_or(PCWSTR::null());

        let host_for_env = Rc::clone(host_rc);
        let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
            move |result, env| {
                if result.is_err() {
                    host_for_env.borrow_mut().initializing = false;
                    return Ok(());
                }
                let Some(env) = env else {
                    host_for_env.borrow_mut().initializing = false;
                    return Ok(());
                };

                // Abort cleanly if Unload() ran while environment creation was in flight.
                {
                    let host = host_for_env.borrow();
                    if host.host_hwnd != Some(host_hwnd)
                        || host.active_generation.load(Ordering::Acquire) < init_generation
                    {
                        return Ok(());
                    }
                }

                host_for_env.borrow_mut().environment = Some(env.clone());

                let host_for_ctrl = Rc::clone(&host_for_env);
                let ctrl_handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
                    move |ctrl_res, controller| {
                        host_for_ctrl.borrow_mut().initializing = false;
                        if ctrl_res.is_err() {
                            return Ok(());
                        }
                        let Some(controller) = controller else {
                            return Ok(());
                        };

                        let still_alive = {
                            let host = host_for_ctrl.borrow();
                            host.host_hwnd == Some(host_hwnd) && host.current_doc.is_some()
                        };
                        if !still_alive {
                            unsafe {
                                let _ = controller.Close();
                            }
                            return Ok(());
                        }

                        if let Ok(webview) = unsafe { controller.CoreWebView2() } {
                            Self::configure_webview(&host_for_ctrl, &controller, &webview);
                            let gen = {
                                let mut host = host_for_ctrl.borrow_mut();
                                host.controller = Some(controller);
                                host.webview = Some(webview);
                                host.sync_controller_bounds();
                                host.active_generation.load(Ordering::Acquire)
                            };
                            Self::navigate_current_document(&host_for_ctrl, gen);
                        }
                        Ok(())
                    },
                ));

                unsafe {
                    let _ = env.CreateCoreWebView2Controller(host_hwnd, &ctrl_handler);
                }
                Ok(())
            },
        ));

        let create_res = unsafe {
            CreateCoreWebView2EnvironmentWithOptions(
                PCWSTR::null(),
                udf_ptr,
                None,
                &env_handler,
            )
        };
        if create_res.is_err() {
            host_rc.borrow_mut().initializing = false;
        }
    }

    fn configure_webview(
        host_rc: &Rc<RefCell<Self>>,
        controller: &ICoreWebView2Controller,
        webview: &ICoreWebView2,
    ) {
        unsafe {
            let _ = controller.SetIsVisible(true);
            if let Ok(settings) = webview.Settings() {
                let _ = settings.SetIsScriptEnabled(false);
                let _ = settings.SetAreDefaultScriptDialogsEnabled(false);
                let _ = settings.SetAreDevToolsEnabled(false);
                let _ = settings.SetIsStatusBarEnabled(false);
                let _ = settings.SetAreHostObjectsAllowed(false);
                let _ = settings.SetIsWebMessageEnabled(true);
            }
            let _ = webview.AddWebResourceRequestedFilter(
                w!("*"),
                COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            );
        }

        // 1. WebResourceRequested: serve in-memory HTML and pre-validated local images; block all else.
        let host_for_res = Rc::clone(host_rc);
        let res_handler = WebResourceRequestedEventHandler::create(Box::new(move |_wv, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let uri = unsafe {
                let Ok(req) = args.Request() else {
                    return Ok(());
                };
                let mut pwstr = PWSTR::null();
                if req.Uri(&mut pwstr).is_err() {
                    return Ok(());
                }
                take_pwstr(pwstr)
            };

            let gen = host_for_res.borrow().active_generation.load(Ordering::Acquire);
            match classify_resource_request(&uri, gen) {
                ResourceRequest::PassThrough => {}
                ResourceRequest::CurrentDocument => {
                    let host = host_for_res.borrow();
                    if let (Some(ref env), Some(ref doc)) = (&host.environment, &host.current_doc) {
                        Self::set_bytes_response(
                            env,
                            &args,
                            200,
                            "OK",
                            "text/html; charset=utf-8",
                            doc.rendered.html.as_bytes(),
                        );
                    } else if let Some(ref env) = host.environment {
                        Self::set_empty_response(env, &args, 404, "Not Found");
                    }
                }
                ResourceRequest::LocalImage { token } => {
                    let mut host = host_for_res.borrow_mut();
                    let asset = host
                        .current_doc
                        .as_ref()
                        .and_then(|d| d.rendered.local_images.get(&token))
                        .cloned();
                    let Some(asset) = asset else {
                        if let Some(ref env) = host.environment {
                            Self::set_empty_response(env, &args, 404, "Not Found");
                        }
                        return Ok(());
                    };
                    let Some(host_hwnd) = host.host_hwnd else {
                        return Ok(());
                    };
                    let Ok(deferral) = (unsafe { args.GetDeferral() }) else {
                        return Ok(());
                    };

                    host.next_image_request_id = host.next_image_request_id.wrapping_add(1);
                    let request_id = host.next_image_request_id;
                    host.pending_images.insert(
                        request_id,
                        PendingImageRequest {
                            generation: gen,
                            args,
                            deferral,
                        },
                    );
                    let active_gen_arc = Arc::clone(&host.active_generation);
                    let worker = host
                        .image_worker
                        .get_or_insert_with(|| ImageDecoderWorker::start(active_gen_arc));
                    let _ = worker.tx.send(ImageJob {
                        request_id,
                        generation: gen,
                        asset,
                        host_hwnd: host_hwnd.0 as usize,
                    });
                }
                ResourceRequest::Block => {
                    let host = host_for_res.borrow();
                    if let Some(ref env) = host.environment {
                        Self::set_empty_response(env, &args, 403, "Forbidden");
                    }
                }
            }
            Ok(())
        }));

        // 2. NavigationStarting: allow current virtual doc & #fragments, route mdlink, shell-open external.
        let host_for_nav = Rc::clone(host_rc);
        let nav_handler = NavigationStartingEventHandler::create(Box::new(move |_wv, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let uri = unsafe {
                let mut pwstr = PWSTR::null();
                if args.Uri(&mut pwstr).is_err() {
                    return Ok(());
                }
                take_pwstr(pwstr)
            };

            let decision = {
                let host = host_for_nav.borrow();
                let gen = host.active_generation.load(Ordering::Acquire);
                let empty = HashMap::new();
                let links = host
                    .current_doc
                    .as_ref()
                    .map(|d| &d.rendered.local_links)
                    .unwrap_or(&empty);
                decide_navigation(&uri, gen, links)
            };

            match decision {
                NavigationDecision::Allow => {}
                NavigationDecision::OpenLocalMarkdown { path, fragment } => {
                    unsafe {
                        let _ = args.SetCancel(true);
                    }
                    let mut host = host_for_nav.borrow_mut();
                    host.pending_local_nav = Some((path, fragment));
                    if let Some(hwnd) = host.host_hwnd {
                        unsafe {
                            let _ = PostMessageW(
                                Some(hwnd),
                                WM_APP_NAVIGATE_LOCAL,
                                WPARAM(0),
                                LPARAM(0),
                            );
                        }
                    }
                }
                NavigationDecision::OpenExternal(external_url) => {
                    unsafe {
                        let _ = args.SetCancel(true);
                    }
                    open_external_url(&external_url);
                }
                NavigationDecision::Cancel => {
                    unsafe {
                        let _ = args.SetCancel(true);
                    }
                }
            }
            Ok(())
        }));

        // 3. NewWindowRequested: never allow popup windows; open external http/https/mailto via shell.
        let new_win_handler = NewWindowRequestedEventHandler::create(Box::new(move |_wv, args| {
            let Some(args) = args else {
                return Ok(());
            };
            unsafe {
                let _ = args.SetHandled(true);
                let mut pwstr = PWSTR::null();
                if args.Uri(&mut pwstr).is_ok() {
                    let uri = take_pwstr(pwstr);
                    if let NavigationDecision::OpenExternal(url) =
                        decide_navigation(&uri, 0, &HashMap::new())
                    {
                        open_external_url(&url);
                    }
                }
            }
            Ok(())
        }));

        // 4. NavigationCompleted: scroll to pending fragment when Mermaid is not delaying layout.
        let host_for_done = Rc::clone(host_rc);
        let done_handler = NavigationCompletedEventHandler::create(Box::new(move |_wv, _args| {
            let (webview, script) = {
                let mut host = host_for_done.borrow_mut();
                let Some(ref mut doc) = host.current_doc else {
                    return Ok(());
                };
                if doc.waiting_for_mermaid {
                    return Ok(());
                }
                let frag = doc.pending_fragment.take();
                let script = frag.as_deref().and_then(scroll_to_fragment_script);
                (host.webview.clone(), script)
            };
            if let (Some(wv), Some(js)) = (webview, script) {
                let js_w = to_wide(&js);
                unsafe {
                    let _ = wv.ExecuteScript(PCWSTR(js_w.as_ptr()), None);
                }
            }
            Ok(())
        }));

        // 5. WebMessageReceived: handle mdCopy, mdBack, and generation-checked mdReady.
        let host_for_msg = Rc::clone(host_rc);
        let msg_handler = WebMessageReceivedEventHandler::create(Box::new(move |_wv, args| {
            let Some(args) = args else {
                return Ok(());
            };
            let json = unsafe {
                let mut pwstr = PWSTR::null();
                if args.WebMessageAsJson(&mut pwstr).is_err() {
                    return Ok(());
                }
                take_pwstr(pwstr)
            };
            let Some(msg) = parse_web_message(&json) else {
                return Ok(());
            };

            match msg {
                WebMessage::Copy { text } => {
                    if let Some(hwnd) = host_for_msg.borrow().host_hwnd {
                        copy_text_to_clipboard(hwnd, &text);
                    }
                }
                WebMessage::Back => {
                    if let Some(hwnd) = host_for_msg.borrow().host_hwnd {
                        unsafe {
                            let _ =
                                PostMessageW(Some(hwnd), WM_APP_NAVIGATE_BACK, WPARAM(0), LPARAM(0));
                        }
                    }
                }
                WebMessage::Ready { generation } => {
                    let (webview, script) = {
                        let mut host = host_for_msg.borrow_mut();
                        let active = host.active_generation.load(Ordering::Acquire);
                        if generation != active.to_string() {
                            return Ok(());
                        }
                        let frag = host
                            .current_doc
                            .as_mut()
                            .and_then(|d| d.pending_fragment.take());
                        let script = frag.as_deref().and_then(scroll_to_fragment_script);
                        (host.webview.clone(), script)
                    };
                    if let (Some(wv), Some(js)) = (webview, script) {
                        let js_w = to_wide(&js);
                        unsafe {
                            let _ = wv.ExecuteScript(PCWSTR(js_w.as_ptr()), None);
                        }
                    }
                }
            }
            Ok(())
        }));

        unsafe {
            let mut token = 0i64;
            let _ = webview.add_WebResourceRequested(&res_handler, &mut token);
            let _ = webview.add_NavigationStarting(&nav_handler, &mut token);
            let _ = webview.add_NewWindowRequested(&new_win_handler, &mut token);
            let _ = webview.add_NavigationCompleted(&done_handler, &mut token);
            let _ = webview.add_WebMessageReceived(&msg_handler, &mut token);
        }
    }

    fn navigate_current_document(host_rc: &Rc<RefCell<Self>>, generation: u64) {
        let (webview, scripts) = {
            let mut host = host_rc.borrow_mut();
            let Some(webview) = host.webview.clone() else {
                return;
            };

            // Remove scripts from the previous render so unused libraries never run on plain docs.
            for id in host.registered_script_ids.drain(..) {
                let id_w = to_wide(&id);
                unsafe {
                    let _ = webview.RemoveScriptToExecuteOnDocumentCreated(PCWSTR(id_w.as_ptr()));
                }
            }

            let Some(ref mut doc) = host.current_doc else {
                return;
            };

            let mut scripts: Vec<String> = Vec::new();
            doc.waiting_for_mermaid = false;

            if doc.rendered.has_mermaid {
                if let Some(mermaid_src) = cached_vendor_script(&MERMAID_JS, "mermaid.min.js") {
                    doc.waiting_for_mermaid = true;
                    scripts.push(mermaid_src.to_string());
                    scripts.push(mermaid_init_script(generation));
                }
            }

            if doc.rendered.has_code_blocks {
                if let Some(hljs_src) = cached_vendor_script(&HLJS_JS, "highlight.min.js") {
                    scripts.push(hljs_src.to_string());
                    scripts.push(highlight_init_script().to_string());
                }
            }

            if doc.rendered.has_copyable_code_blocks {
                scripts.push(copy_code_script().to_string());
            }

            if doc.rendered.has_nav_bar {
                scripts.push(nav_back_script().to_string());
            }

            (webview, scripts)
        };

        for script in scripts {
            let script_w = to_wide(&script);
            let host_for_id = Rc::clone(host_rc);
            let wv_for_stale = webview.clone();
            let handler = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(
                move |res, id| {
                    if res.is_ok() && !id.is_empty() {
                        let mut host = host_for_id.borrow_mut();
                        if host.active_generation.load(Ordering::Acquire) == generation {
                            host.registered_script_ids.push(id);
                        } else {
                            let id_w = to_wide(&id);
                            unsafe {
                                let _ = wv_for_stale
                                    .RemoveScriptToExecuteOnDocumentCreated(PCWSTR(id_w.as_ptr()));
                            }
                        }
                    }
                    Ok(())
                },
            ));
            unsafe {
                let _ = webview.AddScriptToExecuteOnDocumentCreated(
                    PCWSTR(script_w.as_ptr()),
                    &handler,
                );
            }
        }

        let url = preview_document_url(generation);
        let url_w = to_wide(&url);
        unsafe {
            let _ = webview.Navigate(PCWSTR(url_w.as_ptr()));
        }
    }

    fn handle_local_navigation(host_rc: &Rc<RefCell<Self>>) {
        let Some((target_path, fragment)) = host_rc.borrow_mut().pending_local_nav.take() else {
            return;
        };
        let Ok(markdown) = read_markdown_from_path(&target_path) else {
            return;
        };

        let title = target_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Markdown Preview");
        let base_dir = target_path.parent();

        let generation = {
            let mut host = host_rc.borrow_mut();
            // Push previous file onto history ONLY after reading the target succeeded.
            if let Some(prev) = host.current_doc.as_ref().and_then(|d| d.current_file.clone()) {
                host.history.push(prev);
            }
            let can_go_back = !host.history.is_empty();
            let rendered = render(
                &markdown,
                &RenderOptions {
                    title,
                    base_directory: base_dir,
                    link_root: None,
                    can_go_back,
                },
            );
            host.cancel_pending_images();
            let gen = host.active_generation.fetch_add(1, Ordering::AcqRel) + 1;
            host.current_doc = Some(ActiveDocument {
                rendered,
                current_file: Some(target_path),
                pending_fragment: fragment,
                waiting_for_mermaid: false,
            });
            gen
        };

        Self::navigate_current_document(host_rc, generation);
    }

    fn handle_navigate_back(host_rc: &Rc<RefCell<Self>>) {
        let Some(prev_path) = host_rc.borrow_mut().history.pop() else {
            return;
        };
        let Ok(markdown) = read_markdown_from_path(&prev_path) else {
            return;
        };
        let title = prev_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Markdown Preview");
        let base_dir = prev_path.parent();

        let generation = {
            let mut host = host_rc.borrow_mut();
            let can_go_back = !host.history.is_empty();
            let rendered = render(
                &markdown,
                &RenderOptions {
                    title,
                    base_directory: base_dir,
                    link_root: None,
                    can_go_back,
                },
            );
            host.cancel_pending_images();
            let gen = host.active_generation.fetch_add(1, Ordering::AcqRel) + 1;
            host.current_doc = Some(ActiveDocument {
                rendered,
                current_file: Some(prev_path),
                pending_fragment: None,
                waiting_for_mermaid: false,
            });
            gen
        };

        Self::navigate_current_document(host_rc, generation);
    }

    fn drain_completed_images(&mut self) {
        let finished: Vec<CompletedImage> = {
            let Some(ref worker) = self.image_worker else {
                return;
            };
            let Ok(mut queue) = worker.completed.lock() else {
                return;
            };
            queue.drain(..).collect()
        };

        let active_gen = self.active_generation.load(Ordering::Acquire);
        for item in finished {
            let Some(pending) = self.pending_images.remove(&item.request_id) else {
                continue;
            };
            if pending.generation == active_gen && item.generation == active_gen {
                if let Some(ref env) = self.environment {
                    if let Some((bytes, mime)) = item.data {
                        Self::set_bytes_response(env, &pending.args, 200, "OK", &mime, &bytes);
                    } else {
                        Self::set_empty_response(env, &pending.args, 404, "Not Found");
                    }
                }
            } else if let Some(ref env) = self.environment {
                Self::set_empty_response(env, &pending.args, 404, "Not Found");
            }
            unsafe {
                let _ = pending.deferral.Complete();
            }
        }
    }

    fn cancel_pending_images(&mut self) {
        let pending = std::mem::take(&mut self.pending_images);
        for (_, req) in pending {
            if let Some(ref env) = self.environment {
                Self::set_empty_response(env, &req.args, 404, "Not Found");
            }
            unsafe {
                let _ = req.deferral.Complete();
            }
        }
    }

    fn set_bytes_response(
        env: &ICoreWebView2Environment,
        args: &ICoreWebView2WebResourceRequestedEventArgs,
        status: i32,
        reason: &str,
        content_type: &str,
        bytes: &[u8],
    ) {
        let Some(stream) = (unsafe { SHCreateMemStream(Some(bytes)) }) else {
            return;
        };
        let reason_w = to_wide(reason);
        let headers_w = to_wide(&format!(
            "Content-Type: {content_type}\r\nCache-Control: no-store"
        ));
        if let Ok(resp) = unsafe {
            env.CreateWebResourceResponse(
                &stream,
                status,
                PCWSTR(reason_w.as_ptr()),
                PCWSTR(headers_w.as_ptr()),
            )
        } {
            unsafe {
                let _ = args.SetResponse(&resp);
            }
        }
    }

    fn set_empty_response(
        env: &ICoreWebView2Environment,
        args: &ICoreWebView2WebResourceRequestedEventArgs,
        status: i32,
        reason: &str,
    ) {
        let reason_w = to_wide(reason);
        if let Ok(resp) = unsafe {
            env.CreateWebResourceResponse(
                None,
                status,
                PCWSTR(reason_w.as_ptr()),
                w!("Cache-Control: no-store"),
            )
        } {
            unsafe {
                let _ = args.SetResponse(&resp);
            }
        }
    }

    /// Cleanly tears down WebView2, pending deferrals, worker channel, and child host HWND.
    pub fn unload(&mut self) {
        self.active_generation.fetch_add(1, Ordering::AcqRel);
        self.initializing = false;
        self.pending_local_nav = None;
        self.cancel_pending_images();
        self.image_worker = None;
        self.registered_script_ids.clear();
        self.current_doc = None;
        self.history.clear();

        if let Some(controller) = self.controller.take() {
            unsafe {
                let _ = controller.Close();
            }
        }
        self.webview = None;
        self.environment = None;

        if let Some(hwnd) = self.host_hwnd.take() {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

unsafe extern "system" fn host_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = lparam.0 as *const CREATESTRUCTW;
        if !cs.is_null() {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (*cs).lpCreateParams as isize);
        }
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }

    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<WebViewHost>;
    if !ptr.is_null() {
        if msg == WM_NCDESTROY {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Rc::from_raw(ptr));
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        // Borrow an owned Rc clone for the duration of this message so re-entrant destroy stays safe.
        Rc::increment_strong_count(ptr);
        let host_rc = Rc::from_raw(ptr);

        match msg {
            WM_SIZE => {
                host_rc.borrow().sync_controller_bounds();
                return LRESULT(0);
            }
            WM_APP_IMAGE_READY => {
                host_rc.borrow_mut().drain_completed_images();
                return LRESULT(0);
            }
            WM_APP_NAVIGATE_LOCAL => {
                WebViewHost::handle_local_navigation(&host_rc);
                return LRESULT(0);
            }
            WM_APP_NAVIGATE_BACK => {
                WebViewHost::handle_navigate_back(&host_rc);
                return LRESULT(0);
            }
            _ => {}
        }
    }

    DefWindowProcW(hwnd, msg, wparam, lparam)
}
