pub mod navigation;

#[cfg(windows)]
mod handler;
#[cfg(windows)]
mod registry;
#[cfg(windows)]
mod webview;

#[cfg(windows)]
mod com_server {
    use std::ffi::c_void;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use windows::Win32::Foundation::{
        CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_POINTER, HMODULE, MAX_PATH,
        S_FALSE, S_OK,
    };
    use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
    use windows::Win32::System::LibraryLoader::{DisableThreadLibraryCalls, GetModuleFileNameW};
    use windows::Win32::System::SystemServices::{DLL_PROCESS_ATTACH, DLL_PROCESS_DETACH};
    use windows_core::{implement, IUnknown, Interface, Ref, BOOL, GUID, HRESULT, PCWSTR};

    use crate::handler::MarkdownPreviewHandler;
    use crate::{registry, webview};

    /// Stable CLSID for MD Previewer (`{E8B7A4F1-6C3D-4A92-9F5E-2B8C1D4E7A30}`).
    pub const CLSID_MD_PREVIEW_HANDLER: GUID =
        GUID::from_u128(0xe8b7a4f1_6c3d_4a92_9f5e_2b8c1d4e7a30);

    pub const CLSID_MD_PREVIEW_HANDLER_STR: &str = "{E8B7A4F1-6C3D-4A92-9F5E-2B8C1D4E7A30}";

    static MODULE_HANDLE: AtomicUsize = AtomicUsize::new(0);
    static ACTIVE_OBJECTS: AtomicUsize = AtomicUsize::new(0);

    /// RAII guard keeping `DllCanUnloadNow` returning `S_FALSE` while any COM object,
    /// `WebViewHost`, or background image worker thread is still alive.
    pub(crate) struct ObjectGuard;

    impl ObjectGuard {
        pub(crate) fn new() -> Self {
            ACTIVE_OBJECTS.fetch_add(1, Ordering::Relaxed);
            Self
        }
    }

    impl Drop for ObjectGuard {
        fn drop(&mut self) {
            ACTIVE_OBJECTS.fetch_sub(1, Ordering::Release);
        }
    }

    pub fn module_handle() -> HMODULE {
        HMODULE(MODULE_HANDLE.load(Ordering::Acquire) as *mut c_void)
    }

    /// Resolves the full filesystem path of `md_previewer_handler.dll`.
    pub fn dll_path() -> Option<PathBuf> {
        let hmodule = module_handle();
        if hmodule.0.is_null() {
            return None;
        }
        let mut buf = vec![0u16; MAX_PATH as usize];
        loop {
            let len = unsafe { GetModuleFileNameW(Some(hmodule), &mut buf) } as usize;
            if len == 0 {
                return None;
            }
            if len < buf.len() {
                buf.truncate(len);
                return Some(PathBuf::from(String::from_utf16_lossy(&buf)));
            }
            buf.resize(buf.len() * 2, 0);
        }
    }

    /// Returns the sibling `assets/` directory next to `md_previewer_handler.dll`.
    pub fn assets_dir() -> Option<PathBuf> {
        dll_path()?.parent().map(|dir| dir.join("assets"))
    }

    #[implement(IClassFactory)]
    struct PreviewHandlerClassFactory {
        _guard: ObjectGuard,
    }

    impl PreviewHandlerClassFactory {
        fn new() -> Self {
            Self {
                _guard: ObjectGuard::new(),
            }
        }
    }

    impl IClassFactory_Impl for PreviewHandlerClassFactory_Impl {
        fn CreateInstance(
            &self,
            punkouter: Ref<'_, IUnknown>,
            riid: *const GUID,
            ppvobject: *mut *mut c_void,
        ) -> windows_core::Result<()> {
            if ppvobject.is_null() || riid.is_null() {
                return Err(E_POINTER.into());
            }
            unsafe { *ppvobject = std::ptr::null_mut() };
            if punkouter.is_some() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }

            let handler: IUnknown = MarkdownPreviewHandler::new().into();
            unsafe { handler.query(riid, ppvobject).ok() }
        }

        fn LockServer(&self, flock: BOOL) -> windows_core::Result<()> {
            if flock.as_bool() {
                ACTIVE_OBJECTS.fetch_add(1, Ordering::Relaxed);
            } else {
                ACTIVE_OBJECTS.fetch_sub(1, Ordering::Release);
            }
            Ok(())
        }
    }

    #[no_mangle]
    pub extern "system" fn DllMain(
        hinst: HMODULE,
        reason: u32,
        reserved: *mut c_void,
    ) -> BOOL {
        match reason {
            DLL_PROCESS_ATTACH => {
                MODULE_HANDLE.store(hinst.0 as usize, Ordering::Release);
                unsafe {
                    let _ = DisableThreadLibraryCalls(hinst);
                }
            }
            DLL_PROCESS_DETACH if reserved.is_null() => {
                webview::unregister_host_window_class(hinst);
            }
            _ => {}
        }
        BOOL(1)
    }

    /// # Safety
    /// Called by the COM runtime with valid pointers `rclsid`, `riid`, and `ppv`.
    #[no_mangle]
    pub unsafe extern "system" fn DllGetClassObject(
        rclsid: *const GUID,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT {
        std::panic::catch_unwind(|| {
            if ppv.is_null() || rclsid.is_null() || riid.is_null() {
                return E_POINTER;
            }
            unsafe { *ppv = std::ptr::null_mut() };
            let clsid = unsafe { *rclsid };
            if clsid != CLSID_MD_PREVIEW_HANDLER {
                return CLASS_E_CLASSNOTAVAILABLE;
            }
            let factory: IClassFactory = PreviewHandlerClassFactory::new().into();
            unsafe { factory.query(riid, ppv) }
        })
        .unwrap_or(E_FAIL)
    }

    #[no_mangle]
    pub extern "system" fn DllCanUnloadNow() -> HRESULT {
        if ACTIVE_OBJECTS.load(Ordering::Acquire) == 0 {
            S_OK
        } else {
            S_FALSE
        }
    }

    #[no_mangle]
    pub extern "system" fn DllRegisterServer() -> HRESULT {
        std::panic::catch_unwind(|| match registry::register_per_user() {
            Ok(()) => S_OK,
            Err(e) => e.code(),
        })
        .unwrap_or(E_FAIL)
    }

    #[no_mangle]
    pub extern "system" fn DllUnregisterServer() -> HRESULT {
        std::panic::catch_unwind(|| match registry::unregister_per_user() {
            Ok(()) => S_OK,
            Err(e) => e.code(),
        })
        .unwrap_or(E_FAIL)
    }

    /// Supports `regsvr32 /n /i:user md_previewer_handler.dll` and `/u /n /i:user`.
    #[no_mangle]
    pub extern "system" fn DllInstall(b_install: BOOL, _psz_cmdline: PCWSTR) -> HRESULT {
        if b_install.as_bool() {
            DllRegisterServer()
        } else {
            DllUnregisterServer()
        }
    }

    /// Test-only exports used by `preview_smoke` to inspect live WebView2 DOM state and capture
    /// Light/Dark screenshots on the dedicated WebView2 STA thread. Not compiled into production DLLs.
    #[cfg(feature = "test-hooks")]
    #[no_mangle]
    pub extern "system" fn MdPreviewerTestGetReadyGen() -> u64 {
        std::panic::catch_unwind(webview::test_get_ready_gen).unwrap_or(0)
    }

    /// # Safety
    /// Called by `preview_smoke` with valid UTF-16 `js` and `out_result` pointers.
    #[cfg(feature = "test-hooks")]
    #[no_mangle]
    pub unsafe extern "system" fn MdPreviewerTestEvalScript(
        js: PCWSTR,
        out_result: *mut windows_core::PWSTR,
    ) -> HRESULT {
        std::panic::catch_unwind(|| webview::test_eval_script(js, out_result)).unwrap_or(E_FAIL)
    }

    /// # Safety
    /// Called by `preview_smoke` with valid UTF-16 `path_w` and optional `out_err` pointer.
    #[cfg(feature = "test-hooks")]
    #[no_mangle]
    pub unsafe extern "system" fn MdPreviewerTestCapturePng(
        dark: BOOL,
        path_w: PCWSTR,
        out_err: *mut windows_core::PWSTR,
    ) -> HRESULT {
        std::panic::catch_unwind(|| webview::test_capture_png(dark.as_bool(), path_w, out_err))
            .unwrap_or(E_FAIL)
    }
}

#[cfg(windows)]
pub use com_server::{
    DllCanUnloadNow, DllGetClassObject, DllInstall, DllMain, DllRegisterServer, DllUnregisterServer,
};

#[cfg(all(windows, feature = "test-hooks"))]
pub use com_server::{
    MdPreviewerTestCapturePng, MdPreviewerTestEvalScript, MdPreviewerTestGetReadyGen,
};

#[cfg(windows)]
pub(crate) use com_server::{
    assets_dir, dll_path, module_handle, ObjectGuard, CLSID_MD_PREVIEW_HANDLER_STR,
};
