use std::ffi::c_void;

use windows::Win32::Foundation::{E_FAIL, ERROR_FILE_NOT_FOUND, WIN32_ERROR};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteTreeW, RegDeleteValueW, RegGetValueW, RegOpenKeyExW,
    RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, KEY_WRITE, REG_OPTION_NON_VOLATILE,
    REG_SZ, RRF_RT_REG_SZ,
};
use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
use windows_core::{Error, HRESULT, PCWSTR};

use crate::{dll_path, CLSID_MD_PREVIEW_HANDLER_STR};

const DISPLAY_NAME: &str = "MD Previewer";
const PREVHOST_APPID: &str = "{6d2b5079-2f0b-48dd-ab7f-97cec514d30b}";
const PREVIEW_HANDLER_SHELLEX_IID: &str = "{8895b1c6-b41f-4c1c-a562-0d564250836f}";
const PREVIEW_HANDLERS_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\PreviewHandlers";
const EXTENSIONS: &[&str] = &[".md", ".markdown", ".mdown", ".mkd", ".mkdn"];

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn check_win32(err: WIN32_ERROR) -> windows_core::Result<()> {
    if err.is_ok() {
        Ok(())
    } else {
        Err(Error::from(HRESULT::from_win32(err.0)))
    }
}

fn set_hkcu_sz(subkey: &str, value_name: Option<&str>, data: &str) -> windows_core::Result<()> {
    let subkey_w = to_wide(subkey);
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
    };
    check_win32(status)?;

    let name_w = value_name.map(to_wide);
    let name_ptr = name_w
        .as_ref()
        .map(|w| PCWSTR(w.as_ptr()))
        .unwrap_or(PCWSTR::null());
    let data_w = to_wide(data);
    let byte_slice = unsafe {
        std::slice::from_raw_parts(data_w.as_ptr() as *const u8, data_w.len() * 2)
    };

    let set_status =
        unsafe { RegSetValueExW(hkey, name_ptr, None, REG_SZ, Some(byte_slice)) };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    check_win32(set_status)
}

fn read_hkcu_default_sz(subkey: &str) -> Option<String> {
    let subkey_w = to_wide(subkey);
    let mut byte_len = 0u32;
    let probe = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR::null(),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut byte_len),
        )
    };
    if !probe.is_ok() || byte_len < 2 {
        return None;
    }

    let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            PCWSTR::null(),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut byte_len),
        )
    };
    if !status.is_ok() {
        return None;
    }
    let nul_pos = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..nul_pos]))
}

fn delete_hkcu_tree(subkey: &str) -> windows_core::Result<()> {
    let subkey_w = to_wide(subkey);
    let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, PCWSTR(subkey_w.as_ptr())) };
    if status == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    check_win32(status)
}

fn delete_hkcu_value(subkey: &str, value_name: &str) -> windows_core::Result<()> {
    let subkey_w = to_wide(subkey);
    let mut hkey = HKEY::default();
    let open_status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_w.as_ptr()),
            None,
            KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if open_status == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    check_win32(open_status)?;

    let name_w = to_wide(value_name);
    let del_status = unsafe { RegDeleteValueW(hkey, PCWSTR(name_w.as_ptr())) };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if del_status == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    check_win32(del_status)
}

/// Registers the COM Preview Handler under `HKCU\Software\Classes` (no Admin required).
pub fn register_per_user() -> windows_core::Result<()> {
    let path = dll_path().ok_or_else(|| Error::from(E_FAIL))?;
    let path_str = path.to_string_lossy();

    let clsid_key = format!(r"Software\Classes\CLSID\{CLSID_MD_PREVIEW_HANDLER_STR}");
    let inproc_key = format!(r"{clsid_key}\InprocServer32");

    set_hkcu_sz(&clsid_key, None, DISPLAY_NAME)?;
    set_hkcu_sz(&clsid_key, Some("DisplayName"), DISPLAY_NAME)?;
    set_hkcu_sz(&clsid_key, Some("AppID"), PREVHOST_APPID)?;
    set_hkcu_sz(&inproc_key, None, &path_str)?;
    set_hkcu_sz(&inproc_key, Some("ThreadingModel"), "Apartment")?;

    set_hkcu_sz(
        PREVIEW_HANDLERS_KEY,
        Some(CLSID_MD_PREVIEW_HANDLER_STR),
        DISPLAY_NAME,
    )?;

    for ext in EXTENSIONS {
        let shellex_key =
            format!(r"Software\Classes\{ext}\shellex\{PREVIEW_HANDLER_SHELLEX_IID}");
        set_hkcu_sz(&shellex_key, None, CLSID_MD_PREVIEW_HANDLER_STR)?;
    }

    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
    Ok(())
}

/// Removes per-user COM Preview Handler entries owned by MD Previewer.
/// Preserves `.md` shellex bindings if another handler (e.g. PowerToys) now owns them.
pub fn unregister_per_user() -> windows_core::Result<()> {
    for ext in EXTENSIONS {
        let shellex_key =
            format!(r"Software\Classes\{ext}\shellex\{PREVIEW_HANDLER_SHELLEX_IID}");
        if let Some(current) = read_hkcu_default_sz(&shellex_key) {
            if current.trim().eq_ignore_ascii_case(CLSID_MD_PREVIEW_HANDLER_STR) {
                let _ = delete_hkcu_tree(&shellex_key);
            }
        }
    }

    let _ = delete_hkcu_value(PREVIEW_HANDLERS_KEY, CLSID_MD_PREVIEW_HANDLER_STR);

    let clsid_key = format!(r"Software\Classes\CLSID\{CLSID_MD_PREVIEW_HANDLER_STR}");
    delete_hkcu_tree(&clsid_key)?;

    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
    Ok(())
}
