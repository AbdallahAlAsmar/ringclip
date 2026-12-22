//! Settings window built from standard Win32 controls with the system UI
//! font and grouped sections.
//!
//! Sections: Clip controls (hotkey), Clips (buffer, output folder), Audio
//! (microphone, system audio mode, excluded apps), Games (allowlist and
//! blocklist), and the "start with Windows" toggle. App names come from a
//! picker of open apps, so no typing is needed.

use crate::{
    NoticeKind, UiShared, pcwstr, register_class, shared_from, wide,
};
use ringclip_audio::list_microphones;
use ringclip_core::autostart;
use ringclip_core::config::{AudioMode, BUFFER_CHOICES, MicMode, default_output_dir};
use ringclip_core::hotkey::{Hotkey, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};
use ringclip_core::{Config, hotkey::parse_hotkey};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use windows::Win32::Foundation::{COLORREF, CloseHandle, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::Graphics::Gdi::{
    COLOR_3DFACE, COLOR_WINDOWTEXT, CreateFontIndirectW, DEFAULT_GUI_FONT, DeleteObject,
    GetStockObject, GetSysColor, GetSysColorBrush, HDC, HGDIOBJ, SetBkColor, SetBkMode,
    SetTextColor, TRANSPARENT, UpdateWindow,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetKeyState, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{BOOL as CoreBool, PCWSTR, PWSTR, w};

const SETTINGS_CLASS: &str = "RingClipSettingsWindow";
const IDC_HOTKEY: i32 = 101;
const IDC_BUFFER: i32 = 102;
const IDC_OUTPUT: i32 = 103;
const IDC_BROWSE: i32 = 104;
const IDC_ALLOW: i32 = 105;
const IDC_BLOCK: i32 = 106;
const IDC_MIC: i32 = 107;
const IDC_MICDEV: i32 = 108;
const IDC_AUTOSTART: i32 = 109;
const IDC_AUDIOMODE: i32 = 110;
const IDC_EXCLUDE: i32 = 111;
const IDC_EXCLUDE_ADD: i32 = 112;
const IDC_EXCLUDE_REM: i32 = 113;
const IDC_ALLOW_ADD: i32 = 114;
const IDC_ALLOW_REM: i32 = 115;
const IDC_BLOCK_ADD: i32 = 116;
const IDC_BLOCK_REM: i32 = 117;
const IDC_DESKTOP: i32 = 118;
const IDC_MICMODE: i32 = 119;
const IDC_RECORD_HOTKEY: i32 = 120;
const IDC_PICKER_LIST: i32 = 201;
const IDC_SAVE: i32 = 1; // IDOK
const IDC_CANCEL: i32 = 2; // IDCANCEL
const BN_CLICKED_CODE: u16 = 0;
const CBN_SELCHANGE_CODE: u16 = 1;
const WIN_W: i32 = 636;
const WIN_H: i32 = 777;
const PICKER_CLASS: &str = "RingClipAppPicker";
const PICKER_W: i32 = 356;
const PICKER_H: i32 = 470;
const LBN_DBLCLK_CODE: u16 = 2;
/// Order of the entries in the "System audio" combo box.
const AUDIO_MODES: [AudioMode; 3] = [AudioMode::All, AudioMode::GameOnly, AudioMode::Exclude];
/// Order of the entries in the "Microphone mode" combo box.
const MIC_MODES: [MicMode; 2] = [MicMode::Mix, MicMode::Separate];

/// Device ids shown in the microphone combo box; index 0 is the default microphone.
static MIC_IDS: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Original window procedure of the hotkey edit controls (after subclassing).
static HOTKEY_OLD_PROC: AtomicIsize = AtomicIsize::new(0);
static RECORD_OLD_PROC: AtomicIsize = AtomicIsize::new(0);
/// System UI font used by the settings window; 0 when not created yet.
static SETTINGS_FONT: AtomicIsize = AtomicIsize::new(0);
/// Set when the app picker window has closed, ending its modal loop.
static PICKER_DONE: AtomicBool = AtomicBool::new(false);
/// App names shown in the picker (index = list box index).
static PICKER_APPS: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// App names chosen in the picker.
static PICKER_RESULT: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Creates (or focuses) the settings window, filled with the current config.
pub(crate) fn open_settings_window(shared: &mut UiShared) {
    unsafe {
        if !shared.settings_hwnd.0.is_null() && IsWindow(Some(shared.settings_hwnd)).as_bool() {
            let _ = SetForegroundWindow(shared.settings_hwnd);
            return;
        }
        let class_name = wide(SETTINGS_CLASS);
        let Ok(hinstance) = GetModuleHandleW(None) else {
            return;
        };
        static REGISTERED: std::sync::Once = std::sync::Once::new();
        REGISTERED.call_once(|| {
            let _ = register_class(
                pcwstr(&class_name),
                Some(settings_proc),
                hinstance,
                COLOR_3DFACE.0,
            );
        });
        let title = wide("ringclip Settings");
        let hwnd = match CreateWindowExW(
            WS_EX_APPWINDOW,
            pcwstr(&class_name),
            pcwstr(&title),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            WIN_W,
            WIN_H,
            None,
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                tracing::error!("cannot create settings window: {e}");
                return;
            }
        };
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, shared as *mut UiShared as isize);
        shared.settings_hwnd = hwnd;
        ensure_ui_font();
        build_controls(hwnd, &shared.config);
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = UpdateWindow(hwnd);
        let _ = SetForegroundWindow(hwnd);
    }
}

/// Creates the system message font (Segoe UI at the user's text size) once.
unsafe fn ensure_ui_font() {
    if SETTINGS_FONT.load(Ordering::Relaxed) != 0 {
        return;
    }
    unsafe {
        let mut ncm = NONCLIENTMETRICSW {
            cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        let ok = SystemParametersInfoW(
            SPI_GETNONCLIENTMETRICS,
            ncm.cbSize,
            Some(&mut ncm as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        if ok.is_ok() {
            let font = CreateFontIndirectW(&ncm.lfMessageFont);
            SETTINGS_FONT.store(font.0 as isize, Ordering::Relaxed);
        }
    }
}

/// Font for all settings controls (system UI font, or the stock GUI font).
unsafe fn ui_font() -> HGDIOBJ {
    let raw = SETTINGS_FONT.load(Ordering::Relaxed);
    if raw != 0 {
        HGDIOBJ(raw as *mut _)
    } else {
        unsafe { GetStockObject(DEFAULT_GUI_FONT) }
    }
}

struct ControlSpec {
    class: PCWSTR,
    text: String,
    style: u32,
    ex_style: u32,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: i32,
}

unsafe fn create_control(parent: HWND, hinstance: HINSTANCE, spec: &ControlSpec) -> Option<HWND> {
    unsafe {
        let class = spec.class.to_string().unwrap_or_default();
        let text = wide(&spec.text);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(spec.ex_style),
            pcwstr(&wide(&class)),
            pcwstr(&text),
            WINDOW_STYLE(spec.style),
            spec.x,
            spec.y,
            spec.w,
            spec.h,
            Some(parent),
            if spec.id != 0 {
                Some(HMENU(spec.id as usize as *mut _))
            } else {
                None
            },
            Some(hinstance),
            None,
        );
        match hwnd {
            Ok(h) => {
                let font = ui_font();
                SendMessageW(
                    h,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
                Some(h)
            }
            Err(e) => {
                tracing::warn!("cannot create control {}: {e}", spec.text);
                None
            }
        }
    }
}

unsafe fn build_controls(hwnd: HWND, cfg: &Config) {
    unsafe {
        let Ok(hinstance) = GetModuleHandleW(None) else {
            return;
        };
        let child = WS_CHILD.0 | WS_VISIBLE.0;
        let label = child;
        let edit = child | ES_AUTOHSCROLL as u32;
        let list_box = child | WS_VSCROLL.0 | LBS_NOINTEGRALHEIGHT as u32;
        let hotkey_edit = edit | ES_READONLY as u32;
        let btn = child | BS_PUSHBUTTON as u32;
        let defbtn = child | BS_DEFPUSHBUTTON as u32;
        let combo_style = child | WS_VSCROLL.0 | CBS_DROPDOWNLIST as u32;
        let check_style = child | BS_AUTOCHECKBOX as u32;
        let group_style = child | BS_GROUPBOX as u32;

        let specs: Vec<ControlSpec> = vec![
            // Section frames first so the controls sit on top of them.
            ControlSpec { class: w!("BUTTON"), text: "Clip controls".into(), style: group_style, ex_style: 0, x: 16, y: 14, w: 588, h: 112, id: 0 },
            ControlSpec { class: w!("BUTTON"), text: "Clips".into(), style: group_style, ex_style: 0, x: 16, y: 138, w: 588, h: 98, id: 0 },
            ControlSpec { class: w!("BUTTON"), text: "Audio".into(), style: group_style, ex_style: 0, x: 16, y: 244, w: 588, h: 221, id: 0 },
            ControlSpec { class: w!("BUTTON"), text: "Games".into(), style: group_style, ex_style: 0, x: 16, y: 473, w: 588, h: 172, id: 0 },
            // Clip controls.
            ControlSpec { class: w!("STATIC"), text: "Save clip hotkey:".into(), style: label, ex_style: 0, x: 32, y: 40, w: 132, h: 18, id: 0 },
            ControlSpec { class: w!("EDIT"), text: cfg.hotkey.clone(), style: hotkey_edit, ex_style: WS_EX_CLIENTEDGE.0, x: 170, y: 35, w: 150, h: 24, id: IDC_HOTKEY },
            ControlSpec { class: w!("STATIC"), text: "Click the box, then press the keys.".into(), style: label, ex_style: 0, x: 334, y: 40, w: 250, h: 18, id: 0 },
            ControlSpec { class: w!("STATIC"), text: "Record hotkey:".into(), style: label, ex_style: 0, x: 32, y: 68, w: 132, h: 18, id: 0 },
            ControlSpec { class: w!("EDIT"), text: cfg.record_hotkey.clone(), style: hotkey_edit, ex_style: WS_EX_CLIENTEDGE.0, x: 170, y: 63, w: 150, h: 24, id: IDC_RECORD_HOTKEY },
            ControlSpec { class: w!("STATIC"), text: "Same key starts and stops a recording.".into(), style: label, ex_style: 0, x: 334, y: 68, w: 250, h: 18, id: 0 },
            ControlSpec { class: w!("BUTTON"), text: "Capture the desktop at all times (no game needed)".into(), style: check_style, ex_style: 0, x: 32, y: 94, w: 540, h: 20, id: IDC_DESKTOP },
            // Clips.
            ControlSpec { class: w!("STATIC"), text: "Replay buffer:".into(), style: label, ex_style: 0, x: 32, y: 168, w: 132, h: 18, id: 0 },
            ControlSpec { class: w!("COMBOBOX"), text: String::new(), style: combo_style, ex_style: 0, x: 170, y: 163, w: 150, h: 220, id: IDC_BUFFER },
            ControlSpec { class: w!("STATIC"), text: "Output folder:".into(), style: label, ex_style: 0, x: 32, y: 200, w: 132, h: 18, id: 0 },
            ControlSpec { class: w!("EDIT"), text: String::new(), style: edit, ex_style: WS_EX_CLIENTEDGE.0, x: 170, y: 195, w: 330, h: 24, id: IDC_OUTPUT },
            ControlSpec { class: w!("BUTTON"), text: "Browse...".into(), style: btn, ex_style: 0, x: 508, y: 195, w: 80, h: 24, id: IDC_BROWSE },
            // Audio.
            ControlSpec { class: w!("BUTTON"), text: "Capture microphone".into(), style: check_style, ex_style: 0, x: 32, y: 262, w: 420, h: 20, id: IDC_MIC },
            ControlSpec { class: w!("STATIC"), text: "Microphone device:".into(), style: label, ex_style: 0, x: 32, y: 293, w: 132, h: 18, id: 0 },
            ControlSpec { class: w!("COMBOBOX"), text: String::new(), style: combo_style, ex_style: 0, x: 170, y: 288, w: 410, h: 220, id: IDC_MICDEV },
            ControlSpec { class: w!("STATIC"), text: "Microphone mode:".into(), style: label, ex_style: 0, x: 32, y: 324, w: 132, h: 18, id: 0 },
            ControlSpec { class: w!("COMBOBOX"), text: String::new(), style: combo_style, ex_style: 0, x: 170, y: 319, w: 280, h: 120, id: IDC_MICMODE },
            ControlSpec { class: w!("STATIC"), text: "System audio to record:".into(), style: label, ex_style: 0, x: 32, y: 355, w: 138, h: 18, id: 0 },
            ControlSpec { class: w!("COMBOBOX"), text: String::new(), style: combo_style, ex_style: 0, x: 170, y: 350, w: 250, h: 200, id: IDC_AUDIOMODE },
            ControlSpec { class: w!("STATIC"), text: "Apps to leave out (first running match used):".into(), style: label, ex_style: 0, x: 32, y: 381, w: 556, h: 18, id: 0 },
            ControlSpec { class: w!("LISTBOX"), text: cfg.audio_exclude.join("\r\n"), style: list_box, ex_style: WS_EX_CLIENTEDGE.0, x: 32, y: 401, w: 470, h: 54, id: IDC_EXCLUDE },
            ControlSpec { class: w!("BUTTON"), text: "Add app...".into(), style: btn, ex_style: 0, x: 506, y: 401, w: 82, h: 26, id: IDC_EXCLUDE_ADD },
            ControlSpec { class: w!("BUTTON"), text: "Remove".into(), style: btn, ex_style: 0, x: 506, y: 429, w: 82, h: 26, id: IDC_EXCLUDE_REM },
            // Games.
            ControlSpec { class: w!("STATIC"), text: "Game allowlist (empty = any fullscreen game)".into(), style: label, ex_style: 0, x: 32, y: 491, w: 556, h: 18, id: 0 },
            ControlSpec { class: w!("LISTBOX"), text: cfg.allowlist.join("\r\n"), style: list_box, ex_style: WS_EX_CLIENTEDGE.0, x: 32, y: 511, w: 470, h: 46, id: IDC_ALLOW },
            ControlSpec { class: w!("BUTTON"), text: "Add app...".into(), style: btn, ex_style: 0, x: 506, y: 511, w: 82, h: 22, id: IDC_ALLOW_ADD },
            ControlSpec { class: w!("BUTTON"), text: "Remove".into(), style: btn, ex_style: 0, x: 506, y: 535, w: 82, h: 22, id: IDC_ALLOW_REM },
            ControlSpec { class: w!("STATIC"), text: "Game blocklist: never captured".into(), style: label, ex_style: 0, x: 32, y: 565, w: 556, h: 18, id: 0 },
            ControlSpec { class: w!("LISTBOX"), text: cfg.blocklist.join("\r\n"), style: list_box, ex_style: WS_EX_CLIENTEDGE.0, x: 32, y: 585, w: 470, h: 46, id: IDC_BLOCK },
            ControlSpec { class: w!("BUTTON"), text: "Add app...".into(), style: btn, ex_style: 0, x: 506, y: 585, w: 82, h: 22, id: IDC_BLOCK_ADD },
            ControlSpec { class: w!("BUTTON"), text: "Remove".into(), style: btn, ex_style: 0, x: 506, y: 609, w: 82, h: 22, id: IDC_BLOCK_REM },
            // Bottom row.
            ControlSpec { class: w!("BUTTON"), text: "Start ringclip when Windows starts".into(), style: check_style, ex_style: 0, x: 16, y: 657, w: 420, h: 20, id: IDC_AUTOSTART },
            ControlSpec { class: w!("BUTTON"), text: "Save".into(), style: defbtn, ex_style: 0, x: 418, y: 689, w: 92, h: 28, id: IDC_SAVE },
            ControlSpec { class: w!("BUTTON"), text: "Cancel".into(), style: btn, ex_style: 0, x: 520, y: 689, w: 92, h: 28, id: IDC_CANCEL },
        ];
        for spec in &specs {
            create_control(hwnd, hinstance.into(), spec);
        }
        let _ = child;
        // Fill the app lists from the config.
        fill_listbox(hwnd, IDC_EXCLUDE, &cfg.audio_exclude);
        fill_listbox(hwnd, IDC_ALLOW, &cfg.allowlist);
        fill_listbox(hwnd, IDC_BLOCK, &cfg.blocklist);
        // The excluded-apps list only applies in "All except listed apps" mode.
        update_audio_controls(hwnd);
        // Hotkey boxes: keys pressed inside the edit control become the hotkey.
        if let Ok(edit) = GetDlgItem(Some(hwnd), IDC_HOTKEY) {
            let old = SetWindowLongPtrW(
                edit,
                GWLP_WNDPROC,
                hotkey_edit_proc as *const () as isize,
            );
            HOTKEY_OLD_PROC.store(old, Ordering::Relaxed);
        }
        if let Ok(edit) = GetDlgItem(Some(hwnd), IDC_RECORD_HOTKEY) {
            let old = SetWindowLongPtrW(
                edit,
                GWLP_WNDPROC,
                hotkey_edit_proc as *const () as isize,
            );
            RECORD_OLD_PROC.store(old, Ordering::Relaxed);
        }
        // Microphone devices: first entry is the default microphone.
        if let Ok(combo) = GetDlgItem(Some(hwnd), IDC_MICDEV) {
            let devices = list_microphones();
            let default_item = wide("(Default microphone)");
            SendMessageW(
                combo,
                CB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(default_item.as_ptr() as isize)),
            );
            let mut selected = 0isize;
            for (i, (id, name)) in devices.iter().enumerate() {
                let item = wide(name);
                SendMessageW(
                    combo,
                    CB_ADDSTRING,
                    Some(WPARAM(0)),
                    Some(LPARAM(item.as_ptr() as isize)),
                );
                if !cfg.microphone_device.is_empty() && *id == cfg.microphone_device {
                    selected = (i + 1) as isize;
                }
            }
            if let Ok(mut ids) = MIC_IDS.lock() {
                *ids = devices.into_iter().map(|(id, _)| id).collect();
            }
            SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(selected as usize)), Some(LPARAM(0)));
        }
        // Microphone mode combo box.
        if let Ok(combo) = GetDlgItem(Some(hwnd), IDC_MICMODE) {
            for mode in MIC_MODES {
                let item = wide(mode.label());
                SendMessageW(
                    combo,
                    CB_ADDSTRING,
                    Some(WPARAM(0)),
                    Some(LPARAM(item.as_ptr() as isize)),
                );
            }
            let idx = MIC_MODES
                .iter()
                .position(|&m| m == cfg.mic_mode)
                .unwrap_or(0) as isize;
            SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(idx as usize)), Some(LPARAM(0)));
        }
        // System audio mode combo box.
        if let Ok(combo) = GetDlgItem(Some(hwnd), IDC_AUDIOMODE) {
            for mode in AUDIO_MODES {
                let item = wide(mode.label());
                SendMessageW(
                    combo,
                    CB_ADDSTRING,
                    Some(WPARAM(0)),
                    Some(LPARAM(item.as_ptr() as isize)),
                );
            }
            let idx = AUDIO_MODES
                .iter()
                .position(|&m| m == cfg.audio_mode)
                .unwrap_or(0) as isize;
            SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(idx as usize)), Some(LPARAM(0)));
        }
        // Start with Windows: the registry is the source of truth.
        if let Ok(autostart_check) = GetDlgItem(Some(hwnd), IDC_AUTOSTART) {
            let check = if autostart::is_enabled() { 1isize } else { 0 };
            SendMessageW(
                autostart_check,
                BM_SETCHECK,
                Some(WPARAM(check as usize)),
                Some(LPARAM(0)),
            );
        }
        // Output folder: show the effective default when config is empty.
        if let Ok(edit_hwnd) = GetDlgItem(Some(hwnd), IDC_OUTPUT) {
            let shown = if cfg.output_dir.is_empty() {
                default_output_dir()
            } else {
                cfg.output_dir.clone()
            };
            set_text(edit_hwnd, &shown);
        }
        // Buffer combobox entries and current selection.
        if let Ok(combo) = GetDlgItem(Some(hwnd), IDC_BUFFER) {
            for secs in BUFFER_CHOICES {
                let item = wide(&buffer_label(secs));
                SendMessageW(
                    combo,
                    CB_ADDSTRING,
                    Some(WPARAM(0)),
                    Some(LPARAM(item.as_ptr() as isize)),
                );
            }
            let idx = BUFFER_CHOICES
                .iter()
                .position(|&s| s == cfg.buffer_secs)
                .unwrap_or(1) as isize;
            SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(idx as usize)), Some(LPARAM(0)));
        }
        if let Ok(mic) = GetDlgItem(Some(hwnd), IDC_MIC) {
            let check = if cfg.microphone { 1isize } else { 0 };
            SendMessageW(mic, BM_SETCHECK, Some(WPARAM(check as usize)), Some(LPARAM(0)));
        }
        update_audio_controls(hwnd);
        if let Ok(desktop) = GetDlgItem(Some(hwnd), IDC_DESKTOP) {
            let check = if cfg.capture_desktop { 1isize } else { 0 };
            SendMessageW(desktop, BM_SETCHECK, Some(WPARAM(check as usize)), Some(LPARAM(0)));
        }
    }
}

/// Label of a replay buffer choice, for example "30 seconds" or "5 minutes".
fn buffer_label(secs: u32) -> String {
    if secs >= 120 && secs % 60 == 0 {
        format!("{} minutes", secs / 60)
    } else {
        format!("{secs} seconds")
    }
}

/// Enables microphone options when mic capture is checked, and the
/// excluded-apps box only when "All except listed apps" is chosen.
unsafe fn update_audio_controls(hwnd: HWND) {
    unsafe {
        let mic_enabled = GetDlgItem(Some(hwnd), IDC_MIC)
            .ok()
            .map(|c| SendMessageW(c, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))).0 != 0)
            .unwrap_or(false);
        for id in [IDC_MICDEV, IDC_MICMODE] {
            if let Ok(ctl) = GetDlgItem(Some(hwnd), id) {
                let _ = EnableWindow(ctl, mic_enabled);
            }
        }
        let selected = GetDlgItem(Some(hwnd), IDC_AUDIOMODE)
            .ok()
            .map(|c| {
                SendMessageW(c, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0 as usize
            })
            .unwrap_or(0);
        let enable = AUDIO_MODES.get(selected) == Some(&AudioMode::Exclude);
        for id in [IDC_EXCLUDE, IDC_EXCLUDE_ADD, IDC_EXCLUDE_REM] {
            if let Ok(ctl) = GetDlgItem(Some(hwnd), id) {
                let _ = EnableWindow(ctl, enable);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// App lists (list boxes filled from a picker of open apps)
// ---------------------------------------------------------------------------

unsafe fn fill_listbox(hwnd: HWND, id: i32, items: &[String]) {
    unsafe {
        let Ok(list) = GetDlgItem(Some(hwnd), id) else {
            return;
        };
        SendMessageW(list, LB_RESETCONTENT, Some(WPARAM(0)), Some(LPARAM(0)));
        for item in items {
            add_listbox_item(list, item);
        }
    }
}

/// Adds an app name to a list box when it is not there yet.
unsafe fn add_listbox_item(list: HWND, item: &str) {
    unsafe {
        let w = wide(item);
        let found = SendMessageW(
            list,
            LB_FINDSTRINGEXACT,
            Some(WPARAM(usize::MAX)),
            Some(LPARAM(w.as_ptr() as isize)),
        )
        .0;
        if found == LB_ERR as isize {
            SendMessageW(
                list,
                LB_ADDSTRING,
                Some(WPARAM(0)),
                Some(LPARAM(w.as_ptr() as isize)),
            );
        }
    }
}

unsafe fn read_listbox(hwnd: HWND, id: i32) -> Vec<String> {
    unsafe {
        let Ok(list) = GetDlgItem(Some(hwnd), id) else {
            return Vec::new();
        };
        let count = SendMessageW(list, LB_GETCOUNT, Some(WPARAM(0)), Some(LPARAM(0)))
            .0
            .max(0) as usize;
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let len = SendMessageW(list, LB_GETTEXTLEN, Some(WPARAM(i)), Some(LPARAM(0))).0;
            if len < 0 {
                continue;
            }
            let mut buf = vec![0u16; len as usize + 1];
            SendMessageW(
                list,
                LB_GETTEXT,
                Some(WPARAM(i)),
                Some(LPARAM(buf.as_mut_ptr() as isize)),
            );
            let text = String::from_utf16_lossy(&buf[..len as usize]);
            let text = text.trim();
            if !text.is_empty() {
                out.push(text.to_string());
            }
        }
        out
    }
}

unsafe fn remove_listbox_selection(hwnd: HWND, id: i32) {
    unsafe {
        let Ok(list) = GetDlgItem(Some(hwnd), id) else {
            return;
        };
        let idx = SendMessageW(list, LB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0;
        if idx < 0 {
            return;
        }
        SendMessageW(list, LB_DELETESTRING, Some(WPARAM(idx as usize)), Some(LPARAM(0)));
        let count = SendMessageW(list, LB_GETCOUNT, Some(WPARAM(0)), Some(LPARAM(0))).0;
        if count > 0 {
            let next = idx.min(count - 1);
            SendMessageW(list, LB_SETCURSEL, Some(WPARAM(next as usize)), Some(LPARAM(0)));
        }
    }
}

/// Opens the picker and adds the chosen apps to the list box.
unsafe fn pick_apps_into(hwnd: HWND, list_id: i32) {
    unsafe {
        let existing = read_listbox(hwnd, list_id);
        let apps: Vec<String> = running_apps()
            .into_iter()
            .filter(|a| !existing.contains(a))
            .collect();
        if apps.is_empty() {
            show_error(
                hwnd,
                "No open apps found to add.\nOpen the app you want, then try again.",
            );
            return;
        }
        let chosen = open_app_picker(hwnd, &apps);
        if chosen.is_empty() {
            return;
        }
        if let Ok(list) = GetDlgItem(Some(hwnd), list_id) {
            for app in chosen {
                add_listbox_item(list, &app);
            }
        }
    }
}

/// Names of exe files that own a visible top-level window, lower-case and sorted.
fn running_apps() -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    unsafe {
        let ptr = &mut names as *mut Vec<String> as isize;
        let _ = EnumWindows(Some(enum_app_window), LPARAM(ptr));
    }
    names.sort();
    names.dedup();
    names
}

unsafe extern "system" fn enum_app_window(hwnd: HWND, lparam: LPARAM) -> CoreBool {
    unsafe {
        let names = &mut *(lparam.0 as *mut Vec<String>);
        if !IsWindowVisible(hwnd).as_bool() {
            return CoreBool(1);
        }
        if let Ok(owner) = GetWindow(hwnd, GW_OWNER) {
            if !owner.0.is_null() {
                return CoreBool(1);
            }
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if ex_style & WS_EX_TOOLWINDOW.0 != 0 {
            return CoreBool(1);
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return CoreBool(1);
        }
        if GetWindowTextLengthW(hwnd) <= 0 {
            return CoreBool(1);
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return CoreBool(1);
        }
        if let Some(name) = process_exe_name(pid) {
            if name != "ringclip.exe" {
                names.push(name);
            }
        }
        CoreBool(1)
    }
}

fn process_exe_name(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        std::path::Path::new(&path)
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
    }
}

/// Shows a modal list of open apps. Returns the chosen app names (empty when cancelled).
unsafe fn open_app_picker(owner: HWND, apps: &[String]) -> Vec<String> {
    unsafe {
        if let Ok(mut res) = PICKER_RESULT.lock() {
            res.clear();
        }
        if let Ok(mut shown) = PICKER_APPS.lock() {
            *shown = apps.to_vec();
        }
        PICKER_DONE.store(false, Ordering::Relaxed);
        let Ok(hinstance) = GetModuleHandleW(None) else {
            return Vec::new();
        };
        let class_name = wide(PICKER_CLASS);
        static REGISTERED: std::sync::Once = std::sync::Once::new();
        REGISTERED.call_once(|| {
            let _ = register_class(
                pcwstr(&class_name),
                Some(picker_proc),
                hinstance,
                COLOR_3DFACE.0,
            );
        });
        let title = wide("Add apps");
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            pcwstr(&class_name),
            pcwstr(&title),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            PICKER_W,
            PICKER_H,
            Some(owner),
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("cannot create app picker: {e}");
                return Vec::new();
            }
        };
        ensure_ui_font();
        build_picker_controls(hwnd, hinstance.into(), apps);
        // Center on the settings window.
        let mut rc = windows::Win32::Foundation::RECT::default();
        if GetWindowRect(owner, &mut rc).is_ok() {
            let x = rc.left + ((rc.right - rc.left) - PICKER_W) / 2;
            let y = rc.top + ((rc.bottom - rc.top) - PICKER_H) / 2;
            let _ = SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER);
        }
        let _ = EnableWindow(owner, false);
        let _ = SetForegroundWindow(hwnd);
        // Modal loop: wait until the picker window is destroyed.
        let mut msg = MSG::default();
        while !PICKER_DONE.load(Ordering::Relaxed) {
            let r = GetMessageW(&mut msg, None, 0, 0);
            if !r.as_bool() {
                PostQuitMessage(msg.wParam.0 as i32);
                break;
            }
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
        let _ = EnableWindow(owner, true);
        let _ = SetForegroundWindow(owner);
        PICKER_RESULT
            .lock()
            .map(|res| res.clone())
            .unwrap_or_default()
    }
}

unsafe fn build_picker_controls(hwnd: HWND, hinstance: HINSTANCE, apps: &[String]) {
    unsafe {
        let child = WS_CHILD.0 | WS_VISIBLE.0;
        let btn = child | BS_PUSHBUTTON as u32;
        let defbtn = child | BS_DEFPUSHBUTTON as u32;
        let list_style = child
            | WS_VSCROLL.0
            | WS_BORDER.0
            | LBS_NOINTEGRALHEIGHT as u32
            | LBS_EXTENDEDSEL as u32
            | LBS_NOTIFY as u32;
        let specs: Vec<ControlSpec> = vec![
            ControlSpec { class: w!("STATIC"), text: "Open apps (click one or more, then press Add):".into(), style: child, ex_style: 0, x: 14, y: 12, w: 312, h: 18, id: 0 },
            ControlSpec { class: w!("LISTBOX"), text: String::new(), style: list_style, ex_style: WS_EX_CLIENTEDGE.0, x: 14, y: 32, w: 312, h: 320, id: IDC_PICKER_LIST },
            ControlSpec { class: w!("BUTTON"), text: "Add".into(), style: defbtn, ex_style: 0, x: 148, y: 362, w: 84, h: 28, id: IDC_SAVE },
            ControlSpec { class: w!("BUTTON"), text: "Cancel".into(), style: btn, ex_style: 0, x: 242, y: 362, w: 84, h: 28, id: IDC_CANCEL },
        ];
        for spec in &specs {
            create_control(hwnd, hinstance, spec);
        }
        if let Ok(list) = GetDlgItem(Some(hwnd), IDC_PICKER_LIST) {
            for app in apps {
                add_listbox_item(list, app);
            }
        }
    }
}

/// Reads the picker selection into `PICKER_RESULT` and closes the picker.
unsafe fn picker_accept(hwnd: HWND) {
    unsafe {
        if let Ok(list) = GetDlgItem(Some(hwnd), IDC_PICKER_LIST) {
            let count = SendMessageW(list, LB_GETCOUNT, Some(WPARAM(0)), Some(LPARAM(0)))
                .0
                .max(0) as usize;
            let mut selected = Vec::new();
            if let Ok(apps) = PICKER_APPS.lock() {
                for i in 0..count {
                    let sel = SendMessageW(list, LB_GETSEL, Some(WPARAM(i)), Some(LPARAM(0))).0;
                    if sel > 0 {
                        if let Some(name) = apps.get(i) {
                            selected.push(name.clone());
                        }
                    }
                }
            }
            if let Ok(mut res) = PICKER_RESULT.lock() {
                *res = selected;
            }
        }
        let _ = DestroyWindow(hwnd);
    }
}

unsafe fn paint_on_face(wparam: WPARAM) -> LRESULT {
    unsafe {
        let hdc = HDC(wparam.0 as *mut _);
        let _ = SetBkMode(hdc, TRANSPARENT);
        let _ = SetTextColor(hdc, COLORREF(GetSysColor(COLOR_WINDOWTEXT)));
        let _ = SetBkColor(hdc, COLORREF(GetSysColor(COLOR_3DFACE)));
        LRESULT(GetSysColorBrush(COLOR_3DFACE).0 as isize)
    }
}

unsafe extern "system" fn picker_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_CTLCOLORSTATIC => paint_on_face(wparam),
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u16;
                if id == IDC_SAVE {
                    picker_accept(hwnd);
                } else if id == IDC_CANCEL {
                    let _ = DestroyWindow(hwnd);
                } else if id == IDC_PICKER_LIST && code == LBN_DBLCLK_CODE {
                    picker_accept(hwnd);
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PICKER_DONE.store(true, Ordering::Relaxed);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

/// Builds the hotkey label for a key press, or `None` when the combination
/// cannot be used (a plain key without a modifier, or an unknown key).
fn hotkey_label_from_vk(vk: u32) -> Option<String> {
    let pressed = |code: i32| unsafe { GetKeyState(code) < 0 };
    let mut modifiers = 0u32;
    if pressed(VK_CONTROL.0 as i32) {
        modifiers |= MOD_CONTROL;
    }
    if pressed(VK_MENU.0 as i32) {
        modifiers |= MOD_ALT;
    }
    if pressed(VK_SHIFT.0 as i32) {
        modifiers |= MOD_SHIFT;
    }
    if pressed(VK_LWIN.0 as i32) || pressed(VK_RWIN.0 as i32) {
        modifiers |= MOD_WIN;
    }
    let hotkey = Hotkey { modifiers, vk };
    if modifiers == 0 && !hotkey.is_function_key() {
        return None;
    }
    let label = hotkey.label();
    // Only keep labels that the config parser accepts again.
    parse_hotkey(&label).map(|_| label)
}

/// Subclass of the hotkey edit box: key presses set the hotkey text.
unsafe extern "system" fn hotkey_edit_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let is_record = GetDlgCtrlID(hwnd) == IDC_RECORD_HOTKEY;
        let old = if is_record {
            RECORD_OLD_PROC.load(Ordering::Relaxed)
        } else {
            HOTKEY_OLD_PROC.load(Ordering::Relaxed)
        };
        match msg {
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let vk = wparam.0 as u32;
                // Modifier keys alone do not finish the combination.
                let is_modifier = matches!(vk, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0..=0xA5);
                if !is_modifier {
                    if let Some(label) = hotkey_label_from_vk(vk) {
                        set_text(hwnd, &label);
                    }
                }
                return LRESULT(0);
            }
            WM_CHAR | WM_SYSCHAR | WM_PASTE | WM_CUT | WM_CLEAR | WM_UNDO => return LRESULT(0),
            WM_NCDESTROY if old != 0 => {
                let old_proc: WNDPROC = std::mem::transmute(old);
                let res = CallWindowProcW(old_proc, hwnd, msg, wparam, lparam);
                if is_record {
                    RECORD_OLD_PROC.store(0, Ordering::Relaxed);
                } else {
                    HOTKEY_OLD_PROC.store(0, Ordering::Relaxed);
                }
                return res;
            }
            _ => {}
        }
        if old != 0 {
            let old_proc: WNDPROC = std::mem::transmute(old);
            CallWindowProcW(old_proc, hwnd, msg, wparam, lparam)
        } else {
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }
}

unsafe fn set_text(hwnd: HWND, text: &str) {
    let w = wide(text);
    unsafe {
        let _ = SetWindowTextW(hwnd, pcwstr(&w));
    }
}

unsafe fn get_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd).max(0) as usize;
        let mut buf = vec![0u16; len + 1];
        let n = GetWindowTextW(hwnd, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..n.min(buf.len())])
    }
}

unsafe fn open_folder_picker(owner: HWND, initial: &str) -> Option<String> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dialog.GetOptions().ok()?;
        dialog
            .SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
            .ok()?;
        let title = wide(&format!("Select output folder (current: {initial})"));
        let _ = dialog.SetTitle(pcwstr(&title));
        dialog.Show(Some(owner)).ok()?;
        let item = dialog.GetResult().ok()?;
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let text = if name.is_null() {
            None
        } else {
            let s = name.to_string().ok();
            CoTaskMemFree(Some(name.0 as *const _));
            s
        };
        text.filter(|s| !s.is_empty())
    }
}

/// Reads the controls, validates them and calls the save callback.
/// Returns `true` when the settings were accepted and the window may close.
unsafe fn save_settings(hwnd: HWND) -> bool {
    unsafe {
        let Some(shared) = shared_from(hwnd) else {
            return false;
        };
        let hotkey_text = match GetDlgItem(Some(hwnd), IDC_HOTKEY) {
            Ok(h) => get_text(h).trim().to_string(),
            Err(_) => return false,
        };
        let Some(hotkey) = parse_hotkey(&hotkey_text) else {
            show_error(
                hwnd,
                &format!(
                    "\"{hotkey_text}\" is not a valid hotkey.\nExamples: Alt+X, Ctrl+Shift+S, F9."
                ),
            );
            return false;
        };
        let record_text = match GetDlgItem(Some(hwnd), IDC_RECORD_HOTKEY) {
            Ok(h) => get_text(h).trim().to_string(),
            Err(_) => return false,
        };
        let Some(record_hotkey) = parse_hotkey(&record_text) else {
            show_error(
                hwnd,
                &format!(
                    "\"{record_text}\" is not a valid record hotkey.\nExamples: Alt+R, Ctrl+Shift+R, F9."
                ),
            );
            return false;
        };
        let mut cfg = shared.config.clone();
        cfg.hotkey = hotkey.label();
        cfg.record_hotkey = record_hotkey.label();
        if let Ok(combo) = GetDlgItem(Some(hwnd), IDC_BUFFER) {
            let idx = SendMessageW(combo, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0;
            if idx >= 0 && (idx as usize) < BUFFER_CHOICES.len() {
                cfg.buffer_secs = BUFFER_CHOICES[idx as usize];
            }
        }
        if let Ok(edit) = GetDlgItem(Some(hwnd), IDC_OUTPUT) {
            cfg.output_dir = get_text(edit).trim().to_string();
        }
        if let Ok(combo) = GetDlgItem(Some(hwnd), IDC_AUDIOMODE) {
            let idx = SendMessageW(combo, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0;
            if idx >= 0 && (idx as usize) < AUDIO_MODES.len() {
                cfg.audio_mode = AUDIO_MODES[idx as usize];
            }
        }
        cfg.audio_exclude = read_listbox(hwnd, IDC_EXCLUDE);
        cfg.allowlist = read_listbox(hwnd, IDC_ALLOW);
        cfg.blocklist = read_listbox(hwnd, IDC_BLOCK);
        if let Ok(desktop) = GetDlgItem(Some(hwnd), IDC_DESKTOP) {
            cfg.capture_desktop = SendMessageW(desktop, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))).0 != 0;
        }
        if let Ok(mic) = GetDlgItem(Some(hwnd), IDC_MIC) {
            cfg.microphone = SendMessageW(mic, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))).0 != 0;
        }
        if let Ok(combo) = GetDlgItem(Some(hwnd), IDC_MICMODE) {
            let idx = SendMessageW(combo, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0;
            if idx >= 0 && (idx as usize) < MIC_MODES.len() {
                cfg.mic_mode = MIC_MODES[idx as usize];
            }
        }
        if let Ok(combo) = GetDlgItem(Some(hwnd), IDC_MICDEV) {
            let idx = SendMessageW(combo, CB_GETCURSEL, Some(WPARAM(0)), Some(LPARAM(0))).0;
            cfg.microphone_device = if idx > 0 {
                MIC_IDS
                    .lock()
                    .ok()
                    .and_then(|ids| ids.get((idx - 1) as usize).cloned())
                    .unwrap_or_default()
            } else {
                String::new()
            };
        }
        if let Ok(check) = GetDlgItem(Some(hwnd), IDC_AUTOSTART) {
            let enabled = SendMessageW(check, BM_GETCHECK, Some(WPARAM(0)), Some(LPARAM(0))).0 != 0;
            if let Err(msg) = autostart::set_enabled(enabled) {
                show_error(hwnd, &format!("Cannot change the Windows startup setting:\n{msg}"));
                return false;
            }
        }
        cfg.normalize();
        match (shared.callbacks.on_save_settings)(cfg.clone()) {
            Ok(()) => {
                shared.config = cfg;
                if let Err(msg) = shared.apply_hotkey() {
                    tracing::warn!("{msg}");
                    let notifier = shared.notifier();
                    notifier.notify(NoticeKind::Warning, "ringclip", &msg);
                }
                true
            }
            Err(msg) => {
                show_error(hwnd, &format!("Cannot save settings:\n{msg}"));
                false
            }
        }
    }
}

unsafe fn show_error(owner: HWND, message: &str) {
    let text = wide(message);
    let caption = wide("ringclip");
    unsafe {
        MessageBoxW(
            Some(owner),
            pcwstr(&text),
            pcwstr(&caption),
            MB_OK | MB_ICONWARNING,
        );
    }
}

unsafe extern "system" fn settings_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            // Labels and group frames paint directly on the window face color.
            WM_CTLCOLORSTATIC => paint_on_face(wparam),
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u16;
                if id == IDC_AUDIOMODE && code == CBN_SELCHANGE_CODE {
                    update_audio_controls(hwnd);
                    return LRESULT(0);
                }
                if code == BN_CLICKED_CODE {
                    match id {
                        IDC_SAVE => {
                            if save_settings(hwnd) {
                                let _ = DestroyWindow(hwnd);
                            }
                        }
                        IDC_CANCEL => {
                            let _ = DestroyWindow(hwnd);
                        }
                        IDC_MIC => update_audio_controls(hwnd),
                        IDC_EXCLUDE_ADD => pick_apps_into(hwnd, IDC_EXCLUDE),
                        IDC_EXCLUDE_REM => remove_listbox_selection(hwnd, IDC_EXCLUDE),
                        IDC_ALLOW_ADD => pick_apps_into(hwnd, IDC_ALLOW),
                        IDC_ALLOW_REM => remove_listbox_selection(hwnd, IDC_ALLOW),
                        IDC_BLOCK_ADD => pick_apps_into(hwnd, IDC_BLOCK),
                        IDC_BLOCK_REM => remove_listbox_selection(hwnd, IDC_BLOCK),
                        IDC_BROWSE => {
                            let current = GetDlgItem(Some(hwnd), IDC_OUTPUT)
                                .map(|h| get_text(h))
                                .unwrap_or_default();
                            if let Some(folder) = open_folder_picker(hwnd, &current) {
                                if let Ok(edit) = GetDlgItem(Some(hwnd), IDC_OUTPUT) {
                                    set_text(edit, &folder);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                if let Some(shared) = shared_from(hwnd) {
                    if shared.settings_hwnd == hwnd {
                        shared.settings_hwnd = HWND(std::ptr::null_mut());
                    }
                }
                let font = SETTINGS_FONT.swap(0, Ordering::Relaxed);
                if font != 0 {
                    let _ = DeleteObject(HGDIOBJ(font as *mut _));
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

