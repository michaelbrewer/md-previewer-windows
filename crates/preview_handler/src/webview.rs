use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};

use markdown_core::{
    copy_code_script, highlight_init_script, load_image_data, mermaid_init_script,
    nav_back_script, read_markdown_from_path, render, LocalImageAsset, RenderOptions,
    RenderedMarkdown,
};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    CreateCoreWebView2EnvironmentWithOptions, ICoreWebView2, ICoreWebView2Controller,
    ICoreWebView2Deferral, ICoreWebView2Environment, ICoreWebView2EnvironmentOptions,
    ICoreWebView2WebResourceRequestedEventArgs, COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC,
    COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
};
use webview2_com::{
    take_pwstr, AddScriptToExecuteOnDocumentCreatedCompletedHandler,
    CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler,
    WebMessageReceivedEventHandler, WebResourceRequestedEventHandler,
};
use windows::Win32::Foundation::{
    COLORREF, E_FAIL, GlobalFree, HMODULE, HWND, LPARAM, LRESULT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, DrawTextW, EndPaint, FillRect, GetSysColor, GetSysColorBrush, InvalidateRect,
    SetBkMode, SetTextColor, COLOR_WINDOW, COLOR_WINDOWTEXT, DT_LEFT, DT_NOPREFIX, DT_WORDBREAK,
    HBRUSH, PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Diagnostics::Debug::OutputDebugStringW;
use windows::Win32::System::Environment::SetCurrentDirectoryW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::Shell::{
    FOLDERID_LocalAppDataLow, SHCreateMemStream, SHGetKnownFolderPath, ShellExecuteW,
    KNOWN_FOLDER_FLAG,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetParent, GetWindowLongPtrW,
    IsWindow, PostMessageW, RegisterClassW, SetParent, SetWindowLongPtrW, SetWindowPos,
    SetWindowTextW, ShowWindowAsync, UnregisterClassW, CREATESTRUCTW, GWLP_USERDATA, HWND_MESSAGE,
    SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, SW_SHOWNORMAL, WM_APP, WM_NCCREATE, WM_NCDESTROY,
    WM_PAINT, WM_SIZE, WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_NOPARENTNOTIFY,
    WS_VISIBLE,
};
use windows_core::{w, PCWSTR, PWSTR};

use crate::navigation::{
    classify_resource_request, decide_navigation, parse_web_message, preview_document_url,
    scroll_to_fragment_script, NavigationDecision, NavigationHistory, ResourceRequest, WebMessage,
};
use crate::{assets_dir, dll_path, module_handle, ObjectGuard};

const HOST_WINDOW_CLASS: PCWSTR = w!("MDPreviewerWebView2Host");
const DISPATCHER_WINDOW_CLASS: PCWSTR = w!("MDPreviewerDispatcher");
const WM_APP_IMAGE_READY: u32 = WM_APP + 1;
const WM_APP_NAVIGATE_LOCAL: u32 = WM_APP + 2;
const WM_APP_NAVIGATE_BACK: u32 = WM_APP + 3;
const WM_APP_START_PREVIEW: u32 = WM_APP + 4;
const WM_APP_SYNC_BOUNDS: u32 = WM_APP + 5;
const WM_APP_TEARDOWN: u32 = WM_APP + 6;
const WM_APP_DESTROY_DISPATCHER: u32 = WM_APP + 7;
const WM_APP_FOCUS: u32 = WM_APP + 8;

static HOST_CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);
static DISPATCHER_CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);
static MERMAID_JS: OnceLock<Option<String>> = OnceLock::new();
static HLJS_JS: OnceLock<Option<String>> = OnceLock::new();

#[cfg(feature = "test-hooks")]
thread_local! {
    static TEST_HOOK_STATE: RefCell<(Option<ICoreWebView2>, u64)> = const { RefCell::new((None, 0)) };
}

#[cfg(feature = "test-hooks")]
pub(crate) fn test_get_state(
    out_webview: *mut *mut c_void,
    out_ready_gen: *mut u64,
) -> windows_core::HRESULT {
    use windows::Win32::Foundation::S_OK;
    use windows_core::Interface;

    TEST_HOOK_STATE.with(|slot| {
        let state = slot.borrow();
        if !out_ready_gen.is_null() {
            unsafe { *out_ready_gen = state.1 };
        }
        if !out_webview.is_null() {
            let ptr = state
                .0
                .as_ref()
                .map(|wv| wv.clone().into_raw())
                .unwrap_or(std::ptr::null_mut());
            unsafe { *out_webview = ptr };
        }
    });
    S_OK
}

pub fn unregister_host_window_class(hinst: HMODULE) {
    if HOST_CLASS_REGISTERED.swap(false, Ordering::AcqRel) {
        unsafe {
            let _ = UnregisterClassW(HOST_WINDOW_CLASS, Some(hinst.into()));
        }
    }
    if DISPATCHER_CLASS_REGISTERED.swap(false, Ordering::AcqRel) {
        unsafe {
            let _ = UnregisterClassW(DISPATCHER_WINDOW_CLASS, Some(hinst.into()));
        }
    }
}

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

/// Resolves `%USERPROFILE%\AppData\LocalLow\MDPreviewer` (Low-IL writable for `prevhost.exe`).
fn local_low_app_dir() -> Option<PathBuf> {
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

    let dir = base.join("MDPreviewer");
    let _ = std::fs::create_dir_all(&dir);
    Some(dir)
}

/// Writes a WebView2/host failure diagnostic strictly to the Windows debugger output (`OutputDebugStringW`).
/// Never writes files to disk and never logs user file paths.
fn debug_log(msg: &str) {
    let line = format!("[MDPreviewer pid={}] {msg}\r\n", std::process::id());
    let wide = to_wide(&line);
    unsafe {
        OutputDebugStringW(PCWSTR(wide.as_ptr()));
    }
}

/// Resets `prevhost.exe` working directory to a Low-IL / AppContainer-accessible folder
/// (`LocalLow\MDPreviewer`, falling back to the DLL install directory) so Explorer folders are
/// never locked and Chromium's sandboxed child processes do not inherit an inaccessible CWD.
fn reset_cwd_for_webview2() {
    let target = local_low_app_dir()
        .or_else(|| dll_path().and_then(|p| p.parent().map(|d| d.to_path_buf())));
    if let Some(dir) = target {
        let wide = to_wide(&dir.to_string_lossy());
        let _ = unsafe { SetCurrentDirectoryW(PCWSTR(wide.as_ptr())) };
    }
}

/// Resolves `%USERPROFILE%\AppData\LocalLow\MDPreviewer\WebView2` (Low-IL writable for `prevhost.exe`).
fn webview2_user_data_folder() -> Option<PathBuf> {
    let udf = local_low_app_dir()?.join("WebView2");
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

        if SetClipboardData(
            CF_UNICODETEXT.0 as u32,
            Some(windows::Win32::Foundation::HANDLE(hmem.0)),
        )
        .is_err()
        {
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
        let thread_guard = ObjectGuard::new();

        if std::thread::Builder::new()
            .name("md-image-loader".to_string())
            .spawn(move || {
                // Keep the DLL locked in memory until this worker thread exits.
                let _guard = thread_guard;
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
                            let _ =
                                PostMessageW(Some(hwnd), WM_APP_IMAGE_READY, WPARAM(0), LPARAM(0));
                        }
                    }
                }
            })
            .is_err()
        {
            // Spawn failed: `rx` was dropped above so `tx.send` returns `Err` cleanly.
        }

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

/// Owns the message-only dispatcher HWND, child host HWND, WebView2 environment/controller,
/// script registrations, and navigation state.
///
/// Always accessed on the STA UI thread of `prevhost.exe`, and NEVER kept borrowed across
/// Win32/COM calls. All cross-process HWND operations (creating, moving, or destroying the child
/// window parented to File Explorer) and WebView2 initialization are deferred via `PostMessageW`
/// to `dispatcher_hwnd` (`HWND_MESSAGE`) so `IPreviewHandler` COM calls return `S_OK` immediately
/// and cannot deadlock `explorer.exe`.
pub struct WebViewHost {
    _guard: ObjectGuard,
    dispatcher_hwnd: Option<HWND>,
    parent_hwnd: Option<HWND>,
    host_hwnd: Option<HWND>,
    rect: RECT,
    environment: Option<ICoreWebView2Environment>,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    initializing: bool,
    active_init_id: u64,
    active_generation: Arc<AtomicU64>,
    registered_script_id: Option<String>,
    current_doc: Option<ActiveDocument>,
    history: NavigationHistory,
    next_image_request_id: u64,
    pending_images: HashMap<u64, PendingImageRequest>,
    image_worker: Option<ImageDecoderWorker>,
    pending_local_nav: Option<(PathBuf, Option<String>)>,
    pending_teardown: Vec<(Option<ICoreWebView2Controller>, Option<HWND>)>,
    error_message: Option<String>,
}

impl WebViewHost {
    pub fn new() -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            _guard: ObjectGuard::new(),
            dispatcher_hwnd: None,
            parent_hwnd: None,
            host_hwnd: None,
            rect: RECT::default(),
            environment: None,
            controller: None,
            webview: None,
            initializing: false,
            active_init_id: 0,
            active_generation: Arc::new(AtomicU64::new(0)),
            registered_script_id: None,
            current_doc: None,
            history: NavigationHistory::default(),
            next_image_request_id: 0,
            pending_images: HashMap::new(),
            image_worker: None,
            pending_local_nav: None,
            pending_teardown: Vec::new(),
            error_message: None,
        }))
    }

    pub fn host_hwnd(&self) -> Option<HWND> {
        self.host_hwnd
    }

    fn ensure_dispatcher_window(host_rc: &Rc<RefCell<Self>>) -> windows_core::Result<HWND> {
        if let Some(existing) = host_rc.borrow().dispatcher_hwnd {
            return Ok(existing);
        }

        let hinst = module_handle();
        if !DISPATCHER_CLASS_REGISTERED.load(Ordering::Acquire) {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(dispatcher_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: DISPATCHER_WINDOW_CLASS,
                ..WNDCLASSW::default()
            };
            unsafe {
                RegisterClassW(&wc);
            }
            DISPATCHER_CLASS_REGISTERED.store(true, Ordering::Release);
        }

        let create_param = (host_rc as *const Rc<RefCell<Self>>) as *const c_void;
        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                DISPATCHER_WINDOW_CLASS,
                w!(""),
                Default::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(hinst.into()),
                Some(create_param),
            )
        }?;
        if hwnd.0.is_null() {
            return Err(E_FAIL.into());
        }

        host_rc.borrow_mut().dispatcher_hwnd = Some(hwnd);
        Ok(hwnd)
    }

    fn resolve_bounds(parent: HWND, rect: RECT) -> RECT {
        if rect.right > rect.left && rect.bottom > rect.top {
            return rect;
        }
        let mut client = RECT::default();
        if unsafe { GetClientRect(parent, &mut client) }.is_ok()
            && client.right > client.left
            && client.bottom > client.top
        {
            return client;
        }
        RECT {
            left: rect.left,
            top: rect.top,
            right: rect.left + 1,
            bottom: rect.top + 1,
        }
    }

    pub fn set_window_bounds(host_rc: &Rc<RefCell<Self>>, parent: HWND, rect: RECT) {
        let disp = {
            let mut host = host_rc.borrow_mut();
            host.parent_hwnd = Some(parent);
            host.rect = rect;
            host.dispatcher_hwnd
        };
        if let Some(disp) = disp {
            unsafe {
                let _ = PostMessageW(Some(disp), WM_APP_SYNC_BOUNDS, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn set_rect(host_rc: &Rc<RefCell<Self>>, rect: RECT) {
        let disp = {
            let mut host = host_rc.borrow_mut();
            host.rect = rect;
            host.dispatcher_hwnd
        };
        if let Some(disp) = disp {
            unsafe {
                let _ = PostMessageW(Some(disp), WM_APP_SYNC_BOUNDS, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn focus(host_rc: &Rc<RefCell<Self>>) {
        let disp = host_rc.borrow().dispatcher_hwnd;
        if let Some(disp) = disp {
            unsafe {
                let _ = PostMessageW(Some(disp), WM_APP_FOCUS, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn apply_focus(host_rc: &Rc<RefCell<Self>>) {
        let (controller, hwnd) = {
            let host = host_rc.borrow();
            (host.controller.clone(), host.host_hwnd)
        };
        if let Some(controller) = controller {
            unsafe {
                let _ = controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
            }
        } else if let Some(hwnd) = hwnd {
            unsafe {
                let _ = SetFocus(Some(hwnd));
            }
        }
    }

    fn apply_bounds(host_rc: &Rc<RefCell<Self>>) {
        let (parent, rect, hwnd, controller) = {
            let host = host_rc.borrow();
            (
                host.parent_hwnd,
                host.rect,
                host.host_hwnd,
                host.controller.clone(),
            )
        };
        let (Some(parent), Some(hwnd)) = (parent, hwnd) else {
            return;
        };
        if !unsafe { IsWindow(Some(parent)) }.as_bool() {
            return;
        }
        let resolved = Self::resolve_bounds(parent, rect);
        let width = (resolved.right - resolved.left).max(1);
        let height = (resolved.bottom - resolved.top).max(1);
        unsafe {
            if GetParent(hwnd).ok() != Some(parent) {
                let _ = SetParent(hwnd, Some(parent));
            }
            let _ = SetWindowPos(
                hwnd,
                None,
                resolved.left,
                resolved.top,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        if let Some(controller) = controller {
            let bounds = RECT {
                left: 0,
                top: 0,
                right: width,
                bottom: height,
            };
            unsafe {
                let _ = controller.SetBounds(bounds);
            }
        }
    }

    fn sync_controller_bounds(host_rc: &Rc<RefCell<Self>>) {
        let Ok(host) = host_rc.try_borrow() else {
            return;
        };
        let (Some(hwnd), Some(controller)) = (host.host_hwnd, host.controller.clone()) else {
            return;
        };
        drop(host);

        let mut client = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut client) }.is_ok() {
            unsafe {
                let _ = controller.SetBounds(client);
            }
        }
    }

    fn set_dispatcher_status(host_rc: &Rc<RefCell<Self>>, status: &str) {
        let disp = host_rc.borrow().dispatcher_hwnd;
        if let Some(disp) = disp {
            let wide = to_wide(status);
            unsafe {
                let _ = SetWindowTextW(disp, PCWSTR(wide.as_ptr()));
            }
        }
    }

    fn set_error_message(host_rc: &Rc<RefCell<Self>>, msg: String) {
        debug_log(&msg);
        Self::set_dispatcher_status(host_rc, &msg);
        let wide = to_wide(&msg);
        let hwnd = {
            let mut host = host_rc.borrow_mut();
            host.error_message = Some(msg);
            host.host_hwnd
        };
        if let Some(hwnd) = hwnd {
            unsafe {
                let _ = SetWindowTextW(hwnd, PCWSTR(wide.as_ptr()));
                let _ = InvalidateRect(Some(hwnd), None, true);
            }
        }
    }

    fn ensure_host_window(
        host_rc: &Rc<RefCell<Self>>,
        parent: HWND,
        rect: RECT,
    ) -> windows_core::Result<HWND> {
        if let Some(existing) = host_rc.borrow().host_hwnd {
            Self::apply_bounds(host_rc);
            return Ok(existing);
        }

        if !unsafe { IsWindow(Some(parent)) }.as_bool() {
            return Err(E_FAIL.into());
        }

        let hinst = module_handle();
        if !HOST_CLASS_REGISTERED.load(Ordering::Acquire) {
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
            HOST_CLASS_REGISTERED.store(true, Ordering::Release);
        }

        // Pass a borrowed pointer to `host_rc`; `WM_NCCREATE` creates the single owned `Rc::into_raw`
        // clone stored in `GWLP_USERDATA` and released exactly once in `WM_NCDESTROY`.
        let create_param = (host_rc as *const Rc<RefCell<Self>>) as *const c_void;
        let resolved = Self::resolve_bounds(parent, rect);
        let width = (resolved.right - resolved.left).max(1);
        let height = (resolved.bottom - resolved.top).max(1);

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOPARENTNOTIFY,
                HOST_WINDOW_CLASS,
                w!(""),
                WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN | WS_CLIPSIBLINGS,
                resolved.left,
                resolved.top,
                width,
                height,
                Some(parent),
                None,
                Some(hinst.into()),
                Some(create_param),
            )
        }?;
        if hwnd.0.is_null() {
            return Err(E_FAIL.into());
        }

        {
            let mut h = host_rc.borrow_mut();
            h.host_hwnd = Some(hwnd);
            h.rect = resolved;
        }
        Ok(hwnd)
    }

    /// Queues a preview inside `parent` at `rect` and returns immediately so Explorer's UI thread
    /// is never blocked on cross-process window creation or WebView2 startup.
    pub fn show_document(
        host_rc: &Rc<RefCell<Self>>,
        parent: HWND,
        rect: RECT,
        rendered: RenderedMarkdown,
        current_file: Option<PathBuf>,
        clear_history: bool,
    ) -> windows_core::Result<()> {
        let disp = Self::ensure_dispatcher_window(host_rc)?;
        Self::cancel_pending_images(host_rc);

        {
            let mut host = host_rc.borrow_mut();
            host.parent_hwnd = Some(parent);
            host.rect = rect;
            host.error_message = None;
            if clear_history {
                host.history.clear();
            }
            host.active_generation.fetch_add(1, Ordering::AcqRel);
            host.current_doc = Some(ActiveDocument {
                rendered,
                current_file,
                pending_fragment: None,
                waiting_for_mermaid: false,
            });
        }

        Self::set_dispatcher_status(host_rc, "posted_start_preview");
        unsafe {
            let _ = PostMessageW(Some(disp), WM_APP_START_PREVIEW, WPARAM(0), LPARAM(0));
        }
        Ok(())
    }

    fn start_preview_async(host_rc: &Rc<RefCell<Self>>) {
        Self::set_dispatcher_status(host_rc, "entered_start_preview");
        Self::drain_pending_teardown(host_rc);

        let (parent, rect, generation, has_doc, has_webview, initializing) = {
            let host = host_rc.borrow();
            (
                host.parent_hwnd,
                host.rect,
                host.active_generation.load(Ordering::Acquire),
                host.current_doc.is_some(),
                host.webview.is_some(),
                host.initializing,
            )
        };
        if !has_doc {
            Self::set_dispatcher_status(host_rc, "no_doc");
            return;
        }
        let Some(parent) = parent else {
            Self::set_dispatcher_status(host_rc, "no_parent");
            return;
        };

        let host_hwnd = match Self::ensure_host_window(host_rc, parent, rect) {
            Ok(hwnd) => hwnd,
            Err(err) => {
                let msg = format!("ensure_host_window failed: {err}");
                debug_log(&msg);
                Self::set_dispatcher_status(host_rc, &msg);
                return;
            }
        };
        Self::set_dispatcher_status(host_rc, "host_hwnd_created");
        unsafe {
            let _ = SetWindowTextW(host_hwnd, w!(""));
        }

        if has_webview {
            Self::navigate_current_document(host_rc, generation);
        } else if !initializing {
            Self::set_dispatcher_status(host_rc, "calling_init_webview2");
            Self::init_webview2(host_rc, host_hwnd);
        }
    }

    fn init_webview2(host_rc: &Rc<RefCell<Self>>, host_hwnd: HWND) {
        let my_init_id = {
            let mut host = host_rc.borrow_mut();
            host.initializing = true;
            host.active_init_id = host.active_init_id.wrapping_add(1);
            host.active_init_id
        };

        reset_cwd_for_webview2();
        let udf_wide = webview2_user_data_folder().map(|p| to_wide(&p.to_string_lossy()));
        let udf_ptr = udf_wide
            .as_ref()
            .map(|w| PCWSTR(w.as_ptr()))
            .unwrap_or(PCWSTR::null());

        // Block live DNS resolution and disable GPU compositing.
        // shortcut: disables WebView2 GPU compositing so Low-IL prevhost.exe and virtual GPUs (UTM/RDP) never blank or stall; revisit if native HiDPI scrolling feels slow.
        let browser_args = r#"--host-resolver-rules="MAP * ~NOTFOUND" --disable-gpu"#.to_string();
        let env_opts = CoreWebView2EnvironmentOptions::default();
        unsafe {
            env_opts.set_additional_browser_arguments(browser_args);
        }
        let env_opts: ICoreWebView2EnvironmentOptions = env_opts.into();

        let host_for_env = Rc::clone(host_rc);
        let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
            move |result, env| {
                // Ignore cancelled or superseded init callbacks without touching the new host state.
                let is_current = {
                    let host = host_for_env.borrow();
                    host.active_init_id == my_init_id && host.host_hwnd == Some(host_hwnd)
                };
                if !is_current {
                    return Ok(());
                }

                if let Err(err) = result {
                    host_for_env.borrow_mut().initializing = false;
                    Self::set_error_message(
                        &host_for_env,
                        format!("MD Previewer: WebView2 environment failed ({err})."),
                    );
                    return Ok(());
                }
                let Some(env) = env else {
                    host_for_env.borrow_mut().initializing = false;
                    Self::set_error_message(
                        &host_for_env,
                        "MD Previewer: WebView2 environment returned null.".to_string(),
                    );
                    return Ok(());
                };

                host_for_env.borrow_mut().environment = Some(env.clone());

                let host_for_ctrl = Rc::clone(&host_for_env);
                let env_for_ctrl = env.clone();
                let ctrl_handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
                    move |ctrl_res, controller| {
                        let is_current = {
                            let mut host = host_for_ctrl.borrow_mut();
                            if host.active_init_id != my_init_id
                                || host.host_hwnd != Some(host_hwnd)
                            {
                                false
                            } else {
                                host.initializing = false;
                                true
                            }
                        };
                        if !is_current {
                            if let Some(controller) = controller {
                                unsafe {
                                    let _ = controller.Close();
                                }
                            }
                            return Ok(());
                        }

                        if let Err(err) = ctrl_res {
                            Self::set_error_message(
                                &host_for_ctrl,
                                format!("MD Previewer: WebView2 controller failed ({err})."),
                            );
                            return Ok(());
                        }
                        let Some(controller) = controller else {
                            Self::set_error_message(
                                &host_for_ctrl,
                                "MD Previewer: WebView2 controller returned null.".to_string(),
                            );
                            return Ok(());
                        };

                        if host_for_ctrl.borrow().current_doc.is_none() {
                            unsafe {
                                let _ = controller.Close();
                            }
                            return Ok(());
                        }

                        match unsafe { controller.CoreWebView2() } {
                            Ok(webview) => {
                                Self::configure_webview(
                                    &host_for_ctrl,
                                    &env_for_ctrl,
                                    &controller,
                                    &webview,
                                );
                                #[cfg(feature = "test-hooks")]
                                TEST_HOOK_STATE.with(|slot| {
                                    slot.borrow_mut().0 = Some(webview.clone());
                                });
                                let gen = {
                                    let mut host = host_for_ctrl.borrow_mut();
                                    host.controller = Some(controller);
                                    host.webview = Some(webview);
                                    host.error_message = None;
                                    host.active_generation.load(Ordering::Acquire)
                                };
                                unsafe {
                                    let _ = SetWindowTextW(host_hwnd, w!(""));
                                }
                                Self::set_dispatcher_status(&host_for_ctrl, "webview2_ready");
                                Self::apply_bounds(&host_for_ctrl);
                                Self::navigate_current_document(&host_for_ctrl, gen);
                            }
                            Err(err) => {
                                unsafe {
                                    let _ = controller.Close();
                                }
                                Self::set_error_message(
                                    &host_for_ctrl,
                                    format!("MD Previewer: CoreWebView2 failed ({err})."),
                                );
                            }
                        }
                        Ok(())
                    },
                ));

                if let Err(err) =
                    unsafe { env.CreateCoreWebView2Controller(host_hwnd, &ctrl_handler) }
                {
                    let still_current = {
                        let mut host = host_for_env.borrow_mut();
                        if host.active_init_id == my_init_id && host.host_hwnd == Some(host_hwnd) {
                            host.initializing = false;
                            true
                        } else {
                            false
                        }
                    };
                    if still_current {
                        Self::set_error_message(
                            &host_for_env,
                            format!("MD Previewer: CreateCoreWebView2Controller failed ({err})."),
                        );
                    }
                }
                Ok(())
            },
        ));

        let create_res = unsafe {
            CreateCoreWebView2EnvironmentWithOptions(
                PCWSTR::null(),
                udf_ptr,
                &env_opts,
                &env_handler,
            )
        };
        if let Err(err) = create_res {
            let still_current = {
                let mut host = host_rc.borrow_mut();
                if host.active_init_id == my_init_id && host.host_hwnd == Some(host_hwnd) {
                    host.initializing = false;
                    true
                } else {
                    false
                }
            };
            if still_current {
                Self::set_error_message(
                    host_rc,
                    format!("MD Previewer: WebView2 Runtime unavailable ({err})."),
                );
            }
        }
    }

    fn is_active_webview(host: &WebViewHost, sender: &Option<ICoreWebView2>) -> bool {
        host.webview.is_some() && host.webview.as_ref() == sender.as_ref()
    }

    fn configure_webview(
        host_rc: &Rc<RefCell<Self>>,
        env: &ICoreWebView2Environment,
        controller: &ICoreWebView2Controller,
        webview: &ICoreWebView2,
    ) {
        unsafe {
            let _ = controller.SetIsVisible(true);
            if let Ok(settings) = webview.Settings() {
                // Keep IsScriptEnabled(true) so host-injected Mermaid/Highlight.js/Copy/Back
                // event listeners and timers work in Blink; page `<script>` and inline `on*`
                // handlers are blocked by our strict HTML sanitizer + `default-src 'none'` CSP.
                let _ = settings.SetIsScriptEnabled(true);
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
        let env_for_res = env.clone();
        let res_handler = WebResourceRequestedEventHandler::create(Box::new(move |wv, args| {
            let Some(args) = args else {
                return Ok(());
            };
            if !Self::is_active_webview(&host_for_res.borrow(), &wv) {
                Self::set_empty_response(&env_for_res, &args, 403, "Forbidden");
                return Ok(());
            }

            let uri = unsafe {
                let Ok(req) = args.Request() else {
                    Self::set_empty_response(&env_for_res, &args, 403, "Forbidden");
                    return Ok(());
                };
                let mut pwstr = PWSTR::null();
                if req.Uri(&mut pwstr).is_err() {
                    Self::set_empty_response(&env_for_res, &args, 403, "Forbidden");
                    return Ok(());
                }
                take_pwstr(pwstr)
            };

            let gen = host_for_res.borrow().active_generation.load(Ordering::Acquire);
            match classify_resource_request(&uri, gen) {
                ResourceRequest::PassThrough => {}
                ResourceRequest::CurrentDocument => {
                    let html_bytes = {
                        let host = host_for_res.borrow();
                        host.current_doc
                            .as_ref()
                            .map(|d| d.rendered.html.as_bytes().to_vec())
                    };
                    if let Some(bytes) = html_bytes {
                        Self::set_bytes_response(
                            &env_for_res,
                            &args,
                            200,
                            "OK",
                            "text/html; charset=utf-8",
                            &bytes,
                        );
                    } else {
                        Self::set_empty_response(&env_for_res, &args, 404, "Not Found");
                    }
                }
                ResourceRequest::LocalImage { token } => {
                    let (asset, target_hwnd) = {
                        let host = host_for_res.borrow();
                        let asset = host
                            .current_doc
                            .as_ref()
                            .and_then(|d| d.rendered.local_images.get(&token))
                            .cloned();
                        (asset, host.dispatcher_hwnd)
                    };
                    let (Some(asset), Some(target_hwnd)) = (asset, target_hwnd) else {
                        Self::set_empty_response(&env_for_res, &args, 404, "Not Found");
                        return Ok(());
                    };
                    let Ok(deferral) = (unsafe { args.GetDeferral() }) else {
                        Self::set_empty_response(&env_for_res, &args, 500, "Internal Error");
                        return Ok(());
                    };

                    let send_result = {
                        let mut host = host_for_res.borrow_mut();
                        host.next_image_request_id = host.next_image_request_id.wrapping_add(1);
                        let request_id = host.next_image_request_id;
                        host.pending_images.insert(
                            request_id,
                            PendingImageRequest {
                                generation: gen,
                                args: args.clone(),
                                deferral: deferral.clone(),
                            },
                        );
                        let active_gen_arc = Arc::clone(&host.active_generation);
                        let worker = host
                            .image_worker
                            .get_or_insert_with(|| ImageDecoderWorker::start(active_gen_arc));
                        let res = worker.tx.send(ImageJob {
                            request_id,
                            generation: gen,
                            asset,
                            host_hwnd: target_hwnd.0 as usize,
                        });
                        if res.is_err() {
                            host.pending_images.remove(&request_id);
                        }
                        res
                    };

                    if send_result.is_err() {
                        Self::set_empty_response(&env_for_res, &args, 404, "Not Found");
                        unsafe {
                            let _ = deferral.Complete();
                        }
                    }
                }
                ResourceRequest::Block => {
                    Self::set_empty_response(&env_for_res, &args, 403, "Forbidden");
                }
            }
            Ok(())
        }));

        // 2. NavigationStarting: allow current virtual doc & #fragments, route mdlink, shell-open external.
        let host_for_nav = Rc::clone(host_rc);
        let nav_handler = NavigationStartingEventHandler::create(Box::new(move |wv, args| {
            let Some(args) = args else {
                return Ok(());
            };
            if !Self::is_active_webview(&host_for_nav.borrow(), &wv) {
                unsafe {
                    let _ = args.SetCancel(true);
                }
                return Ok(());
            }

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
                    let disp = {
                        let mut host = host_for_nav.borrow_mut();
                        host.pending_local_nav = Some((path, fragment));
                        host.dispatcher_hwnd
                    };
                    if let Some(disp) = disp {
                        unsafe {
                            let _ = PostMessageW(
                                Some(disp),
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
        let done_handler = NavigationCompletedEventHandler::create(Box::new(move |wv, _args| {
            let (webview, script) = {
                let mut host = host_for_done.borrow_mut();
                if !Self::is_active_webview(&host, &wv) {
                    return Ok(());
                }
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
        let msg_handler = WebMessageReceivedEventHandler::create(Box::new(move |wv, args| {
            let Some(args) = args else {
                return Ok(());
            };
            if !Self::is_active_webview(&host_for_msg.borrow(), &wv) {
                return Ok(());
            }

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
                    let hwnd = {
                        let host = host_for_msg.borrow();
                        host.host_hwnd.or(host.dispatcher_hwnd)
                    };
                    if let Some(hwnd) = hwnd {
                        copy_text_to_clipboard(hwnd, &text);
                    }
                }
                WebMessage::Back => {
                    let disp = host_for_msg.borrow().dispatcher_hwnd;
                    if let Some(disp) = disp {
                        unsafe {
                            let _ =
                                PostMessageW(Some(disp), WM_APP_NAVIGATE_BACK, WPARAM(0), LPARAM(0));
                        }
                    }
                }
                WebMessage::Ready { generation } => {
                    let (webview, script) = {
                        let mut host = host_for_msg.borrow_mut();
                        if !Self::is_active_webview(&host, &wv) {
                            return Ok(());
                        }
                        let active = host.active_generation.load(Ordering::Acquire);
                        if generation != active.to_string() {
                            return Ok(());
                        }
                        #[cfg(feature = "test-hooks")]
                        TEST_HOOK_STATE.with(|slot| {
                            slot.borrow_mut().1 = active;
                        });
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
        let (webview, old_script_id, combined_script) = {
            let mut host = host_rc.borrow_mut();
            let Some(webview) = host.webview.clone() else {
                return;
            };
            let old_script_id = host.registered_script_id.take();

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

            let combined = if scripts.is_empty() {
                None
            } else {
                Some(scripts.join("\n;\n"))
            };
            (webview, old_script_id, combined)
        };

        if let Some(old_id) = old_script_id {
            let id_w = to_wide(&old_id);
            unsafe {
                let _ = webview.RemoveScriptToExecuteOnDocumentCreated(PCWSTR(id_w.as_ptr()));
            }
        }

        let Some(combined_script) = combined_script else {
            let url = preview_document_url(generation);
            let url_w = to_wide(&url);
            unsafe {
                let _ = webview.Navigate(PCWSTR(url_w.as_ptr()));
            }
            return;
        };

        // Register all document scripts in a single call and invoke `Navigate()` inside the
        // completion callback so the new document never races script registration.
        let script_w = to_wide(&combined_script);
        let host_for_cb = Rc::clone(host_rc);
        let wv_for_cb = webview.clone();
        let handler = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(
            move |res, id| {
                let should_navigate = {
                    let mut host = host_for_cb.borrow_mut();
                    if host.active_generation.load(Ordering::Acquire) != generation {
                        false
                    } else {
                        if res.is_ok() && !id.is_empty() {
                            host.registered_script_id = Some(id.clone());
                        } else if let Some(ref mut doc) = host.current_doc {
                            doc.waiting_for_mermaid = false;
                        }
                        true
                    }
                };

                if !should_navigate {
                    if res.is_ok() && !id.is_empty() {
                        let id_w = to_wide(&id);
                        unsafe {
                            let _ = wv_for_cb
                                .RemoveScriptToExecuteOnDocumentCreated(PCWSTR(id_w.as_ptr()));
                        }
                    }
                    return Ok(());
                }

                let url = preview_document_url(generation);
                let url_w = to_wide(&url);
                unsafe {
                    let _ = wv_for_cb.Navigate(PCWSTR(url_w.as_ptr()));
                }
                Ok(())
            },
        ));

        if unsafe {
            webview.AddScriptToExecuteOnDocumentCreated(PCWSTR(script_w.as_ptr()), &handler)
        }
        .is_err()
        {
            if let Some(ref mut doc) = host_rc.borrow_mut().current_doc {
                doc.waiting_for_mermaid = false;
            }
            let url = preview_document_url(generation);
            let url_w = to_wide(&url);
            unsafe {
                let _ = webview.Navigate(PCWSTR(url_w.as_ptr()));
            }
        }
    }

    fn open_local_file(
        host_rc: &Rc<RefCell<Self>>,
        target_path: PathBuf,
        fragment: Option<String>,
        push_current_to_history: bool,
    ) {
        let Ok(markdown) = read_markdown_from_path(&target_path) else {
            return;
        };
        let title = target_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Markdown Preview");
        let base_dir = target_path.parent();

        Self::cancel_pending_images(host_rc);

        let generation = {
            let mut host = host_rc.borrow_mut();
            if push_current_to_history {
                // Push previous file onto history ONLY after reading the target succeeded.
                if let Some(prev) = host.current_doc.as_ref().and_then(|d| d.current_file.clone()) {
                    host.history.push(prev);
                }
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

    fn drain_completed_images(host_rc: &Rc<RefCell<Self>>) {
        let (env, active_gen, ready_items) = {
            let mut host = host_rc.borrow_mut();
            let finished: Vec<CompletedImage> = match host.image_worker.as_ref() {
                Some(worker) => match worker.completed.lock() {
                    Ok(mut q) => q.drain(..).collect(),
                    Err(_) => return,
                },
                None => return,
            };
            let env = host.environment.clone();
            let active_gen = host.active_generation.load(Ordering::Acquire);
            let mut ready = Vec::with_capacity(finished.len());
            for item in finished {
                if let Some(pending) = host.pending_images.remove(&item.request_id) {
                    ready.push((pending, item));
                }
            }
            (env, active_gen, ready)
        };

        for (pending, item) in ready_items {
            if let Some(ref env) = env {
                if pending.generation == active_gen && item.generation == active_gen {
                    if let Some((bytes, mime)) = item.data {
                        Self::set_bytes_response(env, &pending.args, 200, "OK", &mime, &bytes);
                    } else {
                        Self::set_empty_response(env, &pending.args, 404, "Not Found");
                    }
                } else {
                    Self::set_empty_response(env, &pending.args, 404, "Not Found");
                }
            }
            unsafe {
                let _ = pending.deferral.Complete();
            }
        }
    }

    fn cancel_pending_images(host_rc: &Rc<RefCell<Self>>) {
        let (env, pending) = {
            let mut host = host_rc.borrow_mut();
            (
                host.environment.clone(),
                std::mem::take(&mut host.pending_images),
            )
        };
        for (_, req) in pending {
            if let Some(ref env) = env {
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
            Self::set_empty_response(env, args, 500, "Internal Error");
            return;
        };
        let reason_w = to_wide(reason);
        let headers_w = to_wide(&format!(
            "Content-Type: {content_type}\r\nCache-Control: no-store"
        ));
        match unsafe {
            env.CreateWebResourceResponse(
                &stream,
                status,
                PCWSTR(reason_w.as_ptr()),
                PCWSTR(headers_w.as_ptr()),
            )
        } {
            Ok(resp) => unsafe {
                let _ = args.SetResponse(&resp);
            },
            Err(_) => Self::set_empty_response(env, args, 500, "Internal Error"),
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

    fn drain_pending_teardown(host_rc: &Rc<RefCell<Self>>) {
        let items = {
            let mut host = host_rc.borrow_mut();
            std::mem::take(&mut host.pending_teardown)
        };
        for (controller, hwnd) in items {
            if let Some(controller) = controller {
                unsafe {
                    let _ = controller.Close();
                }
            }
            if let Some(hwnd) = hwnd {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
    }

    /// Non-blocking preview teardown called from `IPreviewHandler::Unload`.
    /// Immediately cancels active document/deferrals and hides the child HWND, deferring
    /// `controller.Close()` and `DestroyWindow(host_hwnd)` onto the message-only dispatcher so
    /// `Unload()` returns `S_OK` to Explorer without cross-process teardown deadlocks.
    pub fn unload(host_rc: &Rc<RefCell<Self>>) {
        #[cfg(feature = "test-hooks")]
        TEST_HOOK_STATE.with(|slot| {
            *slot.borrow_mut() = (None, 0);
        });
        let (env, pending, hwnd_to_hide, disp) = {
            let mut host = host_rc.borrow_mut();
            host.active_generation.fetch_add(1, Ordering::AcqRel);
            host.active_init_id = host.active_init_id.wrapping_add(1);
            host.initializing = false;
            host.pending_local_nav = None;
            host.error_message = None;
            let pending = std::mem::take(&mut host.pending_images);
            host.image_worker = None;
            host.registered_script_id = None;
            host.current_doc = None;
            host.history.clear();
            let controller = host.controller.take();
            host.webview = None;
            let env = host.environment.take();
            let hwnd = host.host_hwnd.take();
            if controller.is_some() || hwnd.is_some() {
                host.pending_teardown.push((controller, hwnd));
            }
            (env, pending, hwnd, host.dispatcher_hwnd)
        };

        for (_, req) in pending {
            if let Some(ref env) = env {
                Self::set_empty_response(env, &req.args, 404, "Not Found");
            }
            unsafe {
                let _ = req.deferral.Complete();
            }
        }

        if let Some(hwnd) = hwnd_to_hide {
            unsafe {
                let _ = ShowWindowAsync(hwnd, SW_HIDE);
            }
        }

        if let Some(disp) = disp {
            if unsafe { PostMessageW(Some(disp), WM_APP_TEARDOWN, WPARAM(0), LPARAM(0)) }.is_err() {
                Self::drain_pending_teardown(host_rc);
            }
        } else {
            Self::drain_pending_teardown(host_rc);
        }
    }

    /// Final teardown called from `MarkdownPreviewHandler::drop`.
    /// Unloads any active preview and schedules destruction of `dispatcher_hwnd` (releasing the
    /// final `Rc<RefCell<WebViewHost>>` and `ObjectGuard` so `DllCanUnloadNow` returns `S_OK`).
    pub fn shutdown(host_rc: &Rc<RefCell<Self>>) {
        Self::unload(host_rc);
        let disp = host_rc.borrow().dispatcher_hwnd;
        if let Some(disp) = disp {
            if unsafe {
                PostMessageW(Some(disp), WM_APP_DESTROY_DISPATCHER, WPARAM(0), LPARAM(0))
            }
            .is_err()
            {
                Self::drain_pending_teardown(host_rc);
                host_rc.borrow_mut().dispatcher_hwnd = None;
                unsafe {
                    let _ = DestroyWindow(disp);
                }
            }
        }
    }
}

unsafe fn attach_host_userdata(hwnd: HWND, lparam: LPARAM) {
    let cs = lparam.0 as *const CREATESTRUCTW;
    if !cs.is_null() && !(*cs).lpCreateParams.is_null() {
        let host_ref = &*((*cs).lpCreateParams as *const Rc<RefCell<WebViewHost>>);
        let raw = Rc::into_raw(Rc::clone(host_ref));
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw as isize);
    }
}

unsafe extern "system" fn dispatcher_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    std::panic::catch_unwind(|| {
        if msg == WM_NCCREATE {
            attach_host_userdata(hwnd, lparam);
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<WebViewHost>;
        if !ptr.is_null() {
            if msg == WM_NCDESTROY {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                if let Ok(mut host) = (*ptr).try_borrow_mut() {
                    if host.dispatcher_hwnd == Some(hwnd) {
                        host.dispatcher_hwnd = None;
                    }
                }
                drop(Rc::from_raw(ptr));
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }

            Rc::increment_strong_count(ptr);
            let host_rc = Rc::from_raw(ptr);

            match msg {
                WM_APP_START_PREVIEW => {
                    WebViewHost::start_preview_async(&host_rc);
                    return LRESULT(0);
                }
                WM_APP_SYNC_BOUNDS => {
                    WebViewHost::apply_bounds(&host_rc);
                    return LRESULT(0);
                }
                WM_APP_TEARDOWN => {
                    WebViewHost::drain_pending_teardown(&host_rc);
                    return LRESULT(0);
                }
                WM_APP_DESTROY_DISPATCHER => {
                    WebViewHost::drain_pending_teardown(&host_rc);
                    host_rc.borrow_mut().dispatcher_hwnd = None;
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                WM_APP_FOCUS => {
                    WebViewHost::apply_focus(&host_rc);
                    return LRESULT(0);
                }
                WM_APP_IMAGE_READY => {
                    WebViewHost::drain_completed_images(&host_rc);
                    return LRESULT(0);
                }
                WM_APP_NAVIGATE_LOCAL => {
                    let target = host_rc.borrow_mut().pending_local_nav.take();
                    if let Some((path, fragment)) = target {
                        WebViewHost::open_local_file(&host_rc, path, fragment, true);
                    }
                    return LRESULT(0);
                }
                WM_APP_NAVIGATE_BACK => {
                    let prev = host_rc.borrow_mut().history.pop();
                    if let Some(prev_path) = prev {
                        WebViewHost::open_local_file(&host_rc, prev_path, None, false);
                    }
                    return LRESULT(0);
                }
                _ => {}
            }
        }

        DefWindowProcW(hwnd, msg, wparam, lparam)
    })
    .unwrap_or(LRESULT(0))
}

unsafe extern "system" fn host_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    std::panic::catch_unwind(|| {
        if msg == WM_NCCREATE {
            attach_host_userdata(hwnd, lparam);
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<WebViewHost>;
        if !ptr.is_null() {
            if msg == WM_NCDESTROY {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let disp_to_teardown = if let Ok(mut host) = (*ptr).try_borrow_mut() {
                    if host.host_hwnd == Some(hwnd) {
                        host.host_hwnd = None;
                        host.webview = None;
                        host.environment = None;
                        host.registered_script_id = None;
                        host.initializing = false;
                        host.active_init_id = host.active_init_id.wrapping_add(1);
                        if let Some(controller) = host.controller.take() {
                            host.pending_teardown.push((Some(controller), None));
                            host.dispatcher_hwnd
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(disp) = disp_to_teardown {
                    let _ = PostMessageW(Some(disp), WM_APP_TEARDOWN, WPARAM(0), LPARAM(0));
                }
                drop(Rc::from_raw(ptr));
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }

            // Borrow an owned Rc clone for the duration of this message so re-entrant destroy stays safe.
            Rc::increment_strong_count(ptr);
            let host_rc = Rc::from_raw(ptr);

            match msg {
                WM_SIZE => {
                    WebViewHost::sync_controller_bounds(&host_rc);
                    return LRESULT(0);
                }
                WM_PAINT => {
                    let err_text = host_rc
                        .try_borrow()
                        .ok()
                        .and_then(|h| h.error_message.clone());
                    let mut ps = PAINTSTRUCT::default();
                    let hdc = BeginPaint(hwnd, &mut ps);
                    if !hdc.is_invalid() {
                        let mut rc = RECT::default();
                        if GetClientRect(hwnd, &mut rc).is_ok() {
                            let bg = GetSysColorBrush(COLOR_WINDOW);
                            FillRect(hdc, &rc, bg);
                            if let Some(msg) = err_text {
                                SetBkMode(hdc, TRANSPARENT);
                                SetTextColor(hdc, COLORREF(GetSysColor(COLOR_WINDOWTEXT)));
                                let mut text_rc = RECT {
                                    left: rc.left + 16,
                                    top: rc.top + 16,
                                    right: (rc.right - 16).max(rc.left + 16),
                                    bottom: (rc.bottom - 16).max(rc.top + 16),
                                };
                                let mut utf16: Vec<u16> = msg.encode_utf16().collect();
                                DrawTextW(
                                    hdc,
                                    &mut utf16,
                                    &mut text_rc,
                                    DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
                                );
                            }
                        }
                        let _ = EndPaint(hwnd, &ps);
                    }
                    return LRESULT(0);
                }
                _ => {}
            }
        }

        DefWindowProcW(hwnd, msg, wparam, lparam)
    })
    .unwrap_or(LRESULT(0))
}
