use std::cell::RefCell;
use std::ffi::c_void;
use std::path::PathBuf;
use std::rc::Rc;

use markdown_core::{
    decode_markdown_bytes, read_markdown_from_path, render, RenderOptions, MAX_FILE_BYTES,
};
use windows::Win32::Foundation::{COLORREF, E_FAIL, E_NOTIMPL, E_POINTER, HWND, RECT, S_FALSE};
use windows::Win32::Graphics::Gdi::LOGFONTW;
use windows::Win32::System::Com::{CoTaskMemFree, IStream};
use windows::Win32::System::Ole::{
    IObjectWithSite, IObjectWithSite_Impl, IOleWindow, IOleWindow_Impl,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
use windows::Win32::UI::Shell::PropertiesSystem::{
    IInitializeWithFile, IInitializeWithFile_Impl,
};
use windows::Win32::UI::Shell::{
    BHID_Stream, IInitializeWithItem, IInitializeWithItem_Impl, IPreviewHandler,
    IPreviewHandlerFrame, IPreviewHandlerVisuals, IPreviewHandlerVisuals_Impl,
    IPreviewHandler_Impl, IShellItem, SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY,
};
use windows::Win32::UI::WindowsAndMessaging::MSG;
use windows_core::{implement, Error, IUnknown, Interface, Ref, BOOL, GUID, PCWSTR};

use crate::webview::WebViewHost;
use crate::{decrement_object_count, increment_object_count};

enum PreviewSource {
    File(PathBuf),
    Inline { title: String, markdown: String },
}

struct HandlerState {
    parent_hwnd: Option<HWND>,
    rect: RECT,
    site: Option<IUnknown>,
    source: Option<PreviewSource>,
}

/// Windows 11 File Explorer Preview Handler for Markdown files.
///
/// Implements `IInitializeWithItem` + `IInitializeWithFile` (intentionally omitting
/// `IInitializeWithStream` so File Explorer supplies an `IShellItem` with the full filesystem
/// path for relative images and `.md` links, while still falling back to `BHID_Stream` for
/// virtual/ZIP shell items).
#[implement(
    IPreviewHandler,
    IInitializeWithItem,
    IInitializeWithFile,
    IOleWindow,
    IObjectWithSite,
    IPreviewHandlerVisuals
)]
pub struct MarkdownPreviewHandler {
    state: RefCell<HandlerState>,
    webview: Rc<RefCell<WebViewHost>>,
}

impl MarkdownPreviewHandler {
    pub fn new() -> Self {
        increment_object_count();
        Self {
            state: RefCell::new(HandlerState {
                parent_hwnd: None,
                rect: RECT::default(),
                site: None,
                source: None,
            }),
            webview: WebViewHost::new(),
        }
    }

    fn read_istream_markdown(stream: &IStream) -> windows_core::Result<String> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 64 * 1024];
        let limit = MAX_FILE_BYTES + 1;

        while buf.len() < limit {
            let remaining = (limit - buf.len()).min(chunk.len()) as u32;
            let mut bytes_read = 0u32;
            let hr = unsafe {
                stream.Read(
                    chunk.as_mut_ptr() as *mut c_void,
                    remaining,
                    Some(&mut bytes_read),
                )
            };
            if hr.is_err() {
                return Err(Error::from(hr));
            }
            if bytes_read == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..bytes_read as usize]);
        }

        let truncated = buf.len() > MAX_FILE_BYTES;
        let slice = if truncated {
            &buf[..MAX_FILE_BYTES]
        } else {
            &buf[..]
        };
        Ok(decode_markdown_bytes(slice, truncated))
    }
}

impl Drop for MarkdownPreviewHandler {
    fn drop(&mut self) {
        self.webview.borrow_mut().unload();
        decrement_object_count();
    }
}

impl IInitializeWithItem_Impl for MarkdownPreviewHandler_Impl {
    fn Initialize(&self, psi: Ref<'_, IShellItem>, _grfmode: u32) -> windows_core::Result<()> {
        let item = psi.ok()?;

        // Prefer a real filesystem path so relative images & `.md` links work.
        if let Ok(pwstr) = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) } {
            let path_str = unsafe { pwstr.to_string().unwrap_or_default() };
            unsafe { CoTaskMemFree(Some(pwstr.0 as *const c_void)) };
            if !path_str.is_empty() {
                let path = PathBuf::from(path_str);
                if path.is_file() {
                    self.state.borrow_mut().source = Some(PreviewSource::File(path));
                    return Ok(());
                }
            }
        }

        // Virtual/ZIP/cloud item fallback: read directly from `BHID_Stream`.
        let title = unsafe { item.GetDisplayName(SIGDN_NORMALDISPLAY) }
            .ok()
            .map(|pwstr| {
                let s = unsafe { pwstr.to_string().unwrap_or_default() };
                unsafe { CoTaskMemFree(Some(pwstr.0 as *const c_void)) };
                s
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Markdown Preview".to_string());

        let stream: IStream = unsafe { item.BindToHandler(None, &BHID_Stream) }?;
        let markdown = MarkdownPreviewHandler::read_istream_markdown(&stream)?;
        self.state.borrow_mut().source = Some(PreviewSource::Inline { title, markdown });
        Ok(())
    }
}

impl IInitializeWithFile_Impl for MarkdownPreviewHandler_Impl {
    fn Initialize(&self, pszfilepath: &PCWSTR, _grfmode: u32) -> windows_core::Result<()> {
        if pszfilepath.0.is_null() {
            return Err(E_POINTER.into());
        }
        let path_str = unsafe { pszfilepath.to_string()? };
        if path_str.is_empty() {
            return Err(E_FAIL.into());
        }
        self.state.borrow_mut().source = Some(PreviewSource::File(PathBuf::from(path_str)));
        Ok(())
    }
}

impl IPreviewHandler_Impl for MarkdownPreviewHandler_Impl {
    fn SetWindow(&self, hwnd: HWND, prc: *const RECT) -> windows_core::Result<()> {
        if prc.is_null() {
            return Err(E_POINTER.into());
        }
        let rect = unsafe { *prc };
        {
            let mut st = self.state.borrow_mut();
            st.parent_hwnd = Some(hwnd);
            st.rect = rect;
        }
        self.webview.borrow_mut().set_window_bounds(hwnd, rect);
        Ok(())
    }

    fn SetRect(&self, prc: *const RECT) -> windows_core::Result<()> {
        if prc.is_null() {
            return Err(E_POINTER.into());
        }
        let rect = unsafe { *prc };
        self.state.borrow_mut().rect = rect;
        self.webview.borrow_mut().set_rect(rect);
        Ok(())
    }

    fn DoPreview(&self) -> windows_core::Result<()> {
        let (parent, rect, rendered, current_file) = {
            let st = self.state.borrow();
            let parent = st.parent_hwnd.ok_or_else(|| Error::from(E_FAIL))?;
            let source = st.source.as_ref().ok_or_else(|| Error::from(E_FAIL))?;

            let (rendered, current_file) = match source {
                PreviewSource::File(path) => {
                    let markdown = read_markdown_from_path(path).map_err(|_| Error::from(E_FAIL))?;
                    let title = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("Markdown Preview");
                    let rendered = render(
                        &markdown,
                        &RenderOptions {
                            title,
                            base_directory: path.parent(),
                            link_root: None,
                            can_go_back: false,
                        },
                    );
                    (rendered, Some(path.clone()))
                }
                PreviewSource::Inline { title, markdown } => {
                    let rendered = render(
                        markdown,
                        &RenderOptions {
                            title,
                            base_directory: None,
                            link_root: None,
                            can_go_back: false,
                        },
                    );
                    (rendered, None)
                }
            };
            (parent, st.rect, rendered, current_file)
        };

        WebViewHost::show_document(&self.webview, parent, rect, rendered, current_file, true)
    }

    fn Unload(&self) -> windows_core::Result<()> {
        self.webview.borrow_mut().unload();
        self.state.borrow_mut().source = None;
        Ok(())
    }

    fn SetFocus(&self) -> windows_core::Result<()> {
        self.webview.borrow().focus();
        Ok(())
    }

    fn QueryFocus(&self) -> windows_core::Result<HWND> {
        Ok(unsafe { GetFocus() })
    }

    fn TranslateAccelerator(&self, pmsg: *const MSG) -> windows_core::Result<()> {
        if pmsg.is_null() {
            return Err(E_POINTER.into());
        }
        let frame: Option<IPreviewHandlerFrame> = self
            .state
            .borrow()
            .site
            .as_ref()
            .and_then(|site| site.cast().ok());
        if let Some(frame) = frame {
            return unsafe { frame.TranslateAccelerator(pmsg) };
        }
        Err(S_FALSE.into())
    }
}

impl IOleWindow_Impl for MarkdownPreviewHandler_Impl {
    fn GetWindow(&self) -> windows_core::Result<HWND> {
        if let Some(hwnd) = self.webview.borrow().host_hwnd() {
            return Ok(hwnd);
        }
        self.state
            .borrow()
            .parent_hwnd
            .ok_or_else(|| Error::from(E_FAIL))
    }

    fn ContextSensitiveHelp(&self, _fentermode: BOOL) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }
}

impl IObjectWithSite_Impl for MarkdownPreviewHandler_Impl {
    fn SetSite(&self, punksite: Ref<'_, IUnknown>) -> windows_core::Result<()> {
        self.state.borrow_mut().site = punksite.cloned();
        Ok(())
    }

    fn GetSite(&self, riid: *const GUID, ppvsite: *mut *mut c_void) -> windows_core::Result<()> {
        if riid.is_null() || ppvsite.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe { *ppvsite = std::ptr::null_mut() };
        let st = self.state.borrow();
        let Some(ref site) = st.site else {
            return Err(E_FAIL.into());
        };
        unsafe { site.query(riid, ppvsite).ok() }
    }
}

impl IPreviewHandlerVisuals_Impl for MarkdownPreviewHandler_Impl {
    fn SetBackgroundColor(&self, _color: COLORREF) -> windows_core::Result<()> {
        Ok(())
    }

    fn SetFont(&self, _plf: *const LOGFONTW) -> windows_core::Result<()> {
        Ok(())
    }

    fn SetTextColor(&self, _color: COLORREF) -> windows_core::Result<()> {
        Ok(())
    }
}
