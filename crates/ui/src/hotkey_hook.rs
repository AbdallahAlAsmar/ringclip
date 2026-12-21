//! Low-level keyboard hook (`WH_KEYBOARD_LL`) backup for global hotkeys.
//!
//! Some fullscreen games consume or interfere with `WM_HOTKEY` from
//! `RegisterHotKey` even when they run at standard privileges. Running a tiny
//! `WH_KEYBOARD_LL` listener on its own thread keeps hotkeys working without
//! blocking the game's input (it always calls `CallNextHookEx` immediately) or
//! stalling on the UI message loop during menus/dialogs.
//!
//! Note: Windows UIPI still blocks both `RegisterHotKey` and `WH_KEYBOARD_LL`
//! when the foreground game runs at a strictly higher integrity level
//! (Administrator). That case requires restarting ringclip as administrator.

use ringclip_core::hotkey::{Hotkey, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::thread::JoinHandle;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN, MSG, PeekMessageW,
    PM_REMOVE, PostMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx,
    WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// `WM_APP + 5`: hotkey detected by the low-level keyboard hook.
pub(crate) const WM_APP_HOOK_HOTKEY: u32 = 0x8000 + 5;

static TARGET_HWND: AtomicIsize = AtomicIsize::new(0);
static ACTIVE_HOTKEY: AtomicU64 = AtomicU64::new(0);
static MAIN_KEY_DOWN: AtomicBool = AtomicBool::new(false);
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);

fn pack(hk: Hotkey) -> u64 {
    ((hk.modifiers as u64) << 32) | (hk.vk as u64)
}

pub(crate) struct HotkeyHook {
    thread: Option<JoinHandle<()>>,
}

impl HotkeyHook {
    pub(crate) fn start(hwnd: HWND, hotkey: Option<Hotkey>) -> Self {
        TARGET_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        set_hotkey(hotkey);
        let thread = std::thread::Builder::new()
            .name("ringclip-hotkey".into())
            .spawn(hook_thread)
            .map_err(|e| {
                tracing::warn!(error = %e, "cannot spawn hotkey hook thread");
                e
            })
            .ok();
        Self { thread }
    }

    pub(crate) fn set_hotkey(&self, hotkey: Option<Hotkey>) {
        set_hotkey(hotkey);
    }

    pub(crate) fn stop(&mut self) {
        ACTIVE_HOTKEY.store(0, Ordering::SeqCst);
        let tid = HOOK_THREAD_ID.swap(0, Ordering::SeqCst);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        TARGET_HWND.store(0, Ordering::SeqCst);
        MAIN_KEY_DOWN.store(false, Ordering::SeqCst);
    }
}

impl Drop for HotkeyHook {
    fn drop(&mut self) {
        self.stop();
    }
}

fn set_hotkey(hotkey: Option<Hotkey>) {
    let packed = hotkey.map(pack).unwrap_or(0);
    ACTIVE_HOTKEY.store(packed, Ordering::SeqCst);
    MAIN_KEY_DOWN.store(false, Ordering::SeqCst);
}

fn hook_thread() {
    let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    // Create the message queue before setting the hook.
    let mut msg = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE);
    }
    let hook = match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0) } {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!(error = %e, "SetWindowsHookExW(WH_KEYBOARD_LL) failed; using RegisterHotKey only");
            return;
        }
    };
    HOOK_THREAD_ID.store(tid, Ordering::SeqCst);
    tracing::info!("low-level keyboard hook active");
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            // WH_KEYBOARD_LL callbacks run inside GetMessageW; no extra dispatch needed.
        }
        let _ = UnhookWindowsHookEx(hook);
    }
    HOOK_THREAD_ID.store(0, Ordering::SeqCst);
}

unsafe fn current_modifiers(alt_flag: bool) -> u32 {
    unsafe {
        let mut mods = 0u32;
        if alt_flag || GetAsyncKeyState(VK_MENU.0 as i32) < 0 {
            mods |= MOD_ALT;
        }
        if GetAsyncKeyState(VK_CONTROL.0 as i32) < 0 {
            mods |= MOD_CONTROL;
        }
        if GetAsyncKeyState(VK_SHIFT.0 as i32) < 0 {
            mods |= MOD_SHIFT;
        }
        if GetAsyncKeyState(VK_LWIN.0 as i32) < 0 || GetAsyncKeyState(VK_RWIN.0 as i32) < 0 {
            mods |= MOD_WIN;
        }
        mods
    }
}

unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32 && lparam.0 != 0 {
            let packed = ACTIVE_HOTKEY.load(Ordering::Relaxed);
            if packed != 0 {
                let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
                let target_vk = (packed & 0xFFFF_FFFF) as u32;
                if kb.vkCode == target_vk {
                    let msg = wparam.0 as u32;
                    if msg == WM_KEYUP || msg == WM_SYSKEYUP {
                        MAIN_KEY_DOWN.store(false, Ordering::Relaxed);
                    } else if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
                        let target_mods = (packed >> 32) as u32;
                        let alt_flag = kb.flags.0 & LLKHF_ALTDOWN.0 != 0;
                        if current_modifiers(alt_flag) == target_mods {
                            if !MAIN_KEY_DOWN.swap(true, Ordering::Relaxed) {
                                let hwnd_raw = TARGET_HWND.load(Ordering::Relaxed);
                                if hwnd_raw != 0 {
                                    let _ = PostMessageW(
                                        Some(HWND(hwnd_raw as *mut _)),
                                        WM_APP_HOOK_HOTKEY,
                                        WPARAM(0),
                                        LPARAM(0),
                                    );
                                }
                            }
                        } else {
                            MAIN_KEY_DOWN.store(false, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_preserves_modifiers_and_vk() {
        let hk = Hotkey {
            modifiers: MOD_ALT | MOD_CONTROL,
            vk: 0x58,
        };
        let p = pack(hk);
        assert_eq!((p & 0xFFFF_FFFF) as u32, 0x58);
        assert_eq!((p >> 32) as u32, MOD_ALT | MOD_CONTROL);
    }
}
