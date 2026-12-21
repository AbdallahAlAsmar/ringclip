//! "Start with Windows": reads and writes the per-user `Run` registry value
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\ringclip`.

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SAM_FLAGS, REG_SZ, RegCloseKey,
    RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::{PCWSTR, w};

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Full command line that starts this executable at sign-in.
pub fn start_command() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find the program file: {e}"))?;
    Ok(format!("\"{}\"", exe.display()))
}

fn open_run_key(sam: REG_SAM_FLAGS) -> Result<HKEY, String> {
    let sub = wide(RUN_KEY);
    let mut key = HKEY::default();
    let err = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            Some(0),
            sam,
            &mut key,
        )
    };
    if err != ERROR_SUCCESS {
        return Err(format!("cannot open the Windows Run key (error {})", err.0));
    }
    Ok(key)
}

/// True when the `ringclip` value exists in the per-user `Run` key.
pub fn is_enabled() -> bool {
    unsafe {
        let Ok(key) = open_run_key(KEY_QUERY_VALUE) else {
            return false;
        };
        let mut size = 0u32;
        let err = RegQueryValueExW(key, w!("ringclip"), None, None, None, Some(&mut size));
        let _ = RegCloseKey(key);
        err == ERROR_SUCCESS
    }
}

/// Adds or removes the `ringclip` value in the per-user `Run` key.
pub fn set_enabled(enabled: bool) -> Result<(), String> {
    unsafe {
        let key = open_run_key(KEY_SET_VALUE)?;
        let err = if enabled {
            let command = start_command()?;
            let data = wide(&command);
            let bytes = std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
            RegSetValueExW(key, w!("ringclip"), None, REG_SZ, Some(bytes))
        } else {
            let err = RegDeleteValueW(key, w!("ringclip"));
            if err == ERROR_FILE_NOT_FOUND {
                ERROR_SUCCESS
            } else {
                err
            }
        };
        let _ = RegCloseKey(key);
        if err != ERROR_SUCCESS {
            return Err(format!("cannot change the Windows Run key (error {})", err.0));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_command_is_a_quoted_exe_path() {
        let cmd = start_command().expect("start command");
        assert!(cmd.starts_with('"'));
        assert!(cmd.ends_with('"'));
    }
}
