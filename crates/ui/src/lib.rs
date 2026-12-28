//! Native Win32 tray application shell: hidden message window, system tray
//! icon with notifications, global hotkey and a minimal settings window.
//!
//! Everything here uses plain Win32 APIs (no UI toolkit) so the memory and
//! CPU footprint stays minimal. Callbacks run on the UI thread inside the
//! message loop started by [`TrayApp::run`].

mod brand;
mod hotkey_hook;
mod icon;
mod icon_data;
mod overlay;
mod panel;
mod settings;
mod thumbs;

use hotkey_hook::{HotkeyHook, WM_APP_HOOK_HOTKEY, key_event};
use ringclip_core::{Config, hotkey::parse_hotkey, is_self_elevated};
use std::sync::Once;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_3DFACE, COLOR_WINDOW};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::Input::{
    GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RIDEV_INPUTSINK,
    RID_INPUT, RIM_TYPEKEYBOARD, RegisterRawInputDevices,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_ERROR, NIIF_INFO, NIIF_NOSOUND, NIIF_WARNING,
    NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW, NOTIFY_ICON_DATA_FLAGS, NIN_SELECT,
    QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
    SHQueryUserNotificationState, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

use settings::open_settings_window;

/// Tray notification severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    /// Informational balloon.
    Info,
    /// Warning balloon (for example a missing audio device).
    Warning,
    /// Error balloon (for example no hardware encoder).
    Error,
}

/// Context menu / tray commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    /// "Save clip now" was chosen.
    SaveClip,
    /// "Start/stop recording" was chosen.
    ToggleRecording,
    /// "Open clips folder" was chosen.
    OpenClipsFolder,
    /// "Play last clip" was chosen.
    PlayLastClip,
    /// "Clip menu" was chosen (also fired by the Alt+Z hotkey).
    OpenMenu,
    /// "Settings..." was chosen (also fired by a left click on the tray icon).
    OpenSettings,
    /// "Check for updates..." was chosen.
    CheckUpdates,
    /// "Restart as administrator" was chosen.
    RestartAsAdmin,
    /// "Exit" was chosen.
    Exit,
}

/// UI callbacks. All closures run on the UI thread.
pub struct UiCallbacks {
    /// Save-clip hotkey pressed.
    pub on_hotkey: Box<dyn FnMut()>,
    /// Start/stop recording hotkey pressed.
    pub on_record_hotkey: Box<dyn FnMut()>,
    /// Tray menu / icon action.
    pub on_menu: Box<dyn FnMut(MenuAction)>,
    /// Save button in the settings window. Returns `Err(message)` to keep the
    /// dialog open and show the message.
    pub on_save_settings: Box<dyn FnMut(Config) -> Result<(), String>>,
}

impl Default for UiCallbacks {
    fn default() -> Self {
        Self {
            on_hotkey: Box::new(|| {}),
            on_record_hotkey: Box::new(|| {}),
            on_menu: Box::new(|_| {}),
            on_save_settings: Box::new(|_| Ok(())),
        }
    }
}

// ---------------------------------------------------------------------------
// Window messages and IDs
// ---------------------------------------------------------------------------

/// `WM_APP + 1`: tray icon callback.
const WM_TRAY: u32 = 0x8000 + 1;
/// `WM_APP + 2`: show a balloon notification (lparam = `Box<Notice>`).
const WM_APP_NOTIFY: u32 = 0x8000 + 2;
/// `WM_APP + 3`: set the tray tooltip (lparam = `Box<String>`).
const WM_APP_STATUS: u32 = 0x8000 + 3;
/// `WM_APP + 4`: open the settings window (sent by a second app start).
const WM_APP_ACTIVATE: u32 = 0x8000 + 4;
/// `WM_APP + 6`: update a sticky progress toast (lparam = `Box<ProgressNotice>`).
/// (`WM_APP + 5` is the hotkey hook message in `hotkey_hook`.)
const WM_APP_PROGRESS: u32 = 0x8000 + 6;
const TRAY_CLASS: PCWSTR = w!("RingClipTrayWindow");
const TRAY_UID: u32 = 1;
const TIMER_TRAY_RETRY: usize = 1;
const TRAY_RETRY_MS: u32 = 2000;
/// Registered `TaskbarCreated` message sent when Explorer restarts.
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
const HOTKEY_ID: i32 = 0x5243;
const HOTKEY_RECORD_ID: i32 = 0x5244;
const HOTKEY_MENU_ID: i32 = 0x5245;
const MENU_SAVE: usize = 1001;
const MENU_SETTINGS: usize = 1002;
const MENU_EXIT: usize = 1003;
const MENU_FOLDER: usize = 1004;
const MENU_PLAY: usize = 1005;
const MENU_UPDATE: usize = 1006;
const MENU_ADMIN: usize = 1007;
const MENU_RECORD: usize = 1008;
const MENU_OVERLAY: usize = 1009;
/// Hotkey that opens the in-game clip menu.
const MENU_HOTKEY_LABEL: &str = "Alt+Z";
const HOTKEY_DEDUP: Duration = Duration::from_millis(250);

struct Notice {
    kind: NoticeKind,
    title: String,
    body: String,
}

/// Sticky progress toast payload. `clear` hides the current progress toast.
struct ProgressNotice {
    title: String,
    body: String,
    fraction: Option<f32>,
    clear: bool,
}

/// Thread-safe handle used by worker threads to talk to the UI.
#[derive(Clone)]
pub struct Notifier {
    hwnd: isize,
}

// PostMessageW is thread-safe; the handle is only used as an opaque id.
unsafe impl Send for Notifier {}

impl Notifier {
    /// Shows a tray balloon notification.
    pub fn notify(&self, kind: NoticeKind, title: &str, body: &str) {
        let payload = Box::new(Notice {
            kind,
            title: title.to_string(),
            body: body.to_string(),
        });
        let ptr = Box::into_raw(payload) as isize;
        let res = unsafe {
            PostMessageW(
                Some(HWND(self.hwnd as *mut _)),
                WM_APP_NOTIFY,
                WPARAM(0),
                LPARAM(ptr),
            )
        };
        if res.is_err() {
            // Window is gone; reclaim the payload.
            unsafe {
                drop(Box::from_raw(ptr as *mut Notice));
            }
        }
    }

    /// Shows or updates a sticky progress toast. `fraction` is 0.0..=1.0 for
    /// a real progress bar, or `None` for an animated bar.
    pub fn progress(&self, title: &str, body: &str, fraction: Option<f32>) {
        self.post_progress(ProgressNotice {
            title: title.to_string(),
            body: body.to_string(),
            fraction,
            clear: false,
        });
    }

    /// Hides the progress toast if it is shown.
    pub fn clear_progress(&self) {
        self.post_progress(ProgressNotice {
            title: String::new(),
            body: String::new(),
            fraction: None,
            clear: true,
        });
    }

    fn post_progress(&self, notice: ProgressNotice) {
        let ptr = Box::into_raw(Box::new(notice)) as isize;
        let res = unsafe {
            PostMessageW(
                Some(HWND(self.hwnd as *mut _)),
                WM_APP_PROGRESS,
                WPARAM(0),
                LPARAM(ptr),
            )
        };
        if res.is_err() {
            unsafe {
                drop(Box::from_raw(ptr as *mut ProgressNotice));
            }
        }
    }

    /// Asks the UI thread to close the tray window and end the message loop.
    pub fn quit(&self) {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.hwnd as *mut _)),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }

    /// Updates the tray tooltip text.
    pub fn set_status(&self, text: &str) {
        let payload = Box::new(text.to_string());
        let ptr = Box::into_raw(payload) as isize;
        let res = unsafe {
            PostMessageW(
                Some(HWND(self.hwnd as *mut _)),
                WM_APP_STATUS,
                WPARAM(0),
                LPARAM(ptr),
            )
        };
        if res.is_err() {
            unsafe {
                drop(Box::from_raw(ptr as *mut String));
            }
        }
    }
}

/// State owned by the tray window (lives on the UI thread).
pub(crate) struct UiShared {
    pub(crate) hwnd: HWND,
    pub(crate) config: Config,
    pub(crate) callbacks: UiCallbacks,
    pub(crate) hotkey_registered: bool,
    pub(crate) record_hotkey_registered: bool,
    pub(crate) menu_hotkey_registered: bool,
    pub(crate) hotkey_hook: Option<HotkeyHook>,
    pub(crate) last_hotkey_fire: Option<Instant>,
    pub(crate) last_record_fire: Option<Instant>,
    pub(crate) last_menu_fire: Option<Instant>,
    pub(crate) settings_hwnd: HWND,
    pub(crate) icon: HICON,
    pub(crate) last_tip: String,
    pub(crate) tray_added: bool,
}

impl UiShared {
    pub(crate) fn notifier(&self) -> Notifier {
        Notifier {
            hwnd: self.hwnd.0 as isize,
        }
    }

    /// Fires a hotkey callback, deduplicating `RegisterHotKey`, the
    /// `WH_KEYBOARD_LL` hook and raw input for the same physical press.
    /// `slot` is 0 for save clip, 1 for start/stop recording and 2 for the
    /// in-game clip menu.
    pub(crate) fn trigger_hotkey(&mut self, slot: usize, source: &'static str) {
        // The clip menu's settings page is capturing a new hotkey.
        if panel::is_capturing() {
            return;
        }
        let last = match slot {
            0 => &mut self.last_hotkey_fire,
            1 => &mut self.last_record_fire,
            _ => &mut self.last_menu_fire,
        };
        if let Some(t) = last {
            if t.elapsed() < HOTKEY_DEDUP {
                return;
            }
        }
        *last = Some(Instant::now());
        tracing::debug!(source, slot, "hotkey triggered");
        match slot {
            0 => (self.callbacks.on_hotkey)(),
            1 => (self.callbacks.on_record_hotkey)(),
            _ => panel::toggle(self),
        }
    }

    /// Registers the configured global hotkeys and arms the low-level keyboard
    /// hook backup. Returns a message if `RegisterHotKey` fails.
    pub(crate) fn apply_hotkey(&mut self) -> Result<(), String> {
        unsafe {
            if self.hotkey_registered {
                let _ = UnregisterHotKey(Some(self.hwnd), HOTKEY_ID);
                self.hotkey_registered = false;
            }
            if self.record_hotkey_registered {
                let _ = UnregisterHotKey(Some(self.hwnd), HOTKEY_RECORD_ID);
                self.record_hotkey_registered = false;
            }
            if self.menu_hotkey_registered {
                let _ = UnregisterHotKey(Some(self.hwnd), HOTKEY_MENU_ID);
                self.menu_hotkey_registered = false;
            }
            let hk = parse_hotkey(&self.config.hotkey)
                .ok_or_else(|| format!("invalid hotkey \"{}\"", self.config.hotkey))?;
            let rec = parse_hotkey(&self.config.record_hotkey);
            let menu = parse_hotkey(&self.config.menu_hotkey);
            if let Some(hook) = &self.hotkey_hook {
                hook.set_hotkeys(Some(hk), rec, menu);
            } else {
                self.hotkey_hook = Some(HotkeyHook::start(self.hwnd, Some(hk), rec, menu));
            }
            let modifiers = HOT_KEY_MODIFIERS(hk.modifiers | ringclip_core::hotkey::MOD_NOREPEAT);
            let clip_result = RegisterHotKey(Some(self.hwnd), HOTKEY_ID, modifiers, hk.vk);
            if clip_result.is_ok() {
                self.hotkey_registered = true;
            }
            let mut record_error = None;
            if let Some(rec) = rec {
                let rec_mods =
                    HOT_KEY_MODIFIERS(rec.modifiers | ringclip_core::hotkey::MOD_NOREPEAT);
                match RegisterHotKey(Some(self.hwnd), HOTKEY_RECORD_ID, rec_mods, rec.vk) {
                    Ok(()) => {
                        self.record_hotkey_registered = true;
                        tracing::info!(hotkey = %rec.label(), "record hotkey registered");
                    }
                    Err(e) => {
                        record_error = Some(format!(
                            "record hotkey {} is already in use ({e})",
                            rec.label()
                        ));
                    }
                }
            }
            if let Some(menu) = menu {
                let menu_mods =
                    HOT_KEY_MODIFIERS(menu.modifiers | ringclip_core::hotkey::MOD_NOREPEAT);
                match RegisterHotKey(Some(self.hwnd), HOTKEY_MENU_ID, menu_mods, menu.vk) {
                    Ok(()) => {
                        self.menu_hotkey_registered = true;
                        tracing::info!(hotkey = %menu.label(), "menu hotkey registered");
                    }
                    // Another app (for example the NVIDIA overlay) may own
                    // Alt+Z. The keyboard hook and raw input still catch it.
                    Err(e) => tracing::warn!(
                        hotkey = %menu.label(),
                        error = %e,
                        "menu hotkey is already in use; using the keyboard hook"
                    ),
                }
            }
            if let Err(e) = clip_result {
                // The low-level hook and raw input still catch the key.
                return Err(format!("hotkey {} is already in use ({e})", hk.label()));
            }
            if let Some(msg) = record_error {
                tracing::warn!("{msg}");
                return Err(msg);
            }
            tracing::info!(hotkey = %hk.label(), "global hotkey registered");
            Ok(())
        }
    }
}

/// Registers keyboard raw input for the tray window with `RIDEV_INPUTSINK`
/// so hotkeys also arrive while a fullscreen game has focus.
unsafe fn register_raw_keyboard(hwnd: HWND) {
    let device = RAWINPUTDEVICE {
        usUsagePage: 0x01, // generic desktop controls
        usUsage: 0x06,     // keyboard
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    };
    match unsafe {
        RegisterRawInputDevices(&[device], std::mem::size_of::<RAWINPUTDEVICE>() as u32)
    } {
        Ok(()) => tracing::info!("raw keyboard input listener active"),
        Err(e) => tracing::warn!(error = %e, "raw keyboard input registration failed"),
    }
}

/// Reads one `WM_INPUT` message and matches it against the hotkeys.
/// Returns `Some(1)` for save clip and `Some(2)` for start/stop recording.
unsafe fn raw_input_slot(lparam: LPARAM) -> Option<u32> {
    // The keyboard hook handles hotkey capture in the clip menu.
    if panel::is_capturing() {
        return None;
    }
    let handle = HRAWINPUT(lparam.0 as *mut _);
    let header_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
    // 8-byte aligned storage large enough for a keyboard RAWINPUT.
    let mut buf = [0u64; 64];
    let mut got = std::mem::size_of_val(&buf) as u32;
    let read = unsafe {
        GetRawInputData(
            handle,
            RID_INPUT,
            Some(buf.as_mut_ptr() as *mut _),
            &mut got,
            header_size,
        )
    };
    if read == u32::MAX || read == 0 {
        return None;
    }
    let raw = unsafe { &*(buf.as_ptr() as *const RAWINPUT) };
    if raw.header.dwType != RIM_TYPEKEYBOARD.0 {
        return None;
    }
    let kb = unsafe { raw.data.keyboard };
    if kb.VKey == 0 || kb.VKey == 0xFF {
        return None;
    }
    // RI_KEY_BREAK (bit 0) marks a key release.
    let down = kb.Flags & 0x01 == 0;
    // Esc exits fullscreen first, otherwise closes the clip menu.
    if down && kb.VKey == 0x1B && panel::is_open() {
        panel::request_escape();
        return None;
    }
    // Player keyboard shortcuts while watching a clip inside Alt+Z.
    if down && panel::handle_player_key(kb.VKey as u32) {
        return None;
    }
    unsafe { key_event(kb.VKey as u32, down, false) }
}

pub(crate) unsafe fn shared_from(hwnd: HWND) -> Option<&'static mut UiShared> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut UiShared;
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { &mut *ptr })
    }
}

/// Copies a Rust string into a fixed UTF-16 buffer, zero-terminated.
pub(crate) fn copy_wide(dst: &mut [u16], src: &str) {
    dst.fill(0);
    let max = dst.len().saturating_sub(1);
    for (slot, unit) in dst.iter_mut().take(max).zip(src.encode_utf16()) {
        *slot = unit;
    }
}

/// Null-terminated UTF-16 for Win32 calls.
pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `PCWSTR` pointing at a null-terminated UTF-16 buffer.
pub(crate) fn pcwstr(buf: &[u16]) -> PCWSTR {
    PCWSTR(buf.as_ptr())
}

fn register_class(
    class_name: PCWSTR,
    wnd_proc: WNDPROC,
    hinstance: HMODULE,
    background: i32,
) -> Result<(), String> {
    unsafe {
        let fallback = LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
        let app_icon = icon::app_icon();
        let icon = if app_icon.0.is_null() { fallback } else { app_icon };
        let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: wnd_proc,
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance.into(),
            hIcon: icon,
            hCursor: cursor,
            hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH(
                (background + 1) as *mut _,
            ),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: class_name,
            hIconSm: icon,
        };
        if RegisterClassExW(&wc) == 0 {
            // Class may already exist from an earlier TrayApp in the same process.
            let err = windows::core::Error::from_thread();
            if err.code() != windows::Win32::Foundation::ERROR_CLASS_ALREADY_EXISTS.into() {
                return Err(format!("RegisterClassExW failed: {err}"));
            }
        }
    }
    Ok(())
}

/// Asks an already running ringclip tray app to open its settings window.
/// Returns true when a running instance was found.
pub fn activate_running_instance() -> bool {
    unsafe {
        match FindWindowW(TRAY_CLASS, None) {
            Ok(hwnd) if !hwnd.0.is_null() => {
                PostMessageW(Some(hwnd), WM_APP_ACTIVATE, WPARAM(0), LPARAM(0)).is_ok()
            }
            _ => false,
        }
    }
}

/// The tray application. Create it, then call [`Self::run`] on the same thread.
pub struct TrayApp {
    shared: *mut UiShared,
    icon_handle: windows::Win32::UI::WindowsAndMessaging::HICON,
}

static INIT_UI: Once = Once::new();

impl TrayApp {
    /// Creates the hidden tray window, adds the tray icon and registers the
    /// configured global hotkey.
    pub fn new(config: Config, callbacks: UiCallbacks) -> Result<Self, String> {
        unsafe {
            // COM is needed for the folder picker dialog (STA on the UI thread).
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let mut config = config;
        config.normalize();
        let class_name = wide("RingClipTrayWindow");
        let hinstance = unsafe { GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW: {e}"))? };
        INIT_UI.call_once(|| {
            // Registered once per process; the class outlives individual TrayApp instances.
            let _ = register_class(pcwstr(&class_name), Some(tray_proc), hinstance, COLOR_WINDOW.0);
        });
        unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                pcwstr(&class_name),
                w!("ringclip"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .map_err(|e| format!("CreateWindowExW(tray): {e}"))?;

            let app_icon = icon::app_icon();
            let icon = if app_icon.0.is_null() {
                LoadIconW(None, IDI_APPLICATION).unwrap_or_default()
            } else {
                app_icon
            };
            let tip = "ringclip - ready";
            let taskbar_msg = RegisterWindowMessageW(w!("TaskbarCreated"));
            TASKBAR_CREATED.store(taskbar_msg, Ordering::Relaxed);
            if taskbar_msg != 0 {
                // Allow TaskbarCreated through UIPI when running elevated.
                let _ = ChangeWindowMessageFilterEx(hwnd, taskbar_msg, MSGFLT_ALLOW, None);
            }

            let shared = Box::into_raw(Box::new(UiShared {
                hwnd,
                config,
                callbacks,
                hotkey_registered: false,
                record_hotkey_registered: false,
                menu_hotkey_registered: false,
                hotkey_hook: None,
                last_hotkey_fire: None,
                last_record_fire: None,
                last_menu_fire: None,
                settings_hwnd: HWND(std::ptr::null_mut()),
                icon,
                last_tip: tip.to_string(),
                tray_added: false,
            }));
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, shared as isize);
            let shared_ref = &mut *shared;

            ensure_tray_icon(shared_ref);
            register_raw_keyboard(hwnd);

            let app = Self {
                shared,
                icon_handle: icon,
            };
            if let Err(msg) = shared_ref.apply_hotkey() {
                tracing::warn!("{msg}");
                app.notifier().notify(
                    NoticeKind::Warning,
                    "ringclip",
                    &format!("{msg}. Open Settings to choose another hotkey."),
                );
            }
            Ok(app)
        }
    }

    /// Handle for worker threads to notify the user.
    pub fn notifier(&self) -> Notifier {
        Notifier {
            hwnd: unsafe { (*self.shared).hwnd.0 as isize },
        }
    }

    /// Runs the Win32 message loop until the tray window is closed / Exit is chosen.
    pub fn run(&mut self) -> i32 {
        unsafe {
            let mut msg = MSG::default();
            loop {
                let r = GetMessageW(&mut msg, None, 0, 0);
                if !r.as_bool() {
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        self.cleanup();
        0
    }

    /// Asks the UI thread to exit the message loop (thread-safe).
    pub fn request_quit(&self) {
        let hwnd = unsafe { (*self.shared).hwnd };
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    fn cleanup(&mut self) {
        panel::close();
        overlay::destroy();
        unsafe {
            let shared = &mut *self.shared;
            if let Some(mut hook) = shared.hotkey_hook.take() {
                hook.stop();
            }
            if IsWindow(Some(shared.hwnd)).as_bool() {
                if shared.hotkey_registered {
                    let _ = UnregisterHotKey(Some(shared.hwnd), HOTKEY_ID);
                    shared.hotkey_registered = false;
                }
                if shared.record_hotkey_registered {
                    let _ = UnregisterHotKey(Some(shared.hwnd), HOTKEY_RECORD_ID);
                    shared.record_hotkey_registered = false;
                }
                if shared.menu_hotkey_registered {
                    let _ = UnregisterHotKey(Some(shared.hwnd), HOTKEY_MENU_ID);
                    shared.menu_hotkey_registered = false;
                }
                let nid = zeroed_nid(shared.hwnd);
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                let _ = DestroyWindow(shared.hwnd);
            }
            let _ = self.icon_handle;
            drop(Box::from_raw(self.shared));
        }
    }
}

impl Drop for TrayApp {
    fn drop(&mut self) {
        // If run() never happened (or returned early), still remove the tray icon.
        if !self.shared.is_null() {
            let shared = unsafe { &*self.shared };
            if unsafe { IsWindow(Some(shared.hwnd)).as_bool() } {
                unsafe {
                    let nid = zeroed_nid(shared.hwnd);
                    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                    if shared.hotkey_registered {
                        let _ = UnregisterHotKey(Some(shared.hwnd), HOTKEY_ID);
                    }
                    if shared.record_hotkey_registered {
                        let _ = UnregisterHotKey(Some(shared.hwnd), HOTKEY_RECORD_ID);
                    }
                    if shared.menu_hotkey_registered {
                        let _ = UnregisterHotKey(Some(shared.hwnd), HOTKEY_MENU_ID);
                    }
                    let _ = DestroyWindow(shared.hwnd);
                }
            }
        }
    }
}

fn zeroed_nid(hwnd: HWND) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_UID;
    nid
}

unsafe fn add_tray_icon(hwnd: HWND, tip: &str, icon: HICON) -> bool {
    unsafe {
        let mut nid = zeroed_nid(hwnd);
        nid.uFlags = NOTIFY_ICON_DATA_FLAGS(NIF_ICON.0 | NIF_MESSAGE.0 | NIF_TIP.0);
        nid.uCallbackMessage = WM_TRAY;
        nid.hIcon = icon;
        copy_wide(&mut nid.szTip, tip);
        let ok = Shell_NotifyIconW(NIM_ADD, &nid).as_bool();
        if !ok {
            tracing::warn!("Shell_NotifyIconW(NIM_ADD) failed");
        }
        ok
    }
}

unsafe fn ensure_tray_icon(shared: &mut UiShared) {
    unsafe {
        if add_tray_icon(shared.hwnd, &shared.last_tip, shared.icon) {
            shared.tray_added = true;
            let _ = KillTimer(Some(shared.hwnd), TIMER_TRAY_RETRY);
        } else {
            shared.tray_added = false;
            let _ = SetTimer(Some(shared.hwnd), TIMER_TRAY_RETRY, TRAY_RETRY_MS, None);
        }
    }
}

unsafe fn update_tooltip(hwnd: HWND, tip: &str) {
    unsafe {
        let Some(shared) = shared_from(hwnd) else {
            return;
        };
        shared.last_tip.clear();
        shared.last_tip.push_str(tip);
        let mut nid = zeroed_nid(hwnd);
        nid.uFlags = NOTIFY_ICON_DATA_FLAGS(NIF_TIP.0);
        copy_wide(&mut nid.szTip, tip);
        if !Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() {
            // Explorer may have restarted or wasn't ready at launch; re-add.
            ensure_tray_icon(shared);
        }
    }
}

fn is_fullscreen_or_busy() -> bool {
    unsafe {
        matches!(
            SHQueryUserNotificationState(),
            Ok(state)
                if state == QUNS_RUNNING_D3D_FULL_SCREEN
                    || state == QUNS_BUSY
                    || state == QUNS_PRESENTATION_MODE
        )
    }
}

unsafe fn show_balloon(hwnd: HWND, kind: NoticeKind, title: &str, body: &str) {
    // Always show the topmost click-through overlay toast and soft chime so
    // notifications remain visible and audible even when Windows suppresses
    // tray balloons inside fullscreen games.
    overlay::show_toast(kind, title, body);
    let fullscreen = is_fullscreen_or_busy();
    unsafe {
        let mut nid = zeroed_nid(hwnd);
        nid.uFlags = NOTIFY_ICON_DATA_FLAGS(NIF_INFO.0);
        let base_flag = match kind {
            NoticeKind::Info => NIIF_INFO,
            NoticeKind::Warning => NIIF_WARNING,
            NoticeKind::Error => NIIF_ERROR,
        };
        // Silence Windows' own balloon ding because our chime already plays.
        nid.dwInfoFlags = base_flag | NIIF_NOSOUND;
        copy_wide(&mut nid.szInfoTitle, title);
        copy_wide(&mut nid.szInfo, body);
        let ok = Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool();
        if !ok {
            if fullscreen {
                tracing::debug!(title, "Shell_NotifyIconW balloon suppressed/failed while fullscreen");
            } else {
                tracing::warn!(title, "Shell_NotifyIconW(NIM_MODIFY, NIF_INFO) failed");
            }
        }
    }
}

unsafe fn show_tray_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let hotkey = shared_from(hwnd)
            .map(|s| s.config.hotkey.clone())
            .unwrap_or_default();
        let save_text = if hotkey.is_empty() {
            "Save clip now".to_string()
        } else {
            format!("Save clip now\t{hotkey}")
        };
        let save_wide = wide(&save_text);
        let _ = AppendMenuW(menu, MF_STRING, MENU_SAVE, pcwstr(&save_wide));
        let rec_hotkey = shared_from(hwnd)
            .map(|s| s.config.record_hotkey.clone())
            .unwrap_or_default();
        let record_text = if rec_hotkey.is_empty() {
            "Start/stop recording".to_string()
        } else {
            format!("Start/stop recording\t{rec_hotkey}")
        };
        let record_wide = wide(&record_text);
        let _ = AppendMenuW(menu, MF_STRING, MENU_RECORD, pcwstr(&record_wide));
        let _ = AppendMenuW(menu, MF_STRING, MENU_FOLDER, w!("Open clips folder"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_PLAY, w!("Play last clip"));
        let menu_hotkey = shared_from(hwnd)
            .map(|s| s.config.menu_hotkey.clone())
            .filter(|k| !k.is_empty())
            .unwrap_or_else(|| MENU_HOTKEY_LABEL.to_string());
        let menu_text = wide(&format!("Clip menu\t{menu_hotkey}"));
        let _ = AppendMenuW(menu, MF_STRING, MENU_OVERLAY, pcwstr(&menu_text));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_SETTINGS, w!("Settings..."));
        let _ = AppendMenuW(menu, MF_STRING, MENU_UPDATE, w!("Check for updates..."));
        if !is_self_elevated() {
            let _ = AppendMenuW(menu, MF_STRING, MENU_ADMIN, w!("Restart as administrator"));
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_EXIT, w!("Exit"));
        // Bold default item: Enter or a double click saves a clip.
        let _ = SetMenuDefaultItem(menu, MENU_SAVE as u32, 0);
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // Required so the menu closes when the user clicks elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | TPM_RETURNCMD,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let action = match chosen.0 as usize {
            MENU_SAVE => Some(MenuAction::SaveClip),
            MENU_RECORD => Some(MenuAction::ToggleRecording),
            MENU_FOLDER => Some(MenuAction::OpenClipsFolder),
            MENU_PLAY => Some(MenuAction::PlayLastClip),
            MENU_OVERLAY => Some(MenuAction::OpenMenu),
            MENU_SETTINGS => Some(MenuAction::OpenSettings),
            MENU_UPDATE => Some(MenuAction::CheckUpdates),
            MENU_ADMIN => Some(MenuAction::RestartAsAdmin),
            MENU_EXIT => Some(MenuAction::Exit),
            _ => None,
        };
        if let Some(action) = action {
            dispatch_action(hwnd, action);
        }
    }
}

unsafe fn dispatch_action(hwnd: HWND, action: MenuAction) {
    unsafe {
        let Some(shared) = shared_from(hwnd) else {
            return;
        };
        if action == MenuAction::OpenSettings {
            open_settings_window(shared);
            return;
        }
        if action == MenuAction::OpenMenu {
            panel::toggle(shared);
            return;
        }
        (shared.callbacks.on_menu)(action);
    }
}

unsafe extern "system" fn tray_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_HOTKEY => {
                if let Some(shared) = shared_from(hwnd) {
                    let slot = match wparam.0 as i32 {
                        HOTKEY_RECORD_ID => 1,
                        HOTKEY_MENU_ID => 2,
                        _ => 0,
                    };
                    shared.trigger_hotkey(slot, "RegisterHotKey");
                }
                LRESULT(0)
            }
            WM_APP_HOOK_HOTKEY => {
                if let Some(shared) = shared_from(hwnd) {
                    let slot = wparam.0.saturating_sub(1).min(2);
                    shared.trigger_hotkey(slot, "WH_KEYBOARD_LL");
                }
                LRESULT(0)
            }
            WM_INPUT => {
                if let Some(slot) = raw_input_slot(lparam) {
                    if let Some(shared) = shared_from(hwnd) {
                        shared.trigger_hotkey(
                            (slot as usize).saturating_sub(1).min(2),
                            "raw input",
                        );
                    }
                }
                // Raw input requires DefWindowProcW for message cleanup.
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_TRAY => {
                let event = (lparam.0 & 0xFFFF) as u32;
                match event {
                    WM_RBUTTONUP | WM_CONTEXTMENU => show_tray_menu(hwnd),
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK | NIN_SELECT => {
                        dispatch_action(hwnd, MenuAction::OpenSettings)
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_APP_NOTIFY => {
                let ptr = lparam.0 as *mut Notice;
                if !ptr.is_null() {
                    let notice = Box::from_raw(ptr);
                    show_balloon(hwnd, notice.kind, &notice.title, &notice.body);
                }
                LRESULT(0)
            }
            WM_APP_STATUS => {
                let ptr = lparam.0 as *mut String;
                if !ptr.is_null() {
                    let text = Box::from_raw(ptr);
                    update_tooltip(hwnd, &text);
                }
                LRESULT(0)
            }
            WM_APP_ACTIVATE => {
                dispatch_action(hwnd, MenuAction::OpenSettings);
                LRESULT(0)
            }
            WM_APP_PROGRESS => {
                let ptr = lparam.0 as *mut ProgressNotice;
                if !ptr.is_null() {
                    let notice = Box::from_raw(ptr);
                    if notice.clear {
                        overlay::clear_progress();
                    } else {
                        overlay::show_progress(&notice.title, &notice.body, notice.fraction);
                    }
                }
                LRESULT(0)
            }
            WM_TIMER => {
                if wparam.0 == TIMER_TRAY_RETRY {
                    if let Some(shared) = shared_from(hwnd) {
                        ensure_tray_icon(shared);
                    }
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = KillTimer(Some(hwnd), TIMER_TRAY_RETRY);
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => {
                let taskbar_msg = TASKBAR_CREATED.load(Ordering::Relaxed);
                if taskbar_msg != 0 && msg == taskbar_msg {
                    if let Some(shared) = shared_from(hwnd) {
                        tracing::info!("TaskbarCreated received; restoring tray icon");
                        ensure_tray_icon(shared);
                    }
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
    }
}

// Keep imports used by sibling modules reachable.
#[allow(dead_code)]
fn _unused() {
    let _ = (COLOR_WINDOW, COLOR_3DFACE);
}
