//! Windows process elevation and UIPI integrity-level helpers.
//!
//! When a game runs as Administrator (or at a higher integrity level than
//! `ringclip.exe`), Windows User Interface Privilege Isolation (UIPI) blocks
//! `RegisterHotKey` (`WM_HOTKEY`), `WH_KEYBOARD_LL` and `GetAsyncKeyState` for
//! lower-integrity processes while that game is in the foreground.

use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE};
use windows::Win32::Security::{
    GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_ELEVATION,
    TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenElevation, TokenIntegrityLevel,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// Default Windows Medium integrity RID (`SECURITY_MANDATORY_MEDIUM_RID`).
const MEDIUM_RID: u32 = 0x2000;

/// Returns `true` when the current process is running elevated (Administrator).
pub fn is_self_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

/// Returns the mandatory integrity RID of `token` (e.g. `0x2000` Medium, `0x3000` High).
unsafe fn token_integrity_rid(token: HANDLE) -> Result<u32, windows::core::Error> {
    unsafe {
        // Aligned buffer big enough for TOKEN_MANDATORY_LABEL + a Windows SID.
        let mut buf = [0u64; 16];
        let mut ret_len = 0u32;
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buf.as_mut_ptr().cast()),
            std::mem::size_of_val(&buf) as u32,
            &mut ret_len,
        )?;
        let label = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
        let sid = label.Label.Sid;
        if sid.0.is_null() {
            return Ok(MEDIUM_RID);
        }
        let count_ptr = GetSidSubAuthorityCount(sid);
        if count_ptr.is_null() || *count_ptr == 0 {
            return Ok(MEDIUM_RID);
        }
        let last_idx = (*count_ptr - 1) as u32;
        let rid_ptr = GetSidSubAuthority(sid, last_idx);
        if rid_ptr.is_null() {
            return Ok(MEDIUM_RID);
        }
        Ok(*rid_ptr)
    }
}

/// Reads the mandatory integrity RID of process `pid`.
pub fn process_integrity_rid(pid: u32) -> Result<u32, windows::core::Error> {
    unsafe {
        let proc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
        let mut token = HANDLE::default();
        let open_tok = OpenProcessToken(proc, TOKEN_QUERY, &mut token);
        let _ = CloseHandle(proc);
        open_tok?;
        let res = token_integrity_rid(token);
        let _ = CloseHandle(token);
        res
    }
}

/// Returns `true` when `pid` appears to run at a strictly higher integrity
/// level than this process (meaning UIPI will block hotkeys while `pid` is in
/// the foreground).
pub fn is_process_higher_integrity(pid: u32) -> bool {
    if is_self_elevated() {
        return false;
    }
    let self_rid = process_integrity_rid(std::process::id()).unwrap_or(MEDIUM_RID);
    match process_integrity_rid(pid) {
        Ok(target_rid) => target_rid > self_rid,
        Err(e) => e.code() == ERROR_ACCESS_DENIED.to_hresult(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_privilege_queries_do_not_panic() {
        let _ = is_self_elevated();
        let rid = process_integrity_rid(std::process::id()).expect("self integrity RID");
        assert!(rid >= 0x1000, "unexpected integrity RID {rid:#x}");
        assert!(!is_process_higher_integrity(std::process::id()));
    }
}
