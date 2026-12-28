//! Low-level keyboard hook (`WH_KEYBOARD_LL`) and raw-input backup for
//! global hotkeys.
//!
//! Some fullscreen games consume or interfere with `WM_HOTKEY` from
//! `RegisterHotKey` even when they run at standard privileges. Two backups
//! run in addition to `RegisterHotKey`:
//!
//! * a tiny `WH_KEYBOARD_LL` listener on its own thread, and
//! * a raw-input registration (`RIDEV_INPUTSINK`) on the tray window, which
//!   receives keyboard events even while a fullscreen game has focus.
//!
//! Both report events through the same matcher, so a press is only fired once
//! per hotkey, and `UiShared::trigger_hotkey` deduplicates across sources.
//!
//! Note: Windows UIPI still blocks all three when the foreground game runs at
//! a strictly higher integrity level (Administrator). That case requires
//! restarting ringclip as administrator.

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

/// `WM_APP + 5`: hotkey detected by the low-level keyboard hook or raw input.
/// `wparam` is 1 for the clip hotkey, 2 for the recording hotkey and 3 for the
/// clip menu hotkey.
pub(crate) const WM_APP_HOOK_HOTKEY: u32 = 0x8000 + 5;

/// Number of global hotkeys: slot 0 = save clip, slot 1 = start/stop recording,
/// slot 2 = clip menu.
pub(crate) const HOTKEY_SLOTS: usize = 3;

static TARGET_HWND: AtomicIsize = AtomicIsize::new(0);
static ACTIVE_HOTKEYS: [AtomicU64; HOTKEY_SLOTS] =
    [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
static KEY_DOWN: [AtomicBool; HOTKEY_SLOTS] =
    [AtomicBool::new(false), AtomicBool::new(false), AtomicBool::new(false)];
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);

fn pack(hk: Hotkey) -> u64 {
    ((hk.modifiers as u64) << 32) | (hk.vk as u64)
}

pub(crate) struct HotkeyHook {
    thread: Option<JoinHandle<()>>,
}

impl HotkeyHook {
    pub(crate) fn start(
        hwnd: HWND,
        clip: Option<Hotkey>,
        record: Option<Hotkey>,
        menu: Option<Hotkey>,
    ) -> Self {
        TARGET_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        set_hotkeys(clip, record, menu);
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

    pub(crate) fn set_hotkeys(
        &self,
        clip: Option<Hotkey>,
        record: Option<Hotkey>,
        menu: Option<Hotkey>,
    ) {
        set_hotkeys(clip, record, menu);
    }

    pub(crate) fn stop(&mut self) {
        for slot in 0..HOTKEY_SLOTS {
            ACTIVE_HOTKEYS[slot].store(0, Ordering::SeqCst);
            KEY_DOWN[slot].store(false, Ordering::SeqCst);
        }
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
    }
}

impl Drop for HotkeyHook {
    fn drop(&mut self) {
        self.stop();
    }
}

fn set_hotkeys(clip: Option<Hotkey>, record: Option<Hotkey>, menu: Option<Hotkey>) {
    ACTIVE_HOTKEYS[0].store(clip.map(pack).unwrap_or(0), Ordering::SeqCst);
    ACTIVE_HOTKEYS[1].store(record.map(pack).unwrap_or(0), Ordering::SeqCst);
    ACTIVE_HOTKEYS[2].store(menu.map(pack).unwrap_or(0), Ordering::SeqCst);
    for latch in &KEY_DOWN {
        latch.store(false, Ordering::SeqCst);
    }
}

/// Matches one key event against the configured hotkeys.
///
/// Returns `Some(1)` for the save-clip hotkey, `Some(2)` for the start/stop
/// recording hotkey and `Some(3)` for the clip menu hotkey on a fresh key
/// press. Key releases clear the pressed latch so the next press fires again.
pub(crate) unsafe fn key_event(vk: u32, down: bool, alt_flag: bool) -> Option<u32> {
    let mut modifiers: Option<u32> = None;
    let mut fired = None;
    for slot in 0..HOTKEY_SLOTS {
        let packed = ACTIVE_HOTKEYS[slot].load(Ordering::Relaxed);
        if packed == 0 {
            continue;
        }
        let target_vk = (packed & 0xFFFF_FFFF) as u32;
        if target_vk != vk {
            continue;
        }
        if !down {
            KEY_DOWN[slot].store(false, Ordering::Relaxed);
            continue;
        }
        let mods = *modifiers.get_or_insert_with(|| unsafe { current_modifiers(alt_flag) });
        let target_mods = (packed >> 32) as u32;
        if mods == target_mods {
            if !KEY_DOWN[slot].swap(true, Ordering::Relaxed) {
                fired = Some(slot as u32 + 1);
            }
        } else {
            KEY_DOWN[slot].store(false, Ordering::Relaxed);
        }
    }
    fired
}

/// Posts the hotkey message to the tray window when a key event matches.
pub(crate) fn post_match(slot: u32) {
    let hwnd_raw = TARGET_HWND.load(Ordering::Relaxed);
    if hwnd_raw != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(hwnd_raw as *mut _)),
                WM_APP_HOOK_HOTKEY,
                WPARAM(slot as usize),
                LPARAM(0),
            );
        }
    }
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
            tracing::warn!(error = %e, "SetWindowsHookExW(WH_KEYBOARD_LL) failed; using RegisterHotKey and raw input");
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

pub(crate) unsafe fn current_modifiers(alt_flag: bool) -> u32 {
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
            let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let msg = wparam.0 as u32;
            let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
            if down || up {
                let alt_flag = kb.flags.0 & LLKHF_ALTDOWN.0 != 0;
                // While the clip menu waits for a new hotkey, the menu takes
                // the key and no global hotkey fires.
                if crate::panel::is_capturing() {
                    if down && crate::panel::capture_key(kb.vkCode, alt_flag) {
                        return LRESULT(1);
                    }
                    return CallNextHookEx(None, code, wparam, lparam);
                }
                // Esc exits fullscreen first, otherwise closes the clip menu.
                if down && kb.vkCode == 0x1B && crate::panel::is_open() {
                    crate::panel::request_escape();
                }
                // Player keyboard shortcuts while watching a clip inside Alt+Z.
                if down && crate::panel::handle_player_key(kb.vkCode) {
                    return LRESULT(1);
                }
                if let Some(slot) = key_event(kb.vkCode, down, alt_flag) {
                    post_match(slot);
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
