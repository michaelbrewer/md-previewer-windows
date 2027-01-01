use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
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
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
};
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
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW,
    GetParent, GetWindowLongPtrW, IsWindow, PostMessageW, PostQuitMessage, RegisterClassW,
    SetParent, SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindowAsync, TranslateMessage,
    UnregisterClassW, CREATESTRUCTW, GWLP_USERDATA, HWND_MESSAGE, MSG, SWP_NOACTIVATE,
    SWP_NOZORDER, SW_HIDE, SW_SHOWNORMAL, WM_APP, WM_NCCREATE, WM_NCDESTROY, WM_PAINT, WM_SIZE,
    WNDCLASSW, WS_CHILD, WS_CLIPCHILDREN, WS_CLIPSIBLINGS, WS_EX_NOPARENTNOTIFY, WS_VISIBLE,
};
use windows_core::{w, PCWSTR, PWSTR};

use crate::navigation::{
    classify_resource_request, decide_navigation, parse_web_message, preview_document_url,
    scroll_to_fragment_script, NavigationDecision, NavigationHistory, ResourceRequest, WebMessage,
};
use crate::{assets_dir, dll_path, module_handle, ObjectGuard};

const HOST_WINDOW_CLASS: PCWSTR = w!("MDPreviewerWebView2Host");
const DISPATCHER_WINDOW_CLASS: PCWSTR = w!("MDPreviewerDispatcher");
const WM_APP_COMMAND: u32 = WM_APP + 1;
const WM_APP_IMAGE_READY: u32 = WM_APP + 2;
const WM_APP_NAVIGATE_LOCAL: u32 = WM_APP + 3;
const WM_APP_NAVIGATE_BACK: u32 = WM_APP + 4;
const WM_APP_TEARDOWN: u32 = WM_APP + 5;

#[cfg(feature = "test-hooks")]
const TIMER_CAPTURE_PNG: usize = 1;

static HOST_CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);
static DISPATCHER_CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);
static MERMAID_JS: OnceLock<Option<String>> = OnceLock::new();
static HLJS_JS: OnceLock<Option<String>> = OnceLock::new();

#[cfg(feature = "test-hooks")]
type TestChannel = (usize, Arc<Mutex<VecDeque<UiCommand>>>);

#[cfg(feature = "test-hooks")]
static TEST_READY_GEN: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "test-hooks")]
static TEST_CHANNEL: Mutex<Option<TestChannel>> = Mutex::new(None);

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
    target_hwnd: usize,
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
                        let hwnd = HWND(job.target_hwnd as *mut _);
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

enum UiCommand {
    ShowDocument {
        parent: usize,
        rect: RECT,
        rendered: Box<RenderedMarkdown>,
        current_file: Option<PathBuf>,
        clear_history: bool,
    },
    SetWindowBounds {
        parent: usize,
        rect: RECT,
    },
    SetRect(RECT),
    Focus,
    Unload,
    Shutdown,
    #[cfg(feature = "test-hooks")]
    EvalScript {
        js: String,
        reply: mpsc::SyncSender<Result<String, String>>,
    },
    #[cfg(feature = "test-hooks")]
    CapturePng {
        dark: bool,
        out_path: PathBuf,
        reply: mpsc::SyncSender<Result<(), String>>,
    },
}

struct UiThreadHandle {
    dispatcher_hwnd: usize,
    queue: Arc<Mutex<VecDeque<UiCommand>>>,
}

impl UiThreadHandle {
    fn post(&self, cmd: UiCommand) {
        if let Ok(mut q) = self.queue.lock() {
            q.push_back(cmd);
        }
        let disp = HWND(self.dispatcher_hwnd as *mut c_void);
        unsafe {
            let _ = PostMessageW(Some(disp), WM_APP_COMMAND, WPARAM(0), LPARAM(0));
        }
    }
}

/// Thread-safe handle owned by `MarkdownPreviewHandler`.
///
/// `prevhost.exe` does NOT run a general Win32 message loop for arbitrary windows created on its
/// COM call thread, so `WebViewHost` lazily spawns a dedicated STA UI thread (`md-webview2-ui`)
/// that runs `CoInitializeEx(COINIT_APARTMENTTHREADED)` + `GetMessageW` and owns `dispatcher_hwnd`,
/// `host_hwnd`, and WebView2. All COM calls from File Explorer enqueue a `UiCommand` and return
/// `S_OK` in <1 ms without ever blocking Explorer's UI thread.
pub struct WebViewHost {
    ui: Mutex<Option<UiThreadHandle>>,
    host_hwnd: Arc<AtomicUsize>,
}

impl WebViewHost {
    pub fn new() -> Self {
        Self {
            ui: Mutex::new(None),
            host_hwnd: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub fn host_hwnd(&self) -> Option<HWND> {
        let raw = self.host_hwnd.load(Ordering::Acquire);
        if raw == 0 {
            None
        } else {
            Some(HWND(raw as *mut c_void))
        }
    }

    fn ensure_ui_thread(&self) -> windows_core::Result<()> {
        let mut slot = self.ui.lock().map_err(|_| windows_core::Error::from(E_FAIL))?;
        if slot.is_some() {
            return Ok(());
        }

        let queue = Arc::new(Mutex::new(VecDeque::<UiCommand>::new()));
        let queue_bg = Arc::clone(&queue);
        let host_hwnd_atomic = Arc::clone(&self.host_hwnd);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<windows_core::Result<usize>>(1);
        let thread_guard = ObjectGuard::new();

        std::thread::Builder::new()
            .name("md-webview2-ui".to_string())
            .spawn(move || {
                // Keep `DllCanUnloadNow` returning S_FALSE until this STA thread exits cleanly.
                let _guard = thread_guard;
                run_ui_sta_thread(queue_bg, host_hwnd_atomic, ready_tx);
            })
            .map_err(|_| windows_core::Error::from(E_FAIL))?;

        let disp_raw = ready_rx
            .recv()
            .map_err(|_| windows_core::Error::from(E_FAIL))??;

        #[cfg(feature = "test-hooks")]
        if let Ok(mut ch) = TEST_CHANNEL.lock() {
            *ch = Some((disp_raw, Arc::clone(&queue)));
        }

        *slot = Some(UiThreadHandle {
            dispatcher_hwnd: disp_raw,
            queue,
        });
        Ok(())
    }

    fn send_if_running(&self, cmd: UiCommand) {
        if let Ok(slot) = self.ui.lock() {
            if let Some(ref ui) = *slot {
                ui.post(cmd);
            }
        }
    }

    pub fn set_window_bounds(&self, parent: HWND, rect: RECT) {
        self.send_if_running(UiCommand::SetWindowBounds {
            parent: parent.0 as usize,
            rect,
        });
    }

    pub fn set_rect(&self, rect: RECT) {
        self.send_if_running(UiCommand::SetRect(rect));
    }

    pub fn focus(&self) {
        self.send_if_running(UiCommand::Focus);
    }

    pub fn show_document(
        &self,
        parent: HWND,
        rect: RECT,
        rendered: RenderedMarkdown,
        current_file: Option<PathBuf>,
        clear_history: bool,
    ) -> windows_core::Result<()> {
        self.ensure_ui_thread()?;
        self.send_if_running(UiCommand::ShowDocument {
            parent: parent.0 as usize,
            rect,
            rendered: Box::new(rendered),
            current_file,
            clear_history,
        });
        Ok(())
    }

    pub fn unload(&self) {
        #[cfg(feature = "test-hooks")]
        TEST_READY_GEN.store(0, Ordering::Release);
        self.send_if_running(UiCommand::Unload);
    }

    pub fn shutdown(&self) {
        #[cfg(feature = "test-hooks")]
        {
            TEST_READY_GEN.store(0, Ordering::Release);
            if let Ok(mut ch) = TEST_CHANNEL.lock() {
                *ch = None;
            }
        }
        let ui = self.ui.lock().ok().and_then(|mut s| s.take());
        if let Some(ui) = ui {
            ui.post(UiCommand::Shutdown);
        }
    }
}

#[cfg(feature = "test-hooks")]
struct PendingCapture {
    out_path: PathBuf,
    reply: mpsc::SyncSender<Result<(), String>>,
}

struct ActiveDocument {
    rendered: RenderedMarkdown,
    current_file: Option<PathBuf>,
    pending_fragment: Option<String>,
    waiting_for_mermaid: bool,
}

/// STA-only state owned exclusively by the dedicated `md-webview2-ui` thread.
/// Never kept borrowed across Win32/COM calls.
struct UiState {
    queue: Arc<Mutex<VecDeque<UiCommand>>>,
    shared_host_hwnd: Arc<AtomicUsize>,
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
    #[cfg(feature = "test-hooks")]
    pending_capture: Option<PendingCapture>,
}

fn run_ui_sta_thread(
    queue: Arc<Mutex<VecDeque<UiCommand>>>,
    shared_host_hwnd: Arc<AtomicUsize>,
    ready_tx: mpsc::SyncSender<windows_core::Result<usize>>,
) {
    if let Err(err) = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.ok() {
        let _ = ready_tx.send(Err(err));
        return;
    }

    let state_rc = Rc::new(RefCell::new(UiState {
        queue,
        shared_host_hwnd,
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
        #[cfg(feature = "test-hooks")]
        pending_capture: None,
    }));

    let disp = match UiState::create_dispatcher_window(&state_rc) {
        Ok(hwnd) => hwnd,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            unsafe { CoUninitialize() };
            return;
        }
    };

    let _ = ready_tx.send(Ok(disp.0 as usize));

    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    UiState::unload(&state_rc);
    UiState::drain_pending_teardown(&state_rc);
    drop(state_rc);
    unsafe { CoUninitialize() };
}

impl UiState {
    fn create_dispatcher_window(state_rc: &Rc<RefCell<Self>>) -> windows_core::Result<HWND> {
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

        let create_param = (state_rc as *const Rc<RefCell<Self>>) as *const c_void;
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

        state_rc.borrow_mut().dispatcher_hwnd = Some(hwnd);
        Ok(hwnd)
    }

    fn drain_commands(state_rc: &Rc<RefCell<Self>>) {
        loop {
            let next_cmd = {
                let state = state_rc.borrow();
                state.queue.lock().ok().and_then(|mut q| q.pop_front())
            };
            let Some(cmd) = next_cmd else {
                break;
            };
            match cmd {
                UiCommand::ShowDocument {
                    parent,
                    rect,
                    rendered,
                    current_file,
                    clear_history,
                } => {
                    Self::handle_show_document(
                        state_rc,
                        HWND(parent as *mut c_void),
                        rect,
                        *rendered,
                        current_file,
                        clear_history,
                    );
                }
                UiCommand::SetWindowBounds { parent, rect } => {
                    {
                        let mut st = state_rc.borrow_mut();
                        st.parent_hwnd = Some(HWND(parent as *mut c_void));
                        st.rect = rect;
                    }
                    Self::apply_bounds(state_rc);
                }
                UiCommand::SetRect(rect) => {
                    state_rc.borrow_mut().rect = rect;
                    Self::apply_bounds(state_rc);
                }
                UiCommand::Focus => Self::apply_focus(state_rc),
                UiCommand::Unload => {
                    Self::unload(state_rc);
                    Self::drain_pending_teardown(state_rc);
                }
                UiCommand::Shutdown => {
                    Self::unload(state_rc);
                    Self::drain_pending_teardown(state_rc);
                    let disp = state_rc.borrow_mut().dispatcher_hwnd.take();
                    if let Some(disp) = disp {
                        unsafe {
                            let _ = DestroyWindow(disp);
                        }
                    }
                    unsafe { PostQuitMessage(0) };
                    break;
                }
                #[cfg(feature = "test-hooks")]
                UiCommand::EvalScript { js, reply } => {
                    Self::handle_test_eval_script(state_rc, &js, reply);
                }
                #[cfg(feature = "test-hooks")]
                UiCommand::CapturePng {
                    dark,
                    out_path,
                    reply,
                } => {
                    Self::handle_test_capture_png(state_rc, dark, out_path, reply);
                }
            }
        }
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

    fn apply_focus(state_rc: &Rc<RefCell<Self>>) {
        let (controller, hwnd) = {
            let st = state_rc.borrow();
            (st.controller.clone(), st.host_hwnd)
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

    fn apply_bounds(state_rc: &Rc<RefCell<Self>>) {
        let (parent, rect, hwnd, controller) = {
            let st = state_rc.borrow();
            (st.parent_hwnd, st.rect, st.host_hwnd, st.controller.clone())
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

    fn sync_controller_bounds(state_rc: &Rc<RefCell<Self>>) {
        let Ok(st) = state_rc.try_borrow() else {
            return;
        };
        let (Some(hwnd), Some(controller)) = (st.host_hwnd, st.controller.clone()) else {
            return;
        };
        drop(st);

        let mut client = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut client) }.is_ok() {
            unsafe {
                let _ = controller.SetBounds(client);
            }
        }
    }

    fn set_dispatcher_status(state_rc: &Rc<RefCell<Self>>, status: &str) {
        let disp = state_rc.borrow().dispatcher_hwnd;
        if let Some(disp) = disp {
            let wide = to_wide(status);
            unsafe {
                let _ = SetWindowTextW(disp, PCWSTR(wide.as_ptr()));
            }
        }
    }

    fn set_error_message(state_rc: &Rc<RefCell<Self>>, msg: String) {
        debug_log(&msg);
        Self::set_dispatcher_status(state_rc, &msg);
        let wide = to_wide(&msg);
        let hwnd = {
            let mut st = state_rc.borrow_mut();
            st.error_message = Some(msg);
            st.host_hwnd
        };
        if let Some(hwnd) = hwnd {
            unsafe {
                let _ = SetWindowTextW(hwnd, PCWSTR(wide.as_ptr()));
                let _ = InvalidateRect(Some(hwnd), None, true);
            }
        }
    }

    fn ensure_host_window(
        state_rc: &Rc<RefCell<Self>>,
        parent: HWND,
        rect: RECT,
    ) -> windows_core::Result<HWND> {
        if let Some(existing) = state_rc.borrow().host_hwnd {
            Self::apply_bounds(state_rc);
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

        // Pass a borrowed pointer to `state_rc`; `WM_NCCREATE` creates the single owned
        // `Rc::into_raw` clone stored in `GWLP_USERDATA` and released once in `WM_NCDESTROY`.
        let create_param = (state_rc as *const Rc<RefCell<Self>>) as *const c_void;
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
            let mut st = state_rc.borrow_mut();
            st.host_hwnd = Some(hwnd);
            st.rect = resolved;
            st.shared_host_hwnd
                .store(hwnd.0 as usize, Ordering::Release);
        }
        Ok(hwnd)
    }

    fn handle_show_document(
        state_rc: &Rc<RefCell<Self>>,
        parent: HWND,
        rect: RECT,
        rendered: RenderedMarkdown,
        current_file: Option<PathBuf>,
        clear_history: bool,
    ) {
        Self::set_dispatcher_status(state_rc, "entered_show_document");
        Self::drain_pending_teardown(state_rc);
        Self::cancel_pending_images(state_rc);

        let (generation, has_webview, initializing) = {
            let mut st = state_rc.borrow_mut();
            st.parent_hwnd = Some(parent);
            st.rect = rect;
            st.error_message = None;
            if clear_history {
                st.history.clear();
            }
            let gen = st.active_generation.fetch_add(1, Ordering::AcqRel) + 1;
            st.current_doc = Some(ActiveDocument {
                rendered,
                current_file,
                pending_fragment: None,
                waiting_for_mermaid: false,
            });
            (gen, st.webview.is_some(), st.initializing)
        };

        let host_hwnd = match Self::ensure_host_window(state_rc, parent, rect) {
            Ok(hwnd) => hwnd,
            Err(err) => {
                let msg = format!("ensure_host_window failed: {err}");
                debug_log(&msg);
                Self::set_dispatcher_status(state_rc, &msg);
                return;
            }
        };
        Self::set_dispatcher_status(state_rc, "host_hwnd_created");
        unsafe {
            let _ = SetWindowTextW(host_hwnd, w!(""));
        }

        if has_webview {
            Self::navigate_current_document(state_rc, generation);
        } else if !initializing {
            Self::set_dispatcher_status(state_rc, "calling_init_webview2");
            Self::init_webview2(state_rc, host_hwnd);
        }
    }

    fn init_webview2(state_rc: &Rc<RefCell<Self>>, host_hwnd: HWND) {
        let my_init_id = {
            let mut st = state_rc.borrow_mut();
            st.initializing = true;
            st.active_init_id = st.active_init_id.wrapping_add(1);
            st.active_init_id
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

        let state_for_env = Rc::clone(state_rc);
        let env_handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
            move |result, env| {
                let is_current = {
                    let st = state_for_env.borrow();
                    st.active_init_id == my_init_id && st.host_hwnd == Some(host_hwnd)
                };
                if !is_current {
                    return Ok(());
                }

                if let Err(err) = result {
                    state_for_env.borrow_mut().initializing = false;
                    Self::set_error_message(
                        &state_for_env,
                        format!("MD Previewer: WebView2 environment failed ({err})."),
                    );
                    return Ok(());
                }
                let Some(env) = env else {
                    state_for_env.borrow_mut().initializing = false;
                    Self::set_error_message(
                        &state_for_env,
                        "MD Previewer: WebView2 environment returned null.".to_string(),
                    );
                    return Ok(());
                };

                state_for_env.borrow_mut().environment = Some(env.clone());
                Self::set_dispatcher_status(&state_for_env, "env_created");

                let state_for_ctrl = Rc::clone(&state_for_env);
                let env_for_ctrl = env.clone();
                let ctrl_handler = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
                    move |ctrl_res, controller| {
                        let is_current = {
                            let mut st = state_for_ctrl.borrow_mut();
                            if st.active_init_id != my_init_id || st.host_hwnd != Some(host_hwnd) {
                                false
                            } else {
                                st.initializing = false;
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
                                &state_for_ctrl,
                                format!("MD Previewer: WebView2 controller failed ({err})."),
                            );
                            return Ok(());
                        }
                        let Some(controller) = controller else {
                            Self::set_error_message(
                                &state_for_ctrl,
                                "MD Previewer: WebView2 controller returned null.".to_string(),
                            );
                            return Ok(());
                        };

                        if state_for_ctrl.borrow().current_doc.is_none() {
                            unsafe {
                                let _ = controller.Close();
                            }
                            return Ok(());
                        }

                        match unsafe { controller.CoreWebView2() } {
                            Ok(webview) => {
                                Self::configure_webview(
                                    &state_for_ctrl,
                                    &env_for_ctrl,
                                    &controller,
                                    &webview,
                                );
                                let gen = {
                                    let mut st = state_for_ctrl.borrow_mut();
                                    st.controller = Some(controller);
                                    st.webview = Some(webview);
                                    st.error_message = None;
                                    st.active_generation.load(Ordering::Acquire)
                                };
                                unsafe {
                                    let _ = SetWindowTextW(host_hwnd, w!(""));
                                }
                                Self::set_dispatcher_status(&state_for_ctrl, "webview2_ready");
                                Self::apply_bounds(&state_for_ctrl);
                                Self::navigate_current_document(&state_for_ctrl, gen);
                            }
                            Err(err) => {
                                unsafe {
                                    let _ = controller.Close();
                                }
                                Self::set_error_message(
                                    &state_for_ctrl,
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
                        let mut st = state_for_env.borrow_mut();
                        if st.active_init_id == my_init_id && st.host_hwnd == Some(host_hwnd) {
                            st.initializing = false;
                            true
                        } else {
                            false
                        }
                    };
                    if still_current {
                        Self::set_error_message(
                            &state_for_env,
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
                let mut st = state_rc.borrow_mut();
                if st.active_init_id == my_init_id && st.host_hwnd == Some(host_hwnd) {
                    st.initializing = false;
                    true
                } else {
                    false
                }
            };
            if still_current {
                Self::set_error_message(
                    state_rc,
                    format!("MD Previewer: WebView2 Runtime unavailable ({err})."),
                );
            }
        }
    }

    fn is_active_webview(st: &UiState, sender: &Option<ICoreWebView2>) -> bool {
        st.webview.is_some() && st.webview.as_ref() == sender.as_ref()
    }

    fn configure_webview(
        state_rc: &Rc<RefCell<Self>>,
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
        let state_for_res = Rc::clone(state_rc);
        let env_for_res = env.clone();
        let res_handler = WebResourceRequestedEventHandler::create(Box::new(move |wv, args| {
            let Some(args) = args else {
                return Ok(());
            };
            if !Self::is_active_webview(&state_for_res.borrow(), &wv) {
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

            let gen = state_for_res.borrow().active_generation.load(Ordering::Acquire);
            match classify_resource_request(&uri, gen) {
                ResourceRequest::PassThrough => {}
                ResourceRequest::CurrentDocument => {
                    let html_bytes = {
                        let st = state_for_res.borrow();
                        st.current_doc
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
                        let st = state_for_res.borrow();
                        let asset = st
                            .current_doc
                            .as_ref()
                            .and_then(|d| d.rendered.local_images.get(&token))
                            .cloned();
                        (asset, st.dispatcher_hwnd)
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
                        let mut st = state_for_res.borrow_mut();
                        st.next_image_request_id = st.next_image_request_id.wrapping_add(1);
                        let request_id = st.next_image_request_id;
                        st.pending_images.insert(
                            request_id,
                            PendingImageRequest {
                                generation: gen,
                                args: args.clone(),
                                deferral: deferral.clone(),
                            },
                        );
                        let active_gen_arc = Arc::clone(&st.active_generation);
                        let worker = st
                            .image_worker
                            .get_or_insert_with(|| ImageDecoderWorker::start(active_gen_arc));
                        let res = worker.tx.send(ImageJob {
                            request_id,
                            generation: gen,
                            asset,
                            target_hwnd: target_hwnd.0 as usize,
                        });
                        if res.is_err() {
                            st.pending_images.remove(&request_id);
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
        let state_for_nav = Rc::clone(state_rc);
        let nav_handler = NavigationStartingEventHandler::create(Box::new(move |wv, args| {
            let Some(args) = args else {
                return Ok(());
            };
            if !Self::is_active_webview(&state_for_nav.borrow(), &wv) {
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
                let st = state_for_nav.borrow();
                let gen = st.active_generation.load(Ordering::Acquire);
                let empty = HashMap::new();
                let links = st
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
                        let mut st = state_for_nav.borrow_mut();
                        st.pending_local_nav = Some((path, fragment));
                        st.dispatcher_hwnd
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
        let state_for_done = Rc::clone(state_rc);
        let done_handler = NavigationCompletedEventHandler::create(Box::new(move |wv, _args| {
            let (webview, script) = {
                let mut st = state_for_done.borrow_mut();
                if !Self::is_active_webview(&st, &wv) {
                    return Ok(());
                }
                let Some(ref mut doc) = st.current_doc else {
                    return Ok(());
                };
                if doc.waiting_for_mermaid {
                    return Ok(());
                }
                let frag = doc.pending_fragment.take();
                let script = frag.as_deref().and_then(scroll_to_fragment_script);
                (st.webview.clone(), script)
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
        let state_for_msg = Rc::clone(state_rc);
        let msg_handler = WebMessageReceivedEventHandler::create(Box::new(move |wv, args| {
            let Some(args) = args else {
                return Ok(());
            };
            if !Self::is_active_webview(&state_for_msg.borrow(), &wv) {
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
                        let st = state_for_msg.borrow();
                        st.host_hwnd.or(st.dispatcher_hwnd)
                    };
                    if let Some(hwnd) = hwnd {
                        copy_text_to_clipboard(hwnd, &text);
                    }
                }
                WebMessage::Back => {
                    let disp = state_for_msg.borrow().dispatcher_hwnd;
                    if let Some(disp) = disp {
                        unsafe {
                            let _ =
                                PostMessageW(Some(disp), WM_APP_NAVIGATE_BACK, WPARAM(0), LPARAM(0));
                        }
                    }
                }
                WebMessage::Ready { generation } => {
                    let (webview, script) = {
                        let mut st = state_for_msg.borrow_mut();
                        if !Self::is_active_webview(&st, &wv) {
                            return Ok(());
                        }
                        let active = st.active_generation.load(Ordering::Acquire);
                        if generation != active.to_string() {
                            return Ok(());
                        }
                        #[cfg(feature = "test-hooks")]
                        TEST_READY_GEN.store(active, Ordering::Release);
                        let frag = st
                            .current_doc
                            .as_mut()
                            .and_then(|d| d.pending_fragment.take());
                        let script = frag.as_deref().and_then(scroll_to_fragment_script);
                        (st.webview.clone(), script)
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

    fn navigate_current_document(state_rc: &Rc<RefCell<Self>>, generation: u64) {
        let (webview, old_script_id, combined_script) = {
            let mut st = state_rc.borrow_mut();
            let Some(webview) = st.webview.clone() else {
                return;
            };
            let old_script_id = st.registered_script_id.take();

            let Some(ref mut doc) = st.current_doc else {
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
        let state_for_cb = Rc::clone(state_rc);
        let wv_for_cb = webview.clone();
        let handler = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(
            move |res, id| {
                let should_navigate = {
                    let mut st = state_for_cb.borrow_mut();
                    if st.active_generation.load(Ordering::Acquire) != generation {
                        false
                    } else {
                        if res.is_ok() && !id.is_empty() {
                            st.registered_script_id = Some(id.clone());
                        } else if let Some(ref mut doc) = st.current_doc {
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
            if let Some(ref mut doc) = state_rc.borrow_mut().current_doc {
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
        state_rc: &Rc<RefCell<Self>>,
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

        Self::cancel_pending_images(state_rc);

        let generation = {
            let mut st = state_rc.borrow_mut();
            if push_current_to_history {
                if let Some(prev) = st.current_doc.as_ref().and_then(|d| d.current_file.clone()) {
                    st.history.push(prev);
                }
            }
            let can_go_back = !st.history.is_empty();
            let rendered = render(
                &markdown,
                &RenderOptions {
                    title,
                    base_directory: base_dir,
                    link_root: None,
                    can_go_back,
                },
            );
            let gen = st.active_generation.fetch_add(1, Ordering::AcqRel) + 1;
            st.current_doc = Some(ActiveDocument {
                rendered,
                current_file: Some(target_path),
                pending_fragment: fragment,
                waiting_for_mermaid: false,
            });
            gen
        };

        Self::navigate_current_document(state_rc, generation);
    }

    fn drain_completed_images(state_rc: &Rc<RefCell<Self>>) {
        let (env, active_gen, ready_items) = {
            let mut st = state_rc.borrow_mut();
            let finished: Vec<CompletedImage> = match st.image_worker.as_ref() {
                Some(worker) => match worker.completed.lock() {
                    Ok(mut q) => q.drain(..).collect(),
                    Err(_) => return,
                },
                None => return,
            };
            let env = st.environment.clone();
            let active_gen = st.active_generation.load(Ordering::Acquire);
            let mut ready = Vec::with_capacity(finished.len());
            for item in finished {
                if let Some(pending) = st.pending_images.remove(&item.request_id) {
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

    fn cancel_pending_images(state_rc: &Rc<RefCell<Self>>) {
        let (env, pending) = {
            let mut st = state_rc.borrow_mut();
            (
                st.environment.clone(),
                std::mem::take(&mut st.pending_images),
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

    fn drain_pending_teardown(state_rc: &Rc<RefCell<Self>>) {
        let items = {
            let mut st = state_rc.borrow_mut();
            std::mem::take(&mut st.pending_teardown)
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

    fn unload(state_rc: &Rc<RefCell<Self>>) {
        #[cfg(feature = "test-hooks")]
        TEST_READY_GEN.store(0, Ordering::Release);

        let (env, pending, hwnd_to_hide) = {
            let mut st = state_rc.borrow_mut();
            st.active_generation.fetch_add(1, Ordering::AcqRel);
            st.active_init_id = st.active_init_id.wrapping_add(1);
            st.initializing = false;
            st.pending_local_nav = None;
            st.error_message = None;
            #[cfg(feature = "test-hooks")]
            {
                st.pending_capture = None;
            }
            let pending = std::mem::take(&mut st.pending_images);
            st.image_worker = None;
            st.registered_script_id = None;
            st.current_doc = None;
            st.history.clear();
            let controller = st.controller.take();
            st.webview = None;
            let env = st.environment.take();
            let hwnd = st.host_hwnd.take();
            st.shared_host_hwnd.store(0, Ordering::Release);
            if controller.is_some() || hwnd.is_some() {
                st.pending_teardown.push((controller, hwnd));
            }
            (env, pending, hwnd)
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
    }

    #[cfg(feature = "test-hooks")]
    fn handle_test_eval_script(
        state_rc: &Rc<RefCell<Self>>,
        js: &str,
        reply: mpsc::SyncSender<Result<String, String>>,
    ) {
        use webview2_com::ExecuteScriptCompletedHandler;

        let webview = state_rc.borrow().webview.clone();
        let Some(webview) = webview else {
            let _ = reply.send(Err("WebView2 is not initialized".to_string()));
            return;
        };
        let reply_cb = reply.clone();
        let handler = ExecuteScriptCompletedHandler::create(Box::new(move |hr, json| {
            let _ = reply_cb.send(hr.map(|()| json).map_err(|e| format!("ExecuteScript: {e}")));
            Ok(())
        }));
        let js_w = to_wide(js);
        if let Err(e) = unsafe { webview.ExecuteScript(PCWSTR(js_w.as_ptr()), &handler) } {
            let _ = reply.send(Err(format!("ExecuteScript call failed: {e}")));
        }
    }

    #[cfg(feature = "test-hooks")]
    fn handle_test_capture_png(
        state_rc: &Rc<RefCell<Self>>,
        dark: bool,
        out_path: PathBuf,
        reply: mpsc::SyncSender<Result<(), String>>,
    ) {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2_13, COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK,
            COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT,
        };
        use windows::Win32::UI::WindowsAndMessaging::SetTimer;
        use windows_core::Interface;

        let (webview, disp) = {
            let st = state_rc.borrow();
            (st.webview.clone(), st.dispatcher_hwnd)
        };
        let (Some(webview), Some(disp)) = (webview, disp) else {
            let _ = reply.send(Err("WebView2 or dispatcher unavailable".to_string()));
            return;
        };
        let webview13: ICoreWebView2_13 = match webview.cast() {
            Ok(w) => w,
            Err(e) => {
                let _ = reply.send(Err(format!("QueryInterface(ICoreWebView2_13): {e}")));
                return;
            }
        };
        let profile = match unsafe { webview13.Profile() } {
            Ok(p) => p,
            Err(e) => {
                let _ = reply.send(Err(format!("ICoreWebView2_13::Profile: {e}")));
                return;
            }
        };
        let scheme = if dark {
            COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK
        } else {
            COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT
        };
        if let Err(e) = unsafe { profile.SetPreferredColorScheme(scheme) } {
            let _ = reply.send(Err(format!("SetPreferredColorScheme: {e}")));
            return;
        }

        state_rc.borrow_mut().pending_capture = Some(PendingCapture { out_path, reply });
        unsafe {
            SetTimer(Some(disp), TIMER_CAPTURE_PNG, 600, None);
        }
    }

    #[cfg(feature = "test-hooks")]
    fn finish_test_capture_png(state_rc: &Rc<RefCell<Self>>) {
        use webview2_com::CapturePreviewCompletedHandler;
        use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG;
        use windows::Win32::System::Com::STREAM_SEEK_SET;

        let (webview, pending) = {
            let mut st = state_rc.borrow_mut();
            (st.webview.clone(), st.pending_capture.take())
        };
        let Some(pending) = pending else {
            return;
        };
        let Some(webview) = webview else {
            let _ = pending
                .reply
                .send(Err("WebView2 unloaded before CapturePreview".to_string()));
            return;
        };
        let Some(stream) = (unsafe { SHCreateMemStream(None) }) else {
            let _ = pending
                .reply
                .send(Err("SHCreateMemStream failed".to_string()));
            return;
        };

        let out_path = pending.out_path;
        let reply_cb = pending.reply.clone();
        let stream_cb = stream.clone();
        let handler = CapturePreviewCompletedHandler::create(Box::new(move |hr| {
            let outcome = hr
                .map_err(|e| format!("CapturePreview completed with error: {e}"))
                .and_then(|()| {
                    unsafe { stream_cb.Seek(0, STREAM_SEEK_SET, None) }
                        .map_err(|e| format!("IStream::Seek: {e}"))?;
                    let mut bytes = Vec::new();
                    let mut chunk = [0u8; 64 * 1024];
                    loop {
                        let mut read = 0u32;
                        let hr = unsafe {
                            stream_cb.Read(
                                chunk.as_mut_ptr() as *mut c_void,
                                chunk.len() as u32,
                                Some(&mut read),
                            )
                        };
                        if hr.is_err() {
                            return Err(format!("IStream::Read: {hr:?}"));
                        }
                        if read == 0 {
                            break;
                        }
                        bytes.extend_from_slice(&chunk[..read as usize]);
                    }
                    if bytes.len() < 1024 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                        return Err(format!(
                            "invalid PNG captured for {} ({} bytes)",
                            out_path.display(),
                            bytes.len()
                        ));
                    }
                    std::fs::write(&out_path, &bytes)
                        .map_err(|e| format!("write {}: {e}", out_path.display()))
                });
            let _ = reply_cb.send(outcome);
            Ok(())
        }));

        if let Err(e) = unsafe {
            webview.CapturePreview(
                COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
                &stream,
                &handler,
            )
        } {
            let _ = pending
                .reply
                .send(Err(format!("CapturePreview call failed: {e}")));
        }
    }
}

#[cfg(feature = "test-hooks")]
pub(crate) fn test_get_ready_gen() -> u64 {
    TEST_READY_GEN.load(Ordering::Acquire)
}

#[cfg(feature = "test-hooks")]
fn wait_with_caller_pump<T>(
    rx: &mpsc::Receiver<T>,
    timeout: std::time::Duration,
) -> Option<T> {
    use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, PM_REMOVE};

    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Ok(v) = rx.try_recv() {
            return Some(v);
        }
        let mut msg = MSG::default();
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if std::time::Instant::now() >= deadline {
            return rx.try_recv().ok();
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[cfg(feature = "test-hooks")]
pub(crate) fn test_eval_script(js: PCWSTR, out_result: *mut PWSTR) -> windows_core::HRESULT {
    use webview2_com::{pwstr_from_str, string_from_pcwstr};
    use windows::Win32::Foundation::{E_POINTER, S_OK};

    if js.0.is_null() || out_result.is_null() {
        return E_POINTER;
    }
    unsafe { *out_result = PWSTR::null() };

    let channel = TEST_CHANNEL.lock().ok().and_then(|g| g.clone());
    let Some((disp, queue)) = channel else {
        unsafe { *out_result = pwstr_from_str("no active UI thread") };
        return E_FAIL;
    };

    let (tx, rx) = mpsc::sync_channel(1);
    if let Ok(mut q) = queue.lock() {
        q.push_back(UiCommand::EvalScript {
            js: string_from_pcwstr(&js),
            reply: tx,
        });
    }
    unsafe {
        let _ = PostMessageW(Some(HWND(disp as *mut c_void)), WM_APP_COMMAND, WPARAM(0), LPARAM(0));
    }

    match wait_with_caller_pump(&rx, std::time::Duration::from_secs(10)) {
        Some(Ok(json)) => {
            unsafe { *out_result = pwstr_from_str(&json) };
            S_OK
        }
        Some(Err(err)) => {
            unsafe { *out_result = pwstr_from_str(&err) };
            E_FAIL
        }
        None => {
            unsafe { *out_result = pwstr_from_str("ExecuteScript timed out") };
            E_FAIL
        }
    }
}

#[cfg(feature = "test-hooks")]
pub(crate) fn test_capture_png(
    dark: bool,
    path_w: PCWSTR,
    out_err: *mut PWSTR,
) -> windows_core::HRESULT {
    use webview2_com::{pwstr_from_str, string_from_pcwstr};
    use windows::Win32::Foundation::{E_POINTER, S_OK};

    if path_w.0.is_null() {
        return E_POINTER;
    }
    if !out_err.is_null() {
        unsafe { *out_err = PWSTR::null() };
    }

    let channel = TEST_CHANNEL.lock().ok().and_then(|g| g.clone());
    let Some((disp, queue)) = channel else {
        if !out_err.is_null() {
            unsafe { *out_err = pwstr_from_str("no active UI thread") };
        }
        return E_FAIL;
    };

    let (tx, rx) = mpsc::sync_channel(1);
    if let Ok(mut q) = queue.lock() {
        q.push_back(UiCommand::CapturePng {
            dark,
            out_path: PathBuf::from(string_from_pcwstr(&path_w)),
            reply: tx,
        });
    }
    unsafe {
        let _ = PostMessageW(Some(HWND(disp as *mut c_void)), WM_APP_COMMAND, WPARAM(0), LPARAM(0));
    }

    match wait_with_caller_pump(&rx, std::time::Duration::from_secs(15)) {
        Some(Ok(())) => S_OK,
        Some(Err(err)) => {
            if !out_err.is_null() {
                unsafe { *out_err = pwstr_from_str(&err) };
            }
            E_FAIL
        }
        None => {
            if !out_err.is_null() {
                unsafe { *out_err = pwstr_from_str("CapturePreview timed out") };
            }
            E_FAIL
        }
    }
}

unsafe fn attach_state_userdata(hwnd: HWND, lparam: LPARAM) {
    let cs = lparam.0 as *const CREATESTRUCTW;
    if !cs.is_null() && !(*cs).lpCreateParams.is_null() {
        let state_ref = &*((*cs).lpCreateParams as *const Rc<RefCell<UiState>>);
        let raw = Rc::into_raw(Rc::clone(state_ref));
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
            attach_state_userdata(hwnd, lparam);
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<UiState>;
        if !ptr.is_null() {
            if msg == WM_NCDESTROY {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                if let Ok(mut st) = (*ptr).try_borrow_mut() {
                    if st.dispatcher_hwnd == Some(hwnd) {
                        st.dispatcher_hwnd = None;
                    }
                }
                drop(Rc::from_raw(ptr));
                return DefWindowProcW(hwnd, msg, wparam, lparam);
            }

            Rc::increment_strong_count(ptr);
            let state_rc = Rc::from_raw(ptr);

            match msg {
                WM_APP_COMMAND => {
                    UiState::drain_commands(&state_rc);
                    return LRESULT(0);
                }
                WM_APP_TEARDOWN => {
                    UiState::drain_pending_teardown(&state_rc);
                    return LRESULT(0);
                }
                WM_APP_IMAGE_READY => {
                    UiState::drain_completed_images(&state_rc);
                    return LRESULT(0);
                }
                WM_APP_NAVIGATE_LOCAL => {
                    let target = state_rc.borrow_mut().pending_local_nav.take();
                    if let Some((path, fragment)) = target {
                        UiState::open_local_file(&state_rc, path, fragment, true);
                    }
                    return LRESULT(0);
                }
                WM_APP_NAVIGATE_BACK => {
                    let prev = state_rc.borrow_mut().history.pop();
                    if let Some(prev_path) = prev {
                        UiState::open_local_file(&state_rc, prev_path, None, false);
                    }
                    return LRESULT(0);
                }
                #[cfg(feature = "test-hooks")]
                windows::Win32::UI::WindowsAndMessaging::WM_TIMER
                    if wparam.0 == TIMER_CAPTURE_PNG =>
                {
                    let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(
                        Some(hwnd),
                        TIMER_CAPTURE_PNG,
                    );
                    UiState::finish_test_capture_png(&state_rc);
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
            attach_state_userdata(hwnd, lparam);
            return DefWindowProcW(hwnd, msg, wparam, lparam);
        }

        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<UiState>;
        if !ptr.is_null() {
            if msg == WM_NCDESTROY {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let disp_to_teardown = if let Ok(mut st) = (*ptr).try_borrow_mut() {
                    if st.host_hwnd == Some(hwnd) {
                        st.host_hwnd = None;
                        st.shared_host_hwnd.store(0, Ordering::Release);
                        st.webview = None;
                        st.environment = None;
                        st.registered_script_id = None;
                        st.initializing = false;
                        st.active_init_id = st.active_init_id.wrapping_add(1);
                        if let Some(controller) = st.controller.take() {
                            st.pending_teardown.push((Some(controller), None));
                            st.dispatcher_hwnd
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
            let state_rc = Rc::from_raw(ptr);

            match msg {
                WM_SIZE => {
                    UiState::sync_controller_bounds(&state_rc);
                    return LRESULT(0);
                }
                WM_PAINT => {
                    let err_text = state_rc
                        .try_borrow()
                        .ok()
                        .and_then(|s| s.error_message.clone());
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
