//! Settings window, styled with the NOXES studio brand.
//!
//! Deep Ink canvas with Carbon cards, Graphite hairlines, Vermilion for the
//! primary action, numbered Barlow Condensed section titles and Inter
//! interface text. Buttons, checkboxes, choice fields and lists are owner
//! drawn so they follow the brand tokens instead of the Windows theme.
//!
//! Layout: four numbered cards (Clip controls, Clips, Audio, Games) and a
//! bottom bar with the startup toggle and Save/Cancel. Value choices are
//! buttons that show the current value and open a branded dropdown list on
//! click, so there are no system-drawn combo boxes on the dark surface.
//!
//! App names come from a picker of open apps, so no typing is needed.

use crate::brand::{self, Face};
use crate::{NoticeKind, UiShared, pcwstr, register_class, shared_from, wide};
use ringclip_audio::list_microphones;
use ringclip_core::autostart;
use ringclip_core::config::{AudioMode, BUFFER_CHOICES, MicMode, VideoCodec, default_output_dir};
use ringclip_core::hotkey::{Hotkey, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};
use ringclip_core::{Config, hotkey::parse_hotkey};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::{
    COLORREF, CloseHandle, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DwmGetWindowAttribute, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreatePen, CreateSolidBrush, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX,
    DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DeleteObject, EndPaint, GetDC, GetStockObject, HBRUSH, HDC,
    HGDIOBJ, InvalidateRect, LineTo, MoveToEx, NULL_PEN, PAINTSTRUCT, PS_SOLID, Polygon, ReleaseDC,
    ScreenToClient, SelectObject, SetBkColor, SetBkMode, SetTextColor, UpdateWindow,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, MEASUREITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_GRAYED, ODS_SELECTED,
    ODT_BUTTON, ODT_LISTBOX,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetKeyState, IsWindowEnabled, SetCapture, TME_LEAVE, TRACKMOUSEEVENT,
    TrackMouseEvent, VK_CONTROL, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LWIN, VK_MENU,
    VK_RETURN, VK_RWIN, VK_SHIFT, VK_UP,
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
const IDC_MENU_HOTKEY: i32 = 121;
const IDC_CODEC: i32 = 122;
const IDC_FPS: i32 = 123;
const IDC_BITRATE: i32 = 124;
const IDC_MEMCAP: i32 = 125;
const IDC_SUBFOLDER: i32 = 126;
const IDC_HINT_SAVE: i32 = 301;
const IDC_HINT_EXCLUDE: i32 = 303;
const IDC_HINT_ALLOW: i32 = 304;
const IDC_HINT_BLOCK: i32 = 305;
const IDC_PICKER_LIST: i32 = 201;
const IDC_SAVE: i32 = 1; // IDOK
const IDC_CANCEL: i32 = 2; // IDCANCEL
const BN_CLICKED_CODE: u16 = 0;
const LBN_DBLCLK_CODE: u16 = 2;
const WM_MOUSELEAVE: u32 = 0x02A3;

// Client-area layout (pixels at 96 DPI, 4 px base spacing).
const CLIENT_W: i32 = 720;
const CLIENT_H: i32 = 876;
const PAD: i32 = 28;
const RIGHT: i32 = CLIENT_W - PAD;
const COL_X: i32 = 196;
/// Label and heading inset inside a card.
const INSET: i32 = PAD + 16;
const LIST_ITEM_H: i32 = 24;
const RADIUS: i32 = 3;
const CARD_RADIUS: i32 = 4;
/// Vertical shift applied to cards 03, 04 and the footer to make room for
/// the extra codec / fps / bitrate / memory cap / subfolder row in card 02.
const DY: i32 = 76;
/// Card rectangles: x, y, width, height.
const CARDS: [(i32, i32, i32, i32); 4] = [
    (PAD, 54, 664, 150),        // 01 Clip controls
    (PAD, 214, 664, 118 + DY),  // 02 Clips
    (PAD, 342 + DY, 664, 252),  // 03 Audio
    (PAD, 604 + DY, 664, 120),  // 04 Games
];
/// Numbered card titles: y, number, name.
const SECTIONS: [(i32, &str, &str); 4] = [
    (66, "01", "CLIP CONTROLS"),
    (226, "02", "CLIPS"),
    (354 + DY, "03", "AUDIO"),
    (616 + DY, "04", "GAMES"),
];
/// Outer frames drawn by the parent behind edit and list controls; the child
/// controls sit 1 px inside so the frame stays visible.
const FRAMES: [(i32, i32, i32, i32); 7] = [
    (COL_X, 87, 152, 28),
    (COL_X, 119, 152, 28),
    (COL_X, 151, 152, 28),
    (COL_X, 292, 392, 28),
    (COL_X, 524 + DY, 400, 54),
    (44, 668 + DY, 234, 46),
    (376, 668 + DY, 222, 46),
];

const DROPDOWN_CLASS: &str = "RingClipDropdown";
/// Height of one row in the open dropdown list.
const DROPDOWN_ITEM_H: i32 = 28;
/// Inner padding of the dropdown list plate.
const DROPDOWN_PAD: i32 = 4;
/// Most rows shown at once; longer lists scroll with the mouse wheel.
const DROPDOWN_MAX_ROWS: usize = 10;

const PICKER_CLASS: &str = "RingClipAppPicker";
const PICKER_CLIENT_W: i32 = 380;
const PICKER_CLIENT_H: i32 = 452;
const PICKER_PAD: i32 = 20;

/// Order of the entries in the "System audio" choice field.
const AUDIO_MODES: [AudioMode; 3] = [AudioMode::All, AudioMode::GameOnly, AudioMode::Exclude];
/// Order of the entries in the "Microphone mode" choice field.
const MIC_MODES: [MicMode; 2] = [MicMode::Mix, MicMode::Separate];
/// Order of the entries in the "Codec" choice field.
const CODEC_CHOICES: [VideoCodec; 2] = [VideoCodec::H264, VideoCodec::Hevc];
/// Order of the entries in the "FPS" choice field.
const FPS_CHOICES: [u32; 2] = [60, 30];
/// Order of the entries in the "Bitrate" choice field (0 = Auto).
const BITRATE_CHOICES: [u32; 7] = [0, 6_000, 10_000, 15_000, 20_000, 30_000, 50_000];
/// Order of the entries in the "RAM cap" choice field (MiB).
const MEMCAP_CHOICES: [u32; 6] = [128, 256, 384, 512, 768, 1024];
const TEXT_LINE: u32 = DT_SINGLELINE.0 | DT_VCENTER.0 | DT_NOPREFIX.0;

/// Device ids shown in the microphone choice; index 0 is the default microphone.
static MIC_IDS: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Device names shown in the microphone choice; index 0 is the default microphone.
static MIC_NAMES: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Original window procedure of the hotkey edit controls (after subclassing).
static HOTKEY_OLD_PROC: AtomicIsize = AtomicIsize::new(0);
static RECORD_OLD_PROC: AtomicIsize = AtomicIsize::new(0);
static MENU_OLD_PROC: AtomicIsize = AtomicIsize::new(0);
/// Set when the app picker window has closed, ending its modal loop.
static PICKER_DONE: AtomicBool = AtomicBool::new(false);
/// Hover state of the custom header close button on the settings window.
static SETTINGS_CLOSE_HOVER: AtomicBool = AtomicBool::new(false);
/// Hover state of the custom header close button on the app picker window.
static PICKER_CLOSE_HOVER: AtomicBool = AtomicBool::new(false);

const MIN_CLIENT_W: i32 = 540;
const MIN_CLIENT_H: i32 = 600;
const RESIZE_BORDER: i32 = 6;
const RESIZE_CORNER: i32 = 12;

/// Stored design-time geometry for every child control of the settings window.
struct ControlLayout {
    hwnd: isize,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    id: i32,
    font: FontKind,
}

static SETTINGS_LAYOUTS: Mutex<Vec<ControlLayout>> = Mutex::new(Vec::new());
/// Current scaled `(sx, sy)` stored for owner-drawn fonts / list item heights.
static SETTINGS_SIZE: Mutex<(i32, i32)> = Mutex::new((CLIENT_W, CLIENT_H));

fn settings_client_size() -> (i32, i32) {
    SETTINGS_SIZE
        .lock()
        .map(|s| *s)
        .unwrap_or((CLIENT_W, CLIENT_H))
}

fn settings_close_rect(cw: i32, ch: i32) -> RECT {
    let sx = cw as f32 / CLIENT_W as f32;
    let sy = ch as f32 / CLIENT_H as f32;
    RECT {
        left: ((CLIENT_W - 44) as f32 * sx).round() as i32,
        top: (12.0 * sy).round() as i32,
        right: ((CLIENT_W - 12) as f32 * sx).round() as i32,
        bottom: (40.0 * sy).round() as i32,
    }
}

const PICKER_CLOSE_RECT: RECT = RECT {
    left: PICKER_CLIENT_W - 40,
    top: 10,
    right: PICKER_CLIENT_W - 10,
    bottom: 36,
};
/// State of the open dropdown list (one at a time).
struct DropdownState {
    items: Vec<String>,
    current: usize,
    hover: Option<usize>,
    top: usize,
    visible: usize,
}
static DROPDOWN: Mutex<Option<DropdownState>> = Mutex::new(None);
/// Chosen index of the dropdown list (None when cancelled).
static DROPDOWN_RESULT: Mutex<Option<usize>> = Mutex::new(None);
/// Set when the dropdown window has closed, ending its modal loop.
static DROPDOWN_DONE: AtomicBool = AtomicBool::new(false);
/// App names shown in the picker (index = list box index).
static PICKER_APPS: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// App names chosen in the picker.
static PICKER_RESULT: Mutex<Vec<String>> = Mutex::new(Vec::new());

// ---------------------------------------------------------------------------
// Brand fonts and cached surfaces
// ---------------------------------------------------------------------------

/// Fonts used by the settings window and the picker. Created once and kept
/// for the process lifetime (a few KiB).
#[derive(Clone, Copy)]
struct UiFonts {
    label: isize,
    hint: isize,
    input: isize,
    button: isize,
    button_small: isize,
    title: isize,
    picker_title: isize,
    section: isize,
    eyebrow: isize,
    choice: isize,
    list: isize,
}

impl UiFonts {
    unsafe fn create_scaled(sf: f32) -> Self {
        let px = |base: f32| (base * sf).round().max(8.0) as i32;
        unsafe {
            Self {
                label: brand::font(Face::Medium, px(12.0)),
                hint: brand::font(Face::Regular, px(11.0)),
                input: brand::font(Face::Regular, px(13.0)),
                button: brand::font(Face::SemiBold, px(13.0)),
                button_small: brand::font(Face::SemiBold, px(11.0)),
                title: brand::font(Face::DisplayBold, px(30.0)),
                picker_title: brand::font(Face::DisplayBold, px(26.0)),
                section: brand::font(Face::DisplayBold, px(17.0)),
                eyebrow: brand::font(Face::SemiBold, px(10.0)),
                choice: brand::font(Face::Regular, px(12.0)),
                list: brand::font(Face::Regular, px(12.0)),
            }
        }
    }

    unsafe fn delete(self) {
        for raw in [
            self.label,
            self.hint,
            self.input,
            self.button,
            self.button_small,
            self.title,
            self.picker_title,
            self.section,
            self.eyebrow,
            self.choice,
            self.list,
        ] {
            if raw != 0 {
                unsafe {
                    let _ = DeleteObject(HGDIOBJ(raw as *mut _));
                }
            }
        }
    }
}

fn ui_fonts() -> &'static UiFonts {
    static FONTS: OnceLock<UiFonts> = OnceLock::new();
    FONTS.get_or_init(|| unsafe { UiFonts::create_scaled(1.0) })
}

static SCALED_FONTS: Mutex<Option<(i32, UiFonts)>> = Mutex::new(None);
/// Previous scaled font set kept alive until the next step so pending GDI paints stay valid.
static RETIRED_FONTS: Mutex<Option<UiFonts>> = Mutex::new(None);

fn active_fonts() -> UiFonts {
    if let Ok(guard) = SCALED_FONTS.lock() {
        if let Some((_, f)) = *guard {
            return f;
        }
    }
    *ui_fonts()
}

/// Ensures scaled fonts match `sf` (quantized to 5% steps). Returns `Some(fonts)`
/// when the font set changed and child controls should receive `WM_SETFONT`.
fn ensure_scaled_fonts(sf: f32) -> Option<UiFonts> {
    let pct = (sf * 20.0).round() as i32;
    if pct == 20 {
        let mut guard = SCALED_FONTS.lock().ok()?;
        if let Some((_, old)) = guard.take() {
            if let Ok(mut ret) = RETIRED_FONTS.lock() {
                if let Some(prev) = ret.replace(old) {
                    unsafe { prev.delete() };
                }
            }
            return Some(*ui_fonts());
        }
        return None;
    }
    let mut guard = SCALED_FONTS.lock().ok()?;
    if let Some((cur_pct, _)) = *guard {
        if cur_pct == pct {
            return None;
        }
    }
    let created = unsafe { UiFonts::create_scaled(pct as f32 / 20.0) };
    if let Some((_, old)) = guard.replace((pct, created)) {
        if let Ok(mut ret) = RETIRED_FONTS.lock() {
            if let Some(prev) = ret.replace(old) {
                unsafe { prev.delete() };
            }
        }
    }
    Some(created)
}

fn deep_ink_brush() -> HBRUSH {
    static BRUSH: OnceLock<isize> = OnceLock::new();
    HBRUSH(
        *BRUSH.get_or_init(|| unsafe {
            CreateSolidBrush(COLORREF(brand::DEEP_INK)).0 as isize
        }) as *mut _,
    )
}

fn carbon_brush() -> HBRUSH {
    static BRUSH: OnceLock<isize> = OnceLock::new();
    HBRUSH(
        *BRUSH.get_or_init(|| unsafe { CreateSolidBrush(COLORREF(brand::CARBON)).0 as isize })
            as *mut _,
    )
}

// ---------------------------------------------------------------------------
// Settings window lifecycle
// ---------------------------------------------------------------------------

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
                windows::Win32::Graphics::Gdi::COLOR_3DFACE.0,
            );
        });
        let style = WS_POPUP | WS_THICKFRAME | WS_SYSMENU | WS_MINIMIZEBOX | WS_VISIBLE;
        let ex = WS_EX_APPWINDOW;
        // WM_NCCALCSIZE returns 0, so outer window size equals exact client size.
        let mut work = RECT::default();
        let have_work = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut RECT as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok();
        let (pos_x, pos_y, win_w, win_h) = match shared.config.settings_bounds {
            Some([sx, sy, sw, sh]) => {
                let w = sw.clamp(MIN_CLIENT_W, if have_work { (work.right - work.left).max(MIN_CLIENT_W) } else { 4096 });
                let h = sh.clamp(MIN_CLIENT_H, if have_work { (work.bottom - work.top).max(MIN_CLIENT_H) } else { 4096 });
                let (x, y) = if have_work {
                    (
                        sx.clamp(work.left, (work.right - w).max(work.left)),
                        sy.clamp(work.top, (work.bottom - h).max(work.top)),
                    )
                } else {
                    (sx, sy)
                };
                (x, y, w, h)
            }
            None if have_work => (
                work.left + ((work.right - work.left) - CLIENT_W) / 2,
                work.top + ((work.bottom - work.top) - CLIENT_H) / 2,
                CLIENT_W,
                CLIENT_H,
            ),
            None => (CW_USEDEFAULT, CW_USEDEFAULT, CLIENT_W, CLIENT_H),
        };
        if let Ok(mut s) = SETTINGS_SIZE.lock() {
            *s = (win_w, win_h);
        }
        let title = wide("RINGCLIP — Settings");
        let hwnd = match CreateWindowExW(
            ex,
            pcwstr(&class_name),
            pcwstr(&title),
            style,
            pos_x,
            pos_y,
            win_w,
            win_h,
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
        brand_window(hwnd);
        build_controls(hwnd, &shared.config);
        if win_w != CLIENT_W || win_h != CLIENT_H {
            layout_settings_controls(hwnd, win_w, win_h);
        }
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = UpdateWindow(hwnd);
        // A short topmost flip brings the window to the front even when it is
        // opened from the clip menu over a topmost fullscreen game.
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        let _ = SetForegroundWindow(hwnd);
    }
}

/// Applies the dark title bar and the NOXES icon to a top-level window.
unsafe fn brand_window(hwnd: HWND) {
    unsafe {
        let on: u32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &on as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
        );
        // Rounded corners on Windows 11 borderless windows (no-op on Win 10).
        let corner = DWMWCP_ROUND.0 as u32;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const u32 as *const _,
            std::mem::size_of::<u32>() as u32,
        );
        let icon = crate::icon::app_icon();
        if !icon.0.is_null() {
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_SMALL as usize)),
                Some(LPARAM(icon.0 as isize)),
            );
            SendMessageW(
                hwnd,
                WM_SETICON,
                Some(WPARAM(ICON_BIG as usize)),
                Some(LPARAM(icon.0 as isize)),
            );
        }
    }
}

/// Outer window size that gives a `cw` x `ch` client area for `style`.
unsafe fn window_size_for_client(
    style: WINDOW_STYLE,
    ex: WINDOW_EX_STYLE,
    cw: i32,
    ch: i32,
) -> (i32, i32) {
    let mut rc = RECT {
        left: 0,
        top: 0,
        right: cw,
        bottom: ch,
    };
    unsafe {
        let _ = AdjustWindowRectEx(&mut rc, style, false, ex);
    }
    (rc.right - rc.left, rc.bottom - rc.top)
}

// ---------------------------------------------------------------------------
// Control creation
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum FontKind {
    Label,
    Hint,
    Input,
    List,
    Owner,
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
    font: FontKind,
}

unsafe fn set_ctl_font(ctl: HWND, font: isize) {
    if font != 0 {
        unsafe {
            SendMessageW(
                ctl,
                WM_SETFONT,
                Some(WPARAM(font as usize)),
                Some(LPARAM(1)),
            );
        }
    }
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
                let fonts = ui_fonts();
                let font = match spec.font {
                    FontKind::Label => fonts.label,
                    FontKind::Hint => fonts.hint,
                    FontKind::Input => fonts.input,
                    FontKind::List => fonts.list,
                    FontKind::Owner => 0,
                };
                set_ctl_font(h, font);
                Some(h)
            }
            Err(e) => {
                tracing::warn!("cannot create control {}: {e}", spec.text);
                None
            }
        }
    }
}

/// True for the informational label controls that use muted text.
fn is_hint_id(id: i32) -> bool {
    matches!(id, IDC_HINT_SAVE | IDC_HINT_EXCLUDE | IDC_HINT_ALLOW | IDC_HINT_BLOCK)
}

/// True for the owner-drawn checkboxes.
fn is_check_id(id: i32) -> bool {
    matches!(id, IDC_DESKTOP | IDC_MIC | IDC_AUTOSTART | IDC_SUBFOLDER)
}

/// True for the owner-drawn value choice buttons.
fn is_choice_id(id: i32) -> bool {
    matches!(
        id,
        IDC_BUFFER | IDC_CODEC | IDC_FPS | IDC_BITRATE | IDC_MEMCAP | IDC_MICDEV | IDC_MICMODE | IDC_AUDIOMODE
    )
}

/// Values shown by a choice field, in click order.
fn choice_items(id: i32) -> Vec<String> {
    match id {
        IDC_BUFFER => BUFFER_CHOICES.iter().map(|&s| buffer_label(s)).collect(),
        IDC_CODEC => CODEC_CHOICES.iter().map(|c| c.label().to_string()).collect(),
        IDC_FPS => FPS_CHOICES.iter().map(|&f| format!("{f} fps")).collect(),
        IDC_BITRATE => BITRATE_CHOICES
            .iter()
            .map(|&kbps| {
                if kbps == 0 {
                    "Auto".to_string()
                } else {
                    format!("{} Mbps", kbps / 1000)
                }
            })
            .collect(),
        IDC_MEMCAP => MEMCAP_CHOICES.iter().map(|&mb| format!("{mb} MB")).collect(),
        IDC_MICDEV => {
            let mut items = vec!["(Default microphone)".to_string()];
            if let Ok(names) = MIC_NAMES.lock() {
                items.extend(names.iter().cloned());
            }
            items
        }
        IDC_MICMODE => MIC_MODES.iter().map(|m| m.label().to_string()).collect(),
        IDC_AUDIOMODE => AUDIO_MODES.iter().map(|m| m.label().to_string()).collect(),
        _ => Vec::new(),
    }
}

/// Current index of a choice control (stored in its window user data).
unsafe fn choice_index(ctl: HWND) -> usize {
    unsafe { GetWindowLongPtrW(ctl, GWLP_USERDATA).max(0) as usize }
}

unsafe fn choice_index_by_id(hwnd: HWND, id: i32) -> usize {
    unsafe {
        GetDlgItem(Some(hwnd), id)
            .map(|ctl| choice_index(ctl))
            .unwrap_or(0)
    }
}

unsafe fn set_choice_by_id(hwnd: HWND, id: i32, index: usize) {
    unsafe {
        let Ok(ctl) = GetDlgItem(Some(hwnd), id) else {
            return;
        };
        let items = choice_items(id);
        let idx = if items.is_empty() { 0 } else { index % items.len() };
        SetWindowLongPtrW(ctl, GWLP_USERDATA, idx as isize);
        if let Some(label) = items.get(idx) {
            set_text(ctl, label);
        }
        let _ = InvalidateRect(Some(ctl), None, false);
    }
}

/// Opens the dropdown list for a choice field and stores the picked value.
unsafe fn open_dropdown(hwnd: HWND, id: i32) {
    unsafe {
        let Ok(ctl) = GetDlgItem(Some(hwnd), id) else {
            return;
        };
        if !IsWindowEnabled(ctl).as_bool() {
            return;
        }
        let items = choice_items(id);
        if items.is_empty() {
            return;
        }
        let current = choice_index(ctl);
        if let Some(idx) = show_dropdown(hwnd, ctl, items, current) {
            set_choice_by_id(hwnd, id, idx);
            if id == IDC_AUDIOMODE {
                update_audio_controls(hwnd);
            }
        }
    }
}

/// Shows the dropdown list under a choice field and waits for a pick.
/// Returns the chosen index, or `None` when the list is closed without a pick.
unsafe fn show_dropdown(
    owner: HWND,
    ctl: HWND,
    items: Vec<String>,
    current: usize,
) -> Option<usize> {
    unsafe {
        let Ok(hinstance) = GetModuleHandleW(None) else {
            return None;
        };
        let class_name = wide(DROPDOWN_CLASS);
        static REGISTERED: std::sync::Once = std::sync::Once::new();
        REGISTERED.call_once(|| {
            // -1 gives a null background brush: the dropdown paints itself.
            if let Err(e) = register_class(
                pcwstr(&class_name),
                Some(dropdown_proc),
                hinstance,
                -1,
            ) {
                tracing::warn!("cannot register dropdown class: {e}");
            }
        });
        let fonts = ui_fonts();
        let screen_w = GetSystemMetrics(SM_CXSCREEN).max(320);
        let screen_h = GetSystemMetrics(SM_CYSCREEN).max(240);
        // Size the list to the widest item, at least as wide as the field.
        let mut field = RECT::default();
        let _ = GetWindowRect(ctl, &mut field);
        let mut text_w = 0;
        let dc = GetDC(Some(ctl));
        if !dc.0.is_null() {
            for item in &items {
                let (tw, _) = brand::text_extent(dc, item, brand::hgdi(fonts.choice));
                text_w = text_w.max(tw);
            }
            ReleaseDC(Some(ctl), dc);
        }
        let width = (field.right - field.left)
            .max(text_w + 44)
            .min(screen_w - 16)
            .max(120);
        let visible = items.len().clamp(1, DROPDOWN_MAX_ROWS);
        let height = visible as i32 * DROPDOWN_ITEM_H + DROPDOWN_PAD * 2;
        let mut x = field.left.min(screen_w - width - 8).max(8);
        let mut y = field.bottom + 2;
        if y + height > screen_h - 8 {
            y = field.top - height - 2;
        }
        if y < 8 {
            y = 8;
        }
        if x < 8 {
            x = 8;
        }
        // Start the visible window at the current value when it is far down.
        let top = if current >= visible {
            (current + 1 - visible).min(items.len() - visible)
        } else {
            0
        };
        if let Ok(mut guard) = DROPDOWN.lock() {
            *guard = Some(DropdownState {
                items,
                current,
                hover: None,
                top,
                visible,
            });
        }
        if let Ok(mut res) = DROPDOWN_RESULT.lock() {
            *res = None;
        }
        DROPDOWN_DONE.store(false, Ordering::Relaxed);
        let title = wide("");
        let hwnd = match CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            pcwstr(&class_name),
            pcwstr(&title),
            WS_POPUP,
            x,
            y,
            width,
            height,
            Some(owner),
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("cannot create dropdown list: {e}");
                if let Ok(mut guard) = DROPDOWN.lock() {
                    *guard = None;
                }
                return None;
            }
        };
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetCapture(hwnd);
        // Modal loop: wait until the dropdown window is destroyed.
        let mut msg = MSG::default();
        while !DROPDOWN_DONE.load(Ordering::Relaxed) {
            let r = GetMessageW(&mut msg, None, 0, 0);
            if !r.as_bool() {
                PostQuitMessage(msg.wParam.0 as i32);
                break;
            }
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
        if let Ok(mut guard) = DROPDOWN.lock() {
            *guard = None;
        }
        DROPDOWN_RESULT.lock().ok().and_then(|res| *res)
    }
}

/// Index of the dropdown row under a client y coordinate.
fn dropdown_row_at(st: &DropdownState, y: i32) -> Option<usize> {
    let rel = y - DROPDOWN_PAD;
    if rel < 0 {
        return None;
    }
    let row = (rel / DROPDOWN_ITEM_H) as usize;
    if row >= st.visible {
        return None;
    }
    let idx = st.top + row;
    if idx < st.items.len() { Some(idx) } else { None }
}

unsafe fn paint_dropdown(hwnd: HWND) {
    unsafe {
        let snapshot = DROPDOWN.lock().ok().and_then(|guard| {
            guard.as_ref().map(|st| {
                (
                    st.items.clone(),
                    st.current,
                    st.hover,
                    st.top,
                    st.visible,
                )
            })
        });
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);
        brand::plate(dc, client, brand::CARBON, Some(brand::GRAPHITE), CARD_RADIUS);
        if let Some((items, current, hover, top, visible)) = snapshot {
            for row in 0..visible {
                let idx = top + row;
                let Some(label) = items.get(idx) else {
                    break;
                };
                let top_y = DROPDOWN_PAD + row as i32 * DROPDOWN_ITEM_H;
                let row_rc = RECT {
                    left: 1,
                    top: top_y,
                    right: client.right - 1,
                    bottom: top_y + DROPDOWN_ITEM_H,
                };
                let is_hover = hover == Some(idx);
                let is_current = idx == current;
                if is_hover {
                    brand::fill_rect(dc, row_rc, brand::CARBON_HOVER);
                }
                if is_hover || is_current {
                    brand::fill_rect(
                        dc,
                        RECT {
                            left: row_rc.left + 3,
                            top: row_rc.top + 6,
                            right: row_rc.left + 5,
                            bottom: row_rc.bottom - 6,
                        },
                        brand::VERMILION,
                    );
                }
                brand::draw_text(
                    dc,
                    label,
                    RECT {
                        left: row_rc.left + 14,
                        top: row_rc.top,
                        right: row_rc.right - 10,
                        bottom: row_rc.bottom,
                    },
                    brand::hgdi(active_fonts().choice),
                    brand::CHALK,
                    TEXT_LINE | DT_LEFT.0 | DT_END_ELLIPSIS.0,
                    0,
                );
            }
            // Slim scroll marker when the list is longer than the visible rows.
            if items.len() > visible && !items.is_empty() {
                let track_top = client.top + DROPDOWN_PAD + 2;
                let track_bottom = client.bottom - DROPDOWN_PAD - 2;
                let track_h = (track_bottom - track_top).max(1);
                let thumb_h = (track_h * visible as i32 / items.len() as i32).max(12);
                let max_top = (items.len() - visible).max(1) as i32;
                let thumb_top = track_top + (track_h - thumb_h) * top as i32 / max_top;
                brand::fill_round(
                    dc,
                    RECT {
                        left: client.right - 6,
                        top: thumb_top,
                        right: client.right - 3,
                        bottom: thumb_top + thumb_h,
                    },
                    brand::GRAPHITE,
                    1,
                );
            }
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

/// Closes the dropdown list and keeps the result (None when cancelled).
unsafe fn dropdown_finish(hwnd: HWND, result: Option<usize>) {
    unsafe {
        if let Ok(mut res) = DROPDOWN_RESULT.lock() {
            *res = result;
        }
        let _ = DestroyWindow(hwnd);
    }
}

/// Moves the highlight to the dropdown row under a client y coordinate.
unsafe fn dropdown_point(hwnd: HWND, y: i32) {
    unsafe {
        let changed = if let Ok(mut guard) = DROPDOWN.lock() {
            if let Some(st) = guard.as_mut() {
                let next = dropdown_row_at(st, y);
                if st.hover != next {
                    st.hover = next;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

/// Scrolls the visible window of a long dropdown list by `delta` rows.
unsafe fn dropdown_scroll(hwnd: HWND, delta: i32) {
    unsafe {
        let changed = if let Ok(mut guard) = DROPDOWN.lock() {
            if let Some(st) = guard.as_mut() {
                let len = st.items.len();
                if len <= st.visible {
                    false
                } else {
                    let max_top = (len - st.visible) as i32;
                    let next = (st.top as i32 + delta).clamp(0, max_top) as usize;
                    if next != st.top {
                        st.top = next;
                        true
                    } else {
                        false
                    }
                }
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

/// Moves the dropdown highlight by a keyboard step, scrolling when needed.
unsafe fn dropdown_step(hwnd: HWND, step: i32, jump: Option<usize>) {
    unsafe {
        let changed = if let Ok(mut guard) = DROPDOWN.lock() {
            if let Some(st) = guard.as_mut() {
                let len = st.items.len() as i32;
                if len == 0 {
                    false
                } else {
                    let target = match jump {
                        Some(end) => {
                            if end == 0 { 0 } else { len - 1 }
                        }
                        None => match st.hover {
                            Some(h) => (h as i32 + step).clamp(0, len - 1),
                            None => st.current as i32,
                        },
                    } as usize;
                    st.hover = Some(target);
                    if target < st.top {
                        st.top = target;
                    } else if target >= st.top + st.visible {
                        st.top = target + 1 - st.visible;
                    }
                    true
                }
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

unsafe extern "system" fn dropdown_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                paint_dropdown(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_MOUSEMOVE => {
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                dropdown_point(hwnd, y);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let mut client = RECT::default();
                let _ = GetClientRect(hwnd, &mut client);
                let inside = x >= 0 && y >= 0 && x < client.right && y < client.bottom;
                let picked = if inside {
                    DROPDOWN
                        .lock()
                        .ok()
                        .and_then(|guard| guard.as_ref().and_then(|st| dropdown_row_at(st, y)))
                } else {
                    None
                };
                dropdown_finish(hwnd, picked);
                LRESULT(0)
            }
            WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                dropdown_finish(hwnd, None);
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let rows = (delta / 120) * 3;
                dropdown_scroll(hwnd, -rows);
                LRESULT(0)
            }
            WM_KEYDOWN => {
                let vk = wparam.0 as u16;
                if vk == VK_ESCAPE.0 {
                    dropdown_finish(hwnd, None);
                } else if vk == VK_RETURN.0 {
                    let picked = DROPDOWN
                        .lock()
                        .ok()
                        .and_then(|guard| guard.as_ref().and_then(|st| st.hover));
                    dropdown_finish(hwnd, picked);
                } else if vk == VK_DOWN.0 {
                    dropdown_step(hwnd, 1, None);
                } else if vk == VK_UP.0 {
                    dropdown_step(hwnd, -1, None);
                } else if vk == VK_HOME.0 {
                    dropdown_step(hwnd, 0, Some(0));
                } else if vk == VK_END.0 {
                    dropdown_step(hwnd, 0, Some(1));
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                dropdown_finish(hwnd, None);
                LRESULT(0)
            }
            WM_DESTROY => {
                DROPDOWN_DONE.store(true, Ordering::Relaxed);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

unsafe fn build_controls(hwnd: HWND, cfg: &Config) {
    unsafe {
        let Ok(hinstance) = GetModuleHandleW(None) else {
            return;
        };
        let child = WS_CHILD.0 | WS_VISIBLE.0;
        let static_style = child;
        let edit = child | ES_AUTOHSCROLL as u32;
        let hotkey_edit = edit | ES_READONLY as u32;
        let list_box = child
            | WS_VSCROLL.0
            | LBS_NOINTEGRALHEIGHT as u32
            | LBS_OWNERDRAWFIXED as u32
            | LBS_HASSTRINGS as u32;
        let owner_btn = child | BS_OWNERDRAW as u32 | WS_TABSTOP.0;

        let specs: Vec<ControlSpec> = vec![
            // ---- 01 Clip controls -------------------------------------------------
            ControlSpec { class: w!("STATIC"), text: "Save clip hotkey".into(), style: static_style, ex_style: 0, x: INSET, y: 92, w: 140, h: 18, id: 0, font: FontKind::Label },
            ControlSpec { class: w!("EDIT"), text: cfg.hotkey.clone(), style: hotkey_edit, ex_style: 0, x: COL_X + 1, y: 88, w: 150, h: 26, id: IDC_HOTKEY, font: FontKind::Input },
            ControlSpec { class: w!("STATIC"), text: "Record hotkey".into(), style: static_style, ex_style: 0, x: INSET, y: 124, w: 140, h: 18, id: 0, font: FontKind::Label },
            ControlSpec { class: w!("EDIT"), text: cfg.record_hotkey.clone(), style: hotkey_edit, ex_style: 0, x: COL_X + 1, y: 120, w: 150, h: 26, id: IDC_RECORD_HOTKEY, font: FontKind::Input },
            ControlSpec { class: w!("STATIC"), text: "Clip menu hotkey".into(), style: static_style, ex_style: 0, x: INSET, y: 156, w: 140, h: 18, id: 0, font: FontKind::Label },
            ControlSpec { class: w!("EDIT"), text: cfg.menu_hotkey.clone(), style: hotkey_edit, ex_style: 0, x: COL_X + 1, y: 152, w: 150, h: 26, id: IDC_MENU_HOTKEY, font: FontKind::Input },
            ControlSpec { class: w!("BUTTON"), text: "Capture the desktop at all times (no game needed)".into(), style: owner_btn, ex_style: 0, x: COL_X, y: 182, w: 440, h: 20, id: IDC_DESKTOP, font: FontKind::Owner },
            // ---- 02 Clips ---------------------------------------------------------
            ControlSpec { class: w!("STATIC"), text: "Replay buffer".into(), style: static_style, ex_style: 0, x: INSET, y: 261, w: 140, h: 18, id: 0, font: FontKind::Label },
            ControlSpec { class: w!("BUTTON"), text: String::new(), style: owner_btn, ex_style: 0, x: COL_X, y: 256, w: 180, h: 28, id: IDC_BUFFER, font: FontKind::Owner },
            ControlSpec { class: w!("STATIC"), text: "Output folder".into(), style: static_style, ex_style: 0, x: INSET, y: 297, w: 140, h: 18, id: 0, font: FontKind::Label },
            ControlSpec { class: w!("EDIT"), text: String::new(), style: edit, ex_style: 0, x: COL_X + 1, y: 293, w: 390, h: 26, id: IDC_OUTPUT, font: FontKind::Input },
            ControlSpec { class: w!("BUTTON"), text: "Browse…".into(), style: owner_btn, ex_style: 0, x: 596, y: 292, w: 96, h: 28, id: IDC_BROWSE, font: FontKind::Owner },
            ControlSpec { class: w!("STATIC"), text: "Codec / FPS / Bitrate".into(), style: static_style, ex_style: 0, x: INSET, y: 333, w: 144, h: 18, id: 0, font: FontKind::Label },
            ControlSpec { class: w!("BUTTON"), text: String::new(), style: owner_btn, ex_style: 0, x: COL_X, y: 328, w: 112, h: 28, id: IDC_CODEC, font: FontKind::Owner },
            ControlSpec { class: w!("BUTTON"), text: String::new(), style: owner_btn, ex_style: 0, x: 316, y: 328, w: 96, h: 28, id: IDC_FPS, font: FontKind::Owner },
            ControlSpec { class: w!("BUTTON"), text: String::new(), style: owner_btn, ex_style: 0, x: 420, y: 328, w: 140, h: 28, id: IDC_BITRATE, font: FontKind::Owner },
            ControlSpec { class: w!("STATIC"), text: "Memory cap".into(), style: static_style, ex_style: 0, x: INSET, y: 369, w: 140, h: 18, id: 0, font: FontKind::Label },
            ControlSpec { class: w!("BUTTON"), text: String::new(), style: owner_btn, ex_style: 0, x: COL_X, y: 364, w: 120, h: 28, id: IDC_MEMCAP, font: FontKind::Owner },
            ControlSpec { class: w!("BUTTON"), text: "Save each game in its own subfolder".into(), style: owner_btn, ex_style: 0, x: 336, y: 367, w: 320, h: 22, id: IDC_SUBFOLDER, font: FontKind::Owner },
            // ---- 03 Audio ---------------------------------------------------------
            ControlSpec { class: w!("BUTTON"), text: "Capture microphone".into(), style: owner_btn, ex_style: 0, x: COL_X, y: 384 + DY, w: 400, h: 22, id: IDC_MIC, font: FontKind::Owner },
            ControlSpec { class: w!("STATIC"), text: "Microphone".into(), style: static_style, ex_style: 0, x: INSET, y: 417 + DY, w: 140, h: 18, id: 0, font: FontKind::Label },
            ControlSpec { class: w!("BUTTON"), text: String::new(), style: owner_btn, ex_style: 0, x: COL_X, y: 412 + DY, w: 480, h: 28, id: IDC_MICDEV, font: FontKind::Owner },
            ControlSpec { class: w!("STATIC"), text: "Microphone mode".into(), style: static_style, ex_style: 0, x: INSET, y: 453 + DY, w: 140, h: 18, id: 0, font: FontKind::Label },
            ControlSpec { class: w!("BUTTON"), text: String::new(), style: owner_btn, ex_style: 0, x: COL_X, y: 448 + DY, w: 300, h: 28, id: IDC_MICMODE, font: FontKind::Owner },
            ControlSpec { class: w!("STATIC"), text: "System audio".into(), style: static_style, ex_style: 0, x: INSET, y: 489 + DY, w: 140, h: 18, id: 0, font: FontKind::Label },
            ControlSpec { class: w!("BUTTON"), text: String::new(), style: owner_btn, ex_style: 0, x: COL_X, y: 484 + DY, w: 300, h: 28, id: IDC_AUDIOMODE, font: FontKind::Owner },
            ControlSpec { class: w!("STATIC"), text: "Excluded apps".into(), style: static_style, ex_style: 0, x: INSET, y: 524 + DY, w: 140, h: 18, id: 0, font: FontKind::Label },
            ControlSpec { class: w!("STATIC"), text: "Used when system audio is “All except listed apps”.".into(), style: static_style, ex_style: 0, x: INSET, y: 542 + DY, w: 144, h: 32, id: IDC_HINT_EXCLUDE, font: FontKind::Hint },
            ControlSpec { class: w!("LISTBOX"), text: cfg.audio_exclude.join("\r\n"), style: list_box, ex_style: 0, x: COL_X + 1, y: 525 + DY, w: 398, h: 52, id: IDC_EXCLUDE, font: FontKind::List },
            ControlSpec { class: w!("BUTTON"), text: "Add app…".into(), style: owner_btn, ex_style: 0, x: 602, y: 524 + DY, w: 74, h: 25, id: IDC_EXCLUDE_ADD, font: FontKind::Owner },
            ControlSpec { class: w!("BUTTON"), text: "Remove".into(), style: owner_btn, ex_style: 0, x: 602, y: 553 + DY, w: 74, h: 25, id: IDC_EXCLUDE_REM, font: FontKind::Owner },
            // ---- 04 Games ---------------------------------------------------------
            ControlSpec { class: w!("STATIC"), text: "Allowlist".into(), style: static_style, ex_style: 0, x: INSET, y: 644 + DY, w: 70, h: 18, id: 0, font: FontKind::Label },
            ControlSpec { class: w!("STATIC"), text: "Empty = any fullscreen game".into(), style: static_style, ex_style: 0, x: 112, y: 646 + DY, w: 180, h: 16, id: IDC_HINT_ALLOW, font: FontKind::Hint },
            ControlSpec { class: w!("STATIC"), text: "Blocklist".into(), style: static_style, ex_style: 0, x: 376, y: 644 + DY, w: 70, h: 18, id: 0, font: FontKind::Label },
            ControlSpec { class: w!("STATIC"), text: "Never captured".into(), style: static_style, ex_style: 0, x: 444, y: 646 + DY, w: 150, h: 16, id: IDC_HINT_BLOCK, font: FontKind::Hint },
            ControlSpec { class: w!("LISTBOX"), text: cfg.allowlist.join("\r\n"), style: list_box, ex_style: 0, x: 45, y: 669 + DY, w: 232, h: 44, id: IDC_ALLOW, font: FontKind::List },
            ControlSpec { class: w!("BUTTON"), text: "Add app…".into(), style: owner_btn, ex_style: 0, x: 284, y: 668 + DY, w: 72, h: 22, id: IDC_ALLOW_ADD, font: FontKind::Owner },
            ControlSpec { class: w!("BUTTON"), text: "Remove".into(), style: owner_btn, ex_style: 0, x: 284, y: 692 + DY, w: 72, h: 22, id: IDC_ALLOW_REM, font: FontKind::Owner },
            ControlSpec { class: w!("LISTBOX"), text: cfg.blocklist.join("\r\n"), style: list_box, ex_style: 0, x: 377, y: 669 + DY, w: 220, h: 44, id: IDC_BLOCK, font: FontKind::List },
            ControlSpec { class: w!("BUTTON"), text: "Add app…".into(), style: owner_btn, ex_style: 0, x: 604, y: 668 + DY, w: 72, h: 22, id: IDC_BLOCK_ADD, font: FontKind::Owner },
            ControlSpec { class: w!("BUTTON"), text: "Remove".into(), style: owner_btn, ex_style: 0, x: 604, y: 692 + DY, w: 72, h: 22, id: IDC_BLOCK_REM, font: FontKind::Owner },
            // ---- Bottom bar -------------------------------------------------------
            ControlSpec { class: w!("BUTTON"), text: "Start ringclip when Windows starts".into(), style: owner_btn, ex_style: 0, x: PAD, y: 752 + DY, w: 420, h: 22, id: IDC_AUTOSTART, font: FontKind::Owner },
            ControlSpec { class: w!("BUTTON"), text: "Save changes".into(), style: owner_btn, ex_style: 0, x: 444, y: 746 + DY, w: 136, h: 34, id: IDC_SAVE, font: FontKind::Owner },
            ControlSpec { class: w!("BUTTON"), text: "Cancel".into(), style: owner_btn, ex_style: 0, x: 588, y: 746 + DY, w: 104, h: 34, id: IDC_CANCEL, font: FontKind::Owner },
        ];
        let mut layouts: Vec<ControlLayout> = Vec::with_capacity(specs.len());
        for spec in &specs {
            let ctl = create_control(hwnd, hinstance.into(), spec);
            if let Some(ctl) = ctl {
                layouts.push(ControlLayout {
                    hwnd: ctl.0 as isize,
                    x: spec.x,
                    y: spec.y,
                    w: spec.w,
                    h: spec.h,
                    id: spec.id,
                    font: spec.font,
                });
                if spec.id == IDC_HOTKEY {
                    let old = SetWindowLongPtrW(
                        ctl,
                        GWLP_WNDPROC,
                        hotkey_edit_proc as *const () as isize,
                    );
                    HOTKEY_OLD_PROC.store(old, Ordering::Relaxed);
                } else if spec.id == IDC_RECORD_HOTKEY {
                    let old = SetWindowLongPtrW(
                        ctl,
                        GWLP_WNDPROC,
                        hotkey_edit_proc as *const () as isize,
                    );
                    RECORD_OLD_PROC.store(old, Ordering::Relaxed);
                } else if spec.id == IDC_MENU_HOTKEY {
                    let old = SetWindowLongPtrW(
                        ctl,
                        GWLP_WNDPROC,
                        hotkey_edit_proc as *const () as isize,
                    );
                    MENU_OLD_PROC.store(old, Ordering::Relaxed);
                }
            }
        }
        if let Ok(mut guard) = SETTINGS_LAYOUTS.lock() {
            *guard = layouts;
        }
        // Fill the app lists from the config.
        fill_listbox(hwnd, IDC_EXCLUDE, &cfg.audio_exclude);
        fill_listbox(hwnd, IDC_ALLOW, &cfg.allowlist);
        fill_listbox(hwnd, IDC_BLOCK, &cfg.blocklist);
        // Microphone devices: index 0 is the default microphone.
        let devices = list_microphones();
        let mut mic_index = 0usize;
        let mut ids = Vec::with_capacity(devices.len());
        let mut names = Vec::with_capacity(devices.len());
        for (i, (id, name)) in devices.iter().enumerate() {
            if !cfg.microphone_device.is_empty() && *id == cfg.microphone_device {
                mic_index = i + 1;
            }
            ids.push(id.clone());
            names.push(name.clone());
        }
        if let Ok(mut guard) = MIC_IDS.lock() {
            *guard = ids;
        }
        if let Ok(mut guard) = MIC_NAMES.lock() {
            *guard = names;
        }
        // Initial choice values.
        let buffer_index = BUFFER_CHOICES
            .iter()
            .position(|&s| s == cfg.buffer_secs)
            .unwrap_or(1);
        set_choice_by_id(hwnd, IDC_BUFFER, buffer_index);
        let codec_index = CODEC_CHOICES
            .iter()
            .position(|&c| c == cfg.codec)
            .unwrap_or(0);
        set_choice_by_id(hwnd, IDC_CODEC, codec_index);
        let fps_index = FPS_CHOICES
            .iter()
            .position(|&f| f == cfg.fps)
            .unwrap_or(0);
        set_choice_by_id(hwnd, IDC_FPS, fps_index);
        let bitrate_index = BITRATE_CHOICES
            .iter()
            .position(|&b| b == cfg.bitrate_kbps)
            .unwrap_or(0);
        set_choice_by_id(hwnd, IDC_BITRATE, bitrate_index);
        let memcap_index = MEMCAP_CHOICES
            .iter()
            .enumerate()
            .min_by_key(|(_, mb)| (**mb as i32 - cfg.memory_cap_mb as i32).abs())
            .map(|(i, _)| i)
            .unwrap_or(2);
        set_choice_by_id(hwnd, IDC_MEMCAP, memcap_index);
        set_choice_by_id(hwnd, IDC_MICDEV, mic_index);
        let mic_mode_index = MIC_MODES.iter().position(|&m| m == cfg.mic_mode).unwrap_or(0);
        set_choice_by_id(hwnd, IDC_MICMODE, mic_mode_index);
        let audio_index = AUDIO_MODES
            .iter()
            .position(|&m| m == cfg.audio_mode)
            .unwrap_or(0);
        set_choice_by_id(hwnd, IDC_AUDIOMODE, audio_index);
        // Output folder: show the effective default when config is empty.
        if let Ok(edit_hwnd) = GetDlgItem(Some(hwnd), IDC_OUTPUT) {
            let shown = if cfg.output_dir.is_empty() {
                default_output_dir()
            } else {
                cfg.output_dir.clone()
            };
            set_text(edit_hwnd, &shown);
        }
        // Checkbox states.
        set_check_by_id(hwnd, IDC_MIC, cfg.microphone);
        set_check_by_id(hwnd, IDC_DESKTOP, cfg.capture_desktop);
        set_check_by_id(hwnd, IDC_SUBFOLDER, cfg.subfolder_per_game);
        set_check_by_id(hwnd, IDC_AUTOSTART, autostart::is_enabled());
        update_audio_controls(hwnd);
    }
}

/// Checkbox state lives in the control's user data (1 = checked).
unsafe fn get_check(ctl: HWND) -> bool {
    unsafe { GetWindowLongPtrW(ctl, GWLP_USERDATA) != 0 }
}

unsafe fn get_check_by_id(hwnd: HWND, id: i32) -> bool {
    unsafe {
        GetDlgItem(Some(hwnd), id)
            .map(|ctl| get_check(ctl))
            .unwrap_or(false)
    }
}

unsafe fn set_check_by_id(hwnd: HWND, id: i32, on: bool) {
    if let Ok(ctl) = unsafe { GetDlgItem(Some(hwnd), id) } {
        unsafe {
            SetWindowLongPtrW(ctl, GWLP_USERDATA, if on { 1 } else { 0 });
            let _ = InvalidateRect(Some(ctl), None, false);
        }
    }
}

/// Flips a checkbox and repaints it.
unsafe fn toggle_check(ctl: HWND) {
    unsafe {
        let on = !get_check(ctl);
        SetWindowLongPtrW(ctl, GWLP_USERDATA, if on { 1 } else { 0 });
        let _ = InvalidateRect(Some(ctl), None, false);
    }
}

/// Label of a replay buffer choice, for example "30 seconds" or "5 minutes".
pub(crate) fn buffer_label(secs: u32) -> String {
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
        let mic_enabled = get_check_by_id(hwnd, IDC_MIC);
        for id in [IDC_MICDEV, IDC_MICMODE] {
            if let Ok(ctl) = GetDlgItem(Some(hwnd), id) {
                let _ = EnableWindow(ctl, mic_enabled);
                let _ = InvalidateRect(Some(ctl), None, true);
            }
        }
        let selected = choice_index_by_id(hwnd, IDC_AUDIOMODE);
        let enable = AUDIO_MODES.get(selected) == Some(&AudioMode::Exclude);
        for id in [IDC_EXCLUDE, IDC_EXCLUDE_ADD, IDC_EXCLUDE_REM] {
            if let Ok(ctl) = GetDlgItem(Some(hwnd), id) {
                let _ = EnableWindow(ctl, enable);
                let _ = InvalidateRect(Some(ctl), None, true);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Parent-painted brand chrome
// ---------------------------------------------------------------------------

unsafe fn scale_rect(x: i32, y: i32, w: i32, h: i32, sx: f32, sy: f32) -> RECT {
    RECT {
        left: (x as f32 * sx).round() as i32,
        top: (y as f32 * sy).round() as i32,
        right: ((x + w) as f32 * sx).round() as i32,
        bottom: ((y + h) as f32 * sy).round() as i32,
    }
}

unsafe fn layout_settings_controls(hwnd: HWND, cw: i32, ch: i32) {
    if cw <= 0 || ch <= 0 {
        return;
    }
    if let Ok(mut s) = SETTINGS_SIZE.lock() {
        *s = (cw, ch);
    }
    let sx = cw as f32 / CLIENT_W as f32;
    let sy = ch as f32 / CLIENT_H as f32;
    let sf = sx.min(sy).clamp(0.65, 2.5);
    let new_fonts = ensure_scaled_fonts(sf);
    unsafe {
        let Ok(guard) = SETTINGS_LAYOUTS.lock() else {
            return;
        };
        if guard.is_empty() {
            return;
        }
        let hdwp = BeginDeferWindowPos(guard.len() as i32).ok();
        let mut current = hdwp;
        for item in guard.iter() {
            let child = HWND(item.hwnd as *mut _);
            if !IsWindow(Some(child)).as_bool() {
                continue;
            }
            let x = (item.x as f32 * sx).round() as i32;
            let y = (item.y as f32 * sy).round() as i32;
            let w = (item.w as f32 * sx).round().max(1.0) as i32;
            let h = (item.h as f32 * sy).round().max(1.0) as i32;
            if let Some(dwp) = current {
                current = DeferWindowPos(
                    dwp,
                    child,
                    None,
                    x,
                    y,
                    w,
                    h,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                )
                .ok();
            } else {
                let _ = SetWindowPos(child, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
            }
            if let Some(fonts) = new_fonts {
                let font = match item.font {
                    FontKind::Label => fonts.label,
                    FontKind::Hint => fonts.hint,
                    FontKind::Input => fonts.input,
                    FontKind::List => fonts.list,
                    FontKind::Owner => 0,
                };
                if font != 0 {
                    set_ctl_font(child, font);
                }
            }
            // Keep list row height scaled proportionally with the window.
            if matches!(item.id, IDC_EXCLUDE | IDC_ALLOW | IDC_BLOCK) {
                let row_h = (LIST_ITEM_H as f32 * sf).round().max(16.0) as usize;
                SendMessageW(child, LB_SETITEMHEIGHT, Some(WPARAM(0)), Some(LPARAM(row_h as isize)));
            }
        }
        if let Some(dwp) = current {
            let _ = EndDeferWindowPos(dwp);
        }
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

unsafe fn paint_settings(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        let mut client = RECT::default();
        let _ = GetClientRect(hwnd, &mut client);
        let w = (client.right - client.left).max(1);
        let h = (client.bottom - client.top).max(1);
        let sx = w as f32 / CLIENT_W as f32;
        let sy = h as f32 / CLIENT_H as f32;
        let fonts = active_fonts();
        brand::fill_rect(
            dc,
            RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
            brand::DEEP_INK,
        );
        // Vermilion signal rule on the top edge.
        // Top Vermilion rule (2 px brand mark).
        brand::fill_rect(
            dc,
            RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: (2.0 * sy).round().max(2.0) as i32,
            },
            brand::VERMILION,
        );
        // Editorial title and quiet subtitle.
        brand::draw_text(
            dc,
            "SETTINGS",
            scale_rect(PAD, 12, 372, 38, sx, sy),
            brand::hgdi(fonts.title),
            brand::CHALK,
            DT_SINGLELINE.0 | DT_NOPREFIX.0 | DT_LEFT.0,
            1,
        );
        brand::draw_text(
            dc,
            "Capture, audio, and games",
            scale_rect(CLIENT_W / 2, 22, RIGHT - 36 - CLIENT_W / 2, 22, sx, sy),
            brand::hgdi(fonts.hint),
            brand::MUTED,
            TEXT_LINE | DT_RIGHT.0,
            0,
        );
        draw_title_close_button(
            dc,
            settings_close_rect(w, h),
            SETTINGS_CLOSE_HOVER.load(Ordering::Relaxed),
        );
        // Carbon cards with calm Divider hairlines.
        for (x, y, cw, ch) in CARDS {
            brand::plate(
                dc,
                scale_rect(x, y, cw, ch, sx, sy),
                brand::CARBON,
                Some(brand::DIVIDER),
                CARD_RADIUS,
            );
        }
        // Clean card section headings (no numbered kicker noise).
        for (y, _number, name) in SECTIONS {
            brand::draw_text(
                dc,
                name,
                scale_rect(INSET, y, RIGHT - 12 - INSET, 22, sx, sy),
                brand::hgdi(fonts.section),
                brand::CHALK,
                DT_SINGLELINE.0 | DT_NOPREFIX.0 | DT_LEFT.0,
                1,
            );
        }
        // One-line hint on the first card's title row.
        brand::draw_text(
            dc,
            "Click a hotkey box, then press the keys.",
            scale_rect(300, 66, RIGHT - 12 - 300, 22, sx, sy),
            brand::hgdi(fonts.hint),
            brand::MUTED,
            TEXT_LINE | DT_RIGHT.0,
            0,
        );
        // Frames for the edit and list controls (children sit 1 px inside).
        for (x, y, fw, fh) in FRAMES {
            brand::frame(dc, scale_rect(x, y, fw, fh, sx, sy), brand::GRAPHITE, 1);
        }
        // Soft footer hairline above the bottom bar.
        let line_y = ((740 + DY) as f32 * sy).round() as i32;
        brand::fill_rect(
            dc,
            RECT {
                left: (PAD as f32 * sx).round() as i32,
                top: line_y,
                right: (RIGHT as f32 * sx).round() as i32,
                bottom: line_y + 1,
            },
            brand::DIVIDER,
        );
        // 1 px Graphite frame around the borderless window.
        brand::frame(
            dc,
            RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
            brand::GRAPHITE,
            1,
        );
        let _ = EndPaint(hwnd, &ps);
    }
}

// ---------------------------------------------------------------------------
// Owner-drawn controls
// ---------------------------------------------------------------------------

unsafe fn on_draw_item(lparam: LPARAM) -> bool {
    unsafe {
        if lparam.0 == 0 {
            return false;
        }
        let d = &*(lparam.0 as *const DRAWITEMSTRUCT);
        let id = d.CtlID as i32;
        if d.CtlType == ODT_BUTTON {
            if is_check_id(id) {
                draw_checkbox(d);
            } else if is_choice_id(id) {
                draw_choice(d);
            } else {
                draw_push_button(d);
            }
            true
        } else if d.CtlType == ODT_LISTBOX {
            draw_list_item(d);
            true
        } else {
            false
        }
    }
}

unsafe fn on_measure_item(lparam: LPARAM) -> LRESULT {
    unsafe {
        if lparam.0 == 0 {
            return LRESULT(0);
        }
        let m = &mut *(lparam.0 as *mut MEASUREITEMSTRUCT);
        if m.CtlType == ODT_LISTBOX {
            m.itemHeight = LIST_ITEM_H as u32;
            LRESULT(1)
        } else {
            LRESULT(0)
        }
    }
}

fn inset_rect(rc: RECT, by: i32) -> RECT {
    RECT {
        left: rc.left + by,
        top: rc.top + by,
        right: rc.right - by,
        bottom: rc.bottom - by,
    }
}

unsafe fn draw_push_button(d: &DRAWITEMSTRUCT) {
    unsafe {
        let st = d.itemState.0;
        let pressed = st & ODS_SELECTED.0 != 0;
        let disabled = st & (ODS_DISABLED.0 | ODS_GRAYED.0) != 0;
        let focus = st & ODS_FOCUS.0 != 0;
        let primary = d.CtlID as i32 == IDC_SAVE;
        let label = get_text(d.hwndItem);
        let fonts = active_fonts();
        let font = if d.rcItem.bottom - d.rcItem.top <= 26 {
            fonts.button_small
        } else {
            fonts.button
        };
        let (bg, border, fg) = if disabled {
            (brand::CARBON_HOVER, Some(brand::GRAPHITE), brand::DISABLED)
        } else if primary {
            (
                if pressed {
                    brand::VERMILION_DEEP
                } else {
                    brand::VERMILION
                },
                None,
                brand::DEEP_INK,
            )
        } else {
            // Secondary action: raised Carbon surface with a visible border.
            (
                if pressed {
                    brand::DEEP_INK
                } else {
                    brand::CARBON_HOVER
                },
                Some(if pressed {
                    brand::MUTED
                } else {
                    brand::GRAPHITE
                }),
                brand::CHALK,
            )
        };
        brand::plate(d.hDC, d.rcItem, bg, border, RADIUS);
        brand::draw_text(
            d.hDC,
            &label,
            d.rcItem,
            brand::hgdi(font),
            fg,
            TEXT_LINE | DT_CENTER.0,
            0,
        );
        if focus && !disabled {
            // Visible 2 px Chalk focus outline, offset inside the control.
            brand::frame(d.hDC, inset_rect(d.rcItem, 3), brand::CHALK, 2);
        }
    }
}

/// Value choice field: recessed Deep Ink surface with the current value on
/// the left and a chevron on the right. A click opens the dropdown list.
unsafe fn draw_choice(d: &DRAWITEMSTRUCT) {
    unsafe {
        let st = d.itemState.0;
        let pressed = st & ODS_SELECTED.0 != 0;
        let disabled = st & (ODS_DISABLED.0 | ODS_GRAYED.0) != 0;
        let focus = st & ODS_FOCUS.0 != 0;
        let bg = if pressed {
            brand::CARBON_HOVER
        } else {
            brand::DEEP_INK
        };
        brand::plate(d.hDC, d.rcItem, bg, Some(brand::GRAPHITE), RADIUS);
        let text = get_text(d.hwndItem);
        brand::draw_text(
            d.hDC,
            &text,
            RECT {
                left: d.rcItem.left + 10,
                top: d.rcItem.top,
                right: d.rcItem.right - 24,
                bottom: d.rcItem.bottom,
            },
            brand::hgdi(active_fonts().choice),
            if disabled {
                brand::DISABLED
            } else {
                brand::CHALK
            },
            TEXT_LINE | DT_LEFT.0 | DT_END_ELLIPSIS.0,
            0,
        );
        draw_chevron(
            d.hDC,
            d.rcItem.right - 14,
            (d.rcItem.top + d.rcItem.bottom) / 2,
            if disabled {
                brand::DISABLED
            } else {
                brand::MUTED
            },
        );
        if focus && !disabled {
            brand::frame(d.hDC, inset_rect(d.rcItem, 3), brand::CHALK, 2);
        }
    }
}

/// Filled Deep Ink tick mark inside a 16 px checkbox.
unsafe fn draw_tick(dc: HDC, box_rc: RECT) {
    unsafe {
        let s = (box_rc.right - box_rc.left) as f32 / 16.0;
        let px = |x: f32| (box_rc.left as f32 + x * s).round() as i32;
        let py = |y: f32| (box_rc.top as f32 + y * s).round() as i32;
        let points = [
            POINT { x: px(2.4), y: py(7.8) },
            POINT { x: px(3.8), y: py(6.4) },
            POINT { x: px(7.0), y: py(9.6) },
            POINT { x: px(12.2), y: py(4.4) },
            POINT { x: px(13.6), y: py(5.8) },
            POINT { x: px(7.0), y: py(12.4) },
        ];
        let null_pen = GetStockObject(NULL_PEN);
        let old_pen = SelectObject(dc, null_pen);
        let brush = CreateSolidBrush(COLORREF(brand::DEEP_INK));
        let old_brush = SelectObject(dc, HGDIOBJ(brush.0));
        let _ = Polygon(dc, &points);
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        let _ = DeleteObject(HGDIOBJ(brush.0));
    }
}

unsafe fn draw_checkbox(d: &DRAWITEMSTRUCT) {
    unsafe {
        let st = d.itemState.0;
        let disabled = st & (ODS_DISABLED.0 | ODS_GRAYED.0) != 0;
        let focus = st & ODS_FOCUS.0 != 0;
        let checked = get_check(d.hwndItem);
        let rc = d.rcItem;
        // Paint the full row with the surface under the control first, so no
        // system button face shows through around the box and label.
        let surface = if d.CtlID as i32 == IDC_AUTOSTART {
            brand::DEEP_INK
        } else {
            brand::CARBON
        };
        brand::fill_rect(d.hDC, rc, surface);
        let size = 16;
        let bx = rc.left + 1;
        let by = rc.top + ((rc.bottom - rc.top) - size) / 2;
        let box_rc = RECT {
            left: bx,
            top: by,
            right: bx + size,
            bottom: by + size,
        };
        if checked {
            let fill = if disabled {
                brand::GRAPHITE
            } else {
                brand::VERMILION
            };
            brand::fill_round(d.hDC, box_rc, fill, 2);
            draw_tick(d.hDC, box_rc);
        } else {
            brand::plate(d.hDC, box_rc, brand::DEEP_INK, Some(brand::GRAPHITE), 2);
        }
        let label = get_text(d.hwndItem);
        brand::draw_text(
            d.hDC,
            &label,
            RECT {
                left: box_rc.right + 10,
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
            },
            brand::hgdi(active_fonts().label),
            if disabled {
                brand::DISABLED
            } else {
                brand::CHALK
            },
            TEXT_LINE | DT_LEFT.0 | DT_END_ELLIPSIS.0,
            0,
        );
        if focus && !disabled {
            brand::frame(d.hDC, inset_rect(rc, 1), brand::CHALK, 2);
        }
    }
}

unsafe fn draw_chevron(dc: HDC, cx: i32, cy: i32, color: u32) {
    unsafe {
        let pen = CreatePen(PS_SOLID, 1, COLORREF(color));
        let old = SelectObject(dc, HGDIOBJ(pen.0));
        let _ = MoveToEx(dc, cx - 4, cy - 2, None);
        let _ = LineTo(dc, cx, cy + 2);
        let _ = LineTo(dc, cx + 4, cy - 2);
        SelectObject(dc, old);
        let _ = DeleteObject(HGDIOBJ(pen.0));
    }
}

fn listbox_text(hwnd: HWND, index: u32) -> String {
    unsafe {
        let len = SendMessageW(hwnd, LB_GETTEXTLEN, Some(WPARAM(index as usize)), Some(LPARAM(0))).0;
        if len < 0 {
            return String::new();
        }
        let mut buf = vec![0u16; len as usize + 1];
        let got = SendMessageW(
            hwnd,
            LB_GETTEXT,
            Some(WPARAM(index as usize)),
            Some(LPARAM(buf.as_mut_ptr() as isize)),
        )
        .0;
        if got < 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..got as usize])
    }
}

unsafe fn draw_list_item(d: &DRAWITEMSTRUCT) {
    unsafe {
        let st = d.itemState.0;
        let selected = st & ODS_SELECTED.0 != 0;
        let disabled = st & (ODS_DISABLED.0 | ODS_GRAYED.0) != 0;
        let rc = d.rcItem;
        let bg = if selected {
            brand::CARBON_HOVER
        } else {
            brand::DEEP_INK
        };
        brand::fill_rect(d.hDC, rc, bg);
        if selected {
            brand::fill_rect(
                d.hDC,
                RECT {
                    left: rc.left,
                    top: rc.top,
                    right: rc.left + 2,
                    bottom: rc.bottom,
                },
                brand::VERMILION,
            );
        }
        let text = listbox_text(d.hwndItem, d.itemID);
        brand::draw_text(
            d.hDC,
            &text,
            RECT {
                left: rc.left + 10,
                top: rc.top,
                right: rc.right - 4,
                bottom: rc.bottom,
            },
            brand::hgdi(active_fonts().list),
            if disabled {
                brand::DISABLED
            } else {
                brand::CHALK
            },
            TEXT_LINE | DT_LEFT.0 | DT_END_ELLIPSIS.0,
            0,
        );
    }
}

/// Colors for static labels and the read-only hotkey edit boxes. Labels sit
/// on Carbon cards; the hotkey boxes are recessed Deep Ink edits.
unsafe fn color_static(wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        let hdc = HDC(wparam.0 as *mut _);
        let ctl = HWND(lparam.0 as *mut _);
        let id = GetDlgCtrlID(ctl);
        if id == IDC_HOTKEY || id == IDC_RECORD_HOTKEY || id == IDC_MENU_HOTKEY {
            return color_edit(wparam, lparam);
        }
        let enabled = IsWindowEnabled(ctl).as_bool();
        let color = if !enabled {
            brand::DISABLED
        } else if is_hint_id(id) {
            brand::MUTED
        } else {
            brand::CHALK
        };
        let _ = SetBkMode(hdc, windows::Win32::Graphics::Gdi::TRANSPARENT);
        let _ = SetTextColor(hdc, COLORREF(color));
        let _ = SetBkColor(hdc, COLORREF(brand::CARBON));
        LRESULT(carbon_brush().0 as isize)
    }
}

/// Colors for editable text boxes (Deep Ink recessed surface).
unsafe fn color_edit(wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        let hdc = HDC(wparam.0 as *mut _);
        let ctl = HWND(lparam.0 as *mut _);
        let enabled = IsWindowEnabled(ctl).as_bool();
        let _ = SetBkMode(hdc, windows::Win32::Graphics::Gdi::OPAQUE);
        let _ = SetBkColor(hdc, COLORREF(brand::DEEP_INK));
        let _ = SetTextColor(
            hdc,
            COLORREF(if enabled {
                brand::CHALK
            } else {
                brand::DISABLED
            }),
        );
        LRESULT(deep_ink_brush().0 as isize)
    }
}

/// Colors for the owner-drawn list boxes (Deep Ink recessed surface).
unsafe fn color_listbox(wparam: WPARAM) -> LRESULT {
    unsafe {
        let hdc = HDC(wparam.0 as *mut _);
        let _ = SetBkMode(hdc, windows::Win32::Graphics::Gdi::OPAQUE);
        let _ = SetBkColor(hdc, COLORREF(brand::DEEP_INK));
        let _ = SetTextColor(hdc, COLORREF(brand::CHALK));
        LRESULT(deep_ink_brush().0 as isize)
    }
}

/// Background erase color for owner-drawn buttons. Owner-drawn checkboxes and
/// buttons still erase their client area first; giving them the surface color
/// behind the control prevents light system faces from flashing through.
unsafe fn color_btn(wparam: WPARAM, lparam: LPARAM, settings: bool) -> LRESULT {
    unsafe {
        let hdc = HDC(wparam.0 as *mut _);
        let ctl = HWND(lparam.0 as *mut _);
        let id = GetDlgCtrlID(ctl);
        let on_deep_ink = !settings || matches!(id, IDC_AUTOSTART | IDC_SAVE | IDC_CANCEL);
        let color = if on_deep_ink {
            brand::DEEP_INK
        } else {
            brand::CARBON
        };
        let _ = SetBkMode(hdc, windows::Win32::Graphics::Gdi::OPAQUE);
        let _ = SetBkColor(hdc, COLORREF(color));
        let brush = if on_deep_ink {
            deep_ink_brush()
        } else {
            carbon_brush()
        };
        LRESULT(brush.0 as isize)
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
pub(crate) fn running_apps() -> Vec<String> {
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
                windows::Win32::Graphics::Gdi::COLOR_3DFACE.0,
            );
        });
        let style = WS_POPUP | WS_SYSMENU | WS_VISIBLE;
        let (win_w, win_h) =
            window_size_for_client(style, WINDOW_EX_STYLE(0), PICKER_CLIENT_W, PICKER_CLIENT_H);
        let title = wide("RINGCLIP — Add apps");
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            pcwstr(&class_name),
            pcwstr(&title),
            style,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            win_w,
            win_h,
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
        brand_window(hwnd);
        build_picker_controls(hwnd, hinstance.into(), apps);
        // Center on the settings window.
        let mut rc = RECT::default();
        if GetWindowRect(owner, &mut rc).is_ok() {
            let x = rc.left + ((rc.right - rc.left) - win_w) / 2;
            let y = rc.top + ((rc.bottom - rc.top) - win_h) / 2;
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
        let owner_btn = child | BS_OWNERDRAW as u32 | WS_TABSTOP.0;
        let list_style = child
            | WS_VSCROLL.0
            | LBS_NOINTEGRALHEIGHT as u32
            | LBS_EXTENDEDSEL as u32
            | LBS_NOTIFY as u32
            | LBS_OWNERDRAWFIXED as u32
            | LBS_HASSTRINGS as u32;
        let specs: Vec<ControlSpec> = vec![
            ControlSpec { class: w!("LISTBOX"), text: String::new(), style: list_style, ex_style: 0, x: PICKER_PAD + 1, y: 89, w: 338, h: 296, id: IDC_PICKER_LIST, font: FontKind::List },
            ControlSpec { class: w!("BUTTON"), text: "Add".into(), style: owner_btn, ex_style: 0, x: 168, y: 404, w: 92, h: 34, id: IDC_SAVE, font: FontKind::Owner },
            ControlSpec { class: w!("BUTTON"), text: "Cancel".into(), style: owner_btn, ex_style: 0, x: 268, y: 404, w: 92, h: 34, id: IDC_CANCEL, font: FontKind::Owner },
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

unsafe fn paint_picker(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        let fonts = ui_fonts();
        let w = PICKER_CLIENT_W;
        let h = PICKER_CLIENT_H;
        brand::fill_rect(
            dc,
            RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
            brand::DEEP_INK,
        );
        brand::fill_rect(
            dc,
            RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: 3,
            },
            brand::VERMILION,
        );
        brand::draw_text(
            dc,
            "ADD APPS",
            RECT {
                left: PICKER_PAD,
                top: 14,
                right: w - PICKER_PAD,
                bottom: 48,
            },
            brand::hgdi(fonts.picker_title),
            brand::CHALK,
            DT_SINGLELINE.0 | DT_NOPREFIX.0 | DT_LEFT.0,
            1,
        );
        brand::fill_rect(
            dc,
            RECT {
                left: PICKER_PAD,
                top: 56,
                right: w - PICKER_PAD,
                bottom: 57,
            },
            brand::DIVIDER,
        );
        brand::draw_text(
            dc,
            "Open apps. Select one or more, then press Add.",
            RECT {
                left: PICKER_PAD,
                top: 66,
                right: w - PICKER_PAD,
                bottom: 82,
            },
            brand::hgdi(fonts.hint),
            brand::MUTED,
            TEXT_LINE | DT_LEFT.0,
            0,
        );
        brand::frame(
            dc,
            RECT {
                left: PICKER_PAD,
                top: 88,
                right: PICKER_PAD + 340,
                bottom: 386,
            },
            brand::GRAPHITE,
            1,
        );
        draw_title_close_button(dc, PICKER_CLOSE_RECT, PICKER_CLOSE_HOVER.load(Ordering::Relaxed));
        brand::frame(
            dc,
            RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
            brand::GRAPHITE,
            1,
        );
        let _ = EndPaint(hwnd, &ps);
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

unsafe extern "system" fn picker_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                paint_picker(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_NCHITTEST => {
                let mut pt = POINT {
                    x: (lparam.0 & 0xFFFF) as i16 as i32,
                    y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                };
                let _ = ScreenToClient(hwnd, &mut pt);
                if pt_in_rect(PICKER_CLOSE_RECT, pt.x, pt.y) {
                    LRESULT(HTCLIENT as isize)
                } else if pt.y >= 0 && pt.y < 54 {
                    LRESULT(HTCAPTION as isize)
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            WM_MOUSEMOVE => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                update_close_hover(hwnd, PICKER_CLOSE_RECT, &PICKER_CLOSE_HOVER, pt_in_rect(PICKER_CLOSE_RECT, x, y));
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                update_close_hover(hwnd, PICKER_CLOSE_RECT, &PICKER_CLOSE_HOVER, false);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                if pt_in_rect(PICKER_CLOSE_RECT, x, y) {
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_CTLCOLORSTATIC => color_static(wparam, lparam),
            WM_CTLCOLORLISTBOX => color_listbox(wparam),
            WM_CTLCOLORBTN => color_btn(wparam, lparam, false),
            WM_DRAWITEM => {
                if on_draw_item(lparam) {
                    LRESULT(1)
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            WM_MEASUREITEM => on_measure_item(lparam),
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u16;
                if id == IDC_SAVE && code == BN_CLICKED_CODE {
                    picker_accept(hwnd);
                } else if id == IDC_CANCEL && code == BN_CLICKED_CODE {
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
    hotkey_label(vk, modifiers)
}

/// Builds a hotkey label from a virtual-key code and modifier bits, or `None`
/// when the combination cannot be used. Shared with the clip menu's settings
/// page, which captures keys through the keyboard hook.
pub(crate) fn hotkey_label(vk: u32, modifiers: u32) -> Option<String> {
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
        let ctl_id = GetDlgCtrlID(hwnd);
        let (old, old_slot) = match ctl_id {
            IDC_RECORD_HOTKEY => (&RECORD_OLD_PROC, 1u8),
            IDC_MENU_HOTKEY => (&MENU_OLD_PROC, 2u8),
            _ => (&HOTKEY_OLD_PROC, 0u8),
        };
        let old = old.load(Ordering::Relaxed);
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
                match old_slot {
                    1 => RECORD_OLD_PROC.store(0, Ordering::Relaxed),
                    2 => MENU_OLD_PROC.store(0, Ordering::Relaxed),
                    _ => HOTKEY_OLD_PROC.store(0, Ordering::Relaxed),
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
        let menu_text = match GetDlgItem(Some(hwnd), IDC_MENU_HOTKEY) {
            Ok(h) => get_text(h).trim().to_string(),
            Err(_) => return false,
        };
        let Some(menu_hotkey) = parse_hotkey(&menu_text) else {
            show_error(
                hwnd,
                &format!(
                    "\"{menu_text}\" is not a valid menu hotkey.\nExamples: Alt+Z, Ctrl+Shift+M, F8."
                ),
            );
            return false;
        };
        if record_hotkey == hotkey || menu_hotkey == hotkey || menu_hotkey == record_hotkey {
            show_error(hwnd, "Use a different key or key combination for each hotkey.");
            return false;
        }
        let mut cfg = shared.config.clone();
        cfg.hotkey = hotkey.label();
        cfg.record_hotkey = record_hotkey.label();
        cfg.menu_hotkey = menu_hotkey.label();
        if let Some(&secs) = BUFFER_CHOICES.get(choice_index_by_id(hwnd, IDC_BUFFER)) {
            cfg.buffer_secs = secs;
        }
        if let Some(&codec) = CODEC_CHOICES.get(choice_index_by_id(hwnd, IDC_CODEC)) {
            cfg.codec = codec;
        }
        if let Some(&fps) = FPS_CHOICES.get(choice_index_by_id(hwnd, IDC_FPS)) {
            cfg.fps = fps;
        }
        if let Some(&kbps) = BITRATE_CHOICES.get(choice_index_by_id(hwnd, IDC_BITRATE)) {
            cfg.bitrate_kbps = kbps;
        }
        if let Some(&mb) = MEMCAP_CHOICES.get(choice_index_by_id(hwnd, IDC_MEMCAP)) {
            cfg.memory_cap_mb = mb;
        }
        cfg.subfolder_per_game = get_check_by_id(hwnd, IDC_SUBFOLDER);
        let mut win_rc = RECT::default();
        if GetWindowRect(hwnd, &mut win_rc).is_ok() {
            cfg.settings_bounds = Some([
                win_rc.left,
                win_rc.top,
                win_rc.right - win_rc.left,
                win_rc.bottom - win_rc.top,
            ]);
        }
        if let Ok(edit) = GetDlgItem(Some(hwnd), IDC_OUTPUT) {
            cfg.output_dir = get_text(edit).trim().to_string();
        }
        if let Some(&mode) = AUDIO_MODES.get(choice_index_by_id(hwnd, IDC_AUDIOMODE)) {
            cfg.audio_mode = mode;
        }
        cfg.audio_exclude = read_listbox(hwnd, IDC_EXCLUDE);
        cfg.allowlist = read_listbox(hwnd, IDC_ALLOW);
        cfg.blocklist = read_listbox(hwnd, IDC_BLOCK);
        cfg.capture_desktop = get_check_by_id(hwnd, IDC_DESKTOP);
        cfg.microphone = get_check_by_id(hwnd, IDC_MIC);
        if let Some(&mode) = MIC_MODES.get(choice_index_by_id(hwnd, IDC_MICMODE)) {
            cfg.mic_mode = mode;
        }
        let mic_idx = choice_index_by_id(hwnd, IDC_MICDEV);
        cfg.microphone_device = if mic_idx > 0 {
            MIC_IDS
                .lock()
                .ok()
                .and_then(|ids| ids.get(mic_idx - 1).cloned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        let autostart_on = get_check_by_id(hwnd, IDC_AUTOSTART);
        if let Err(msg) = autostart::set_enabled(autostart_on) {
            show_error(hwnd, &format!("Cannot change the Windows startup setting:\n{msg}"));
            return false;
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
    let caption = wide("RINGCLIP");
    unsafe {
        MessageBoxW(
            Some(owner),
            pcwstr(&text),
            pcwstr(&caption),
            MB_OK | MB_ICONWARNING,
        );
    }
}

unsafe fn draw_title_close_button(dc: HDC, rc: RECT, hover: bool) {
    unsafe {
        if hover {
            brand::fill_round(dc, rc, brand::VERMILION, RADIUS);
        } else {
            brand::fill_rect(dc, rc, brand::DEEP_INK);
        }
        let cx = (rc.left + rc.right) / 2;
        let cy = (rc.top + rc.bottom) / 2;
        let half = 5;
        let color = if hover { brand::CHALK } else { brand::MUTED };
        let pen = CreatePen(PS_SOLID, 2, COLORREF(color));
        let old = SelectObject(dc, pen.into());
        let _ = MoveToEx(dc, cx - half, cy - half, None);
        let _ = LineTo(dc, cx + half, cy + half);
        let _ = MoveToEx(dc, cx + half, cy - half, None);
        let _ = LineTo(dc, cx - half, cy + half);
        SelectObject(dc, old);
        let _ = DeleteObject(pen.into());
    }
}

fn pt_in_rect(rc: RECT, x: i32, y: i32) -> bool {
    x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

unsafe fn update_close_hover(hwnd: HWND, rc: RECT, state: &AtomicBool, inside: bool) {
    unsafe {
        if state.swap(inside, Ordering::Relaxed) != inside {
            let _ = InvalidateRect(Some(hwnd), Some(&rc), false);
            if inside {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
            }
        }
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
            WM_PAINT => {
                paint_settings(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_NCCALCSIZE => {
                // Keep WS_THICKFRAME resize/snap behavior with zero OS frame.
                if wparam.0 != 0 {
                    LRESULT(0)
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            WM_GETMINMAXINFO => {
                if lparam.0 != 0 {
                    let info = &mut *(lparam.0 as *mut MINMAXINFO);
                    info.ptMinTrackSize.x = MIN_CLIENT_W;
                    info.ptMinTrackSize.y = MIN_CLIENT_H;
                }
                LRESULT(0)
            }
            WM_SIZE => {
                let cw = (lparam.0 & 0xFFFF) as i16 as i32;
                let ch = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                layout_settings_controls(hwnd, cw, ch);
                LRESULT(0)
            }
            WM_NCHITTEST => {
                let mut pt = POINT {
                    x: (lparam.0 & 0xFFFF) as i16 as i32,
                    y: ((lparam.0 >> 16) & 0xFFFF) as i16 as i32,
                };
                let _ = ScreenToClient(hwnd, &mut pt);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let (cw, ch) = (rc.right - rc.left, rc.bottom - rc.top);
                let left = pt.x < RESIZE_BORDER;
                let right = pt.x >= cw - RESIZE_BORDER;
                let top = pt.y < RESIZE_BORDER;
                let bottom = pt.y >= ch - RESIZE_BORDER;
                let corner_l = pt.x < RESIZE_CORNER;
                let corner_r = pt.x >= cw - RESIZE_CORNER;
                let corner_t = pt.y < RESIZE_CORNER;
                let corner_b = pt.y >= ch - RESIZE_CORNER;
                if (top && corner_l) || (left && corner_t) {
                    return LRESULT(HTTOPLEFT as isize);
                }
                if (top && corner_r) || (right && corner_t) {
                    return LRESULT(HTTOPRIGHT as isize);
                }
                if (bottom && corner_l) || (left && corner_b) {
                    return LRESULT(HTBOTTOMLEFT as isize);
                }
                if (bottom && corner_r) || (right && corner_b) {
                    return LRESULT(HTBOTTOMRIGHT as isize);
                }
                if left {
                    return LRESULT(HTLEFT as isize);
                }
                if right {
                    return LRESULT(HTRIGHT as isize);
                }
                if top {
                    return LRESULT(HTTOP as isize);
                }
                if bottom {
                    return LRESULT(HTBOTTOM as isize);
                }
                let close_rc = settings_close_rect(cw, ch);
                let header_h = (52.0 * (ch as f32 / CLIENT_H as f32)).round() as i32;
                if pt_in_rect(close_rc, pt.x, pt.y) {
                    LRESULT(HTCLIENT as isize)
                } else if pt.y >= 0 && pt.y < header_h {
                    LRESULT(HTCAPTION as isize)
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            WM_MOUSEMOVE => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let (cw, ch) = settings_client_size();
                let close_rc = settings_close_rect(cw, ch);
                update_close_hover(hwnd, close_rc, &SETTINGS_CLOSE_HOVER, pt_in_rect(close_rc, x, y));
                LRESULT(0)
            }
            WM_MOUSELEAVE => {
                let (cw, ch) = settings_client_size();
                let close_rc = settings_close_rect(cw, ch);
                update_close_hover(hwnd, close_rc, &SETTINGS_CLOSE_HOVER, false);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let (cw, ch) = settings_client_size();
                let close_rc = settings_close_rect(cw, ch);
                if pt_in_rect(close_rc, x, y) {
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            // Labels (and read-only hotkey boxes) paint on the brand surfaces.
            WM_CTLCOLORSTATIC => color_static(wparam, lparam),
            WM_CTLCOLOREDIT => color_edit(wparam, lparam),
            WM_CTLCOLORLISTBOX => color_listbox(wparam),
            WM_CTLCOLORBTN => color_btn(wparam, lparam, true),
            WM_DRAWITEM => {
                if on_draw_item(lparam) {
                    LRESULT(1)
                } else {
                    DefWindowProcW(hwnd, msg, wparam, lparam)
                }
            }
            WM_MEASUREITEM => on_measure_item(lparam),
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                let code = ((wparam.0 >> 16) & 0xFFFF) as u16;
                if code == BN_CLICKED_CODE {
                    if is_check_id(id) {
                        if let Ok(ctl) = GetDlgItem(Some(hwnd), id) {
                            toggle_check(ctl);
                        }
                        if id == IDC_MIC {
                            update_audio_controls(hwnd);
                        }
                        return LRESULT(0);
                    }
                    if is_choice_id(id) {
                        open_dropdown(hwnd, id);
                        return LRESULT(0);
                    }
                    match id {
                        IDC_SAVE => {
                            if save_settings(hwnd) {
                                let _ = DestroyWindow(hwnd);
                            }
                        }
                        IDC_CANCEL => {
                            let _ = DestroyWindow(hwnd);
                        }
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
                if let Ok(mut guard) = SETTINGS_LAYOUTS.lock() {
                    guard.clear();
                }
                if let Some(shared) = shared_from(hwnd) {
                    let mut win_rc = RECT::default();
                    if GetWindowRect(hwnd, &mut win_rc).is_ok() {
                        let bounds = [
                            win_rc.left,
                            win_rc.top,
                            win_rc.right - win_rc.left,
                            win_rc.bottom - win_rc.top,
                        ];
                        if shared.config.settings_bounds != Some(bounds)
                            && bounds[2] >= MIN_CLIENT_W
                            && bounds[3] >= MIN_CLIENT_H
                        {
                            shared.config.settings_bounds = Some(bounds);
                            let _ = (shared.callbacks.on_save_settings)(shared.config.clone());
                        }
                    }
                    if shared.settings_hwnd == hwnd {
                        shared.settings_hwnd = HWND(std::ptr::null_mut());
                    }
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}
