//! In-game clip menu (default Alt+Z): a topmost Win32 panel created on demand.
//!
//! Styled with the NOXES studio brand: Deep Ink canvas, Carbon surfaces,
//! Graphite hairlines, Vermilion signal accents, Barlow Condensed headings and
//! Inter interface text.
//!
//! Three views live inside the same panel (never opening a separate Settings
//! window):
//!
//! * **Clip list:** game filter pills (`ALL` + per-game folders), primary
//!   actions (`Save clip`, `Record`, `Folder`, `Settings`), and paged clip rows
//!   with one-click in-menu playback plus `Open`, `Folder`, and `Delete`.
//! * **YouTube-style Player:** wider 16:9 Windows Media Foundation (`mfplay`)
//!   surface with a translucent bottom control overlay: full-width Vermilion
//!   scrubber bar with hover timestamp preview, crisp vector icons (`Prev`,
//!   `Play/Pause`, `Next`, `Mute`, draggable inline volume slider, time
//!   readout, `Clips`, `Fullscreen`), wheel-to-volume, auto-hide while playing,
//!   and a clean info/action bar underneath (`Open`, `Folder`, `Delete`).
//! * **Tabbed Settings (`General`, `Clips`, `Audio`, `Games`):** every setting
//!   edited right inside Alt+Z, including an in-menu running-app picker and
//!   folder picker dialog.
//!
//! The panel window, its fonts, the player and the clip list exist only while
//! the menu is open. On close everything is destroyed and the working set is
//! trimmed back to Windows, so a closed menu uses no RAM and no CPU.

use crate::brand::{self, Face};
use crate::settings;
use crate::{MenuAction, NoticeKind, UiShared, pcwstr, register_class, shared_from, wide};
use ringclip_audio::list_microphones;
use ringclip_core::autostart;
use ringclip_core::config::{AudioMode, BUFFER_CHOICES, MicMode, VideoCodec, default_output_dir};
use ringclip_core::hotkey::parse_hotkey;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{
    COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, SYSTEMTIME, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, BeginPaint,
    BitBlt, COLOR_WINDOW, ClientToScreen, CreateCompatibleBitmap, CreateCompatibleDC,
    CreateDIBSection, CreatePen, CreateSolidBrush, DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS,
    DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DeleteObject, Ellipse, EndPaint,
    GetDC, GetMonitorInfoW, GetStockObject, GdiFlush, HDC, HGDIOBJ, InvalidateRect, LineTo, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromWindow, MoveToEx, NULL_PEN, PAINTSTRUCT, PS_SOLID, Polygon, ReleaseDC,
    SRCCOPY, ScreenToClient, SelectObject, ValidateRect,
};
use windows::Win32::Media::MediaFoundation::{
    IMFPMediaItem, IMFPMediaPlayer, IMFPMediaPlayerCallback, MFPCreateMediaPlayer,
    MFP_MEDIAPLAYER_STATE_PLAYING, MFP_OPTION_NONE,
};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantToInt64};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::System::Variant::VT_I8;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
    ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BS_DEFPUSHBUTTON, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    ES_AUTOHSCROLL, GWLP_USERDATA, GetClientRect, GetCursorPos, GetDlgItem, GetForegroundWindow,
    GetMessageW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, HMENU, HWND_TOPMOST,
    IDC_ARROW, IsWindow, LoadCursorW, MA_NOACTIVATE, MSG, PostMessageW, PostQuitMessage, SW_HIDE,
    SW_SHOWNOACTIVATE, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SetCursor, SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow,
    TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE,
    WM_COMMAND, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONDOWN, WM_SETCURSOR, WM_SIZE,
    WM_TIMER, WS_CHILD, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
    WS_VISIBLE,
};
use windows::core::{GUID, PCWSTR, w};

const PANEL_CLASS: &str = "RingClipClipMenu";
const VIDEO_CLASS: &str = "RingClipVideoSurface";
const OVERLAY_CLASS: &str = "RingClipPlayerOverlay";
/// Posted by the keyboard hook thread when a hotkey capture finishes.
const WM_APP_PANEL_CAPTURE: u32 = 0x8000 + 7;
/// Posted when Esc is pressed while the clip menu is open.
const WM_APP_PANEL_ESCAPE: u32 = 0x8000 + 8;
/// Posted when a player keyboard shortcut is pressed while the player is open.
const WM_APP_PANEL_KEY: u32 = 0x8000 + 9;
/// Rows shown per page on the clip list.
const MAX_ROWS: usize = 8;
/// Timer that watches for outside clicks, drags and player state.
const TIMER_OUTSIDE: usize = 2;
const OUTSIDE_POLL_MS: u32 = 40;

// Shared spacing tokens (pixels at 96 DPI).
const PAD_X: i32 = 22;
const TOP_RULE: i32 = 2;
const TITLE_Y: i32 = 20;
const TITLE_H: i32 = 38;
const FOOTER_H: i32 = 38;
const RADIUS: i32 = 4;

// Clip list geometry.
const LIST_W: i32 = 640;
const TOOLBAR_Y: i32 = 68;
const BTN_H: i32 = 34;
const BTN_GAP: i32 = 8;
const FILTER_Y: i32 = 112;
const FILTER_H: i32 = 26;
const ROWS_TOP_PLAIN: i32 = 116;
const ROWS_TOP_FILTERED: i32 = 148;
const ROW_H: i32 = 62;
const EMPTY_H: i32 = 104;
const ROW_BTN_W: i32 = 54;
const ROW_BTN_H: i32 = 26;
const ROW_BTN_GAP: i32 = 5;
const PAGE_BTN_W: i32 = 54;
const PAGE_BTN_H: i32 = 26;
const PAGE_BTN_GAP: i32 = 6;
const MAX_FILTER_PILLS: usize = 5;

// YouTube-style player geometry (exact 16:9 in normal mode).
const PLAYER_W: i32 = 684;
const VIDEO_X: i32 = PAD_X;
const VIDEO_Y: i32 = 68;
const VIDEO_W: i32 = PLAYER_W - 2 * PAD_X; // 640
const VIDEO_H: i32 = 360; // 640x360 = exact 16:9
const INFO_Y: i32 = VIDEO_Y + VIDEO_H + 14;
const PLAYER_H: i32 = INFO_Y + 46 + FOOTER_H + 8;
const BAND_NORMAL_H: i32 = 82;
const BAND_FULL_H: i32 = 108;
const IDLE_HIDE_MS: u64 = 2500;

// In-menu tabbed settings geometry.
const SET_W: i32 = LIST_W;
const SET_H: i32 = 496;
const SET_TABS_Y: i32 = 66;
const SET_TABS_H: i32 = 32;
const SET_BODY_Y: i32 = 126;
const SET_ERROR_Y: i32 = SET_H - FOOTER_H - 64;
const SET_BTN_Y: i32 = SET_H - FOOTER_H - 42;
const SET_BTN_H: i32 = 34;

const BITRATE_PRESETS: [u32; 7] = [0, 6_000, 8_000, 12_000, 16_000, 24_000, 35_000];
const AUDIO_MODES: [AudioMode; 3] = [AudioMode::All, AudioMode::GameOnly, AudioMode::Exclude];
const MIC_MODES: [MicMode; 2] = [MicMode::Mix, MicMode::Separate];
const MAX_PICKER_ROWS: usize = 8;
const PICKER_ROW_H: i32 = 32;

static CLASS_ONCE: Once = Once::new();
static VIDEO_CLASS_ONCE: Once = Once::new();
static OVERLAY_CLASS_ONCE: Once = Once::new();
static PANEL_HWND: AtomicIsize = AtomicIsize::new(0);
static CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
static DIALOG_OPEN: AtomicBool = AtomicBool::new(false);
static PLAYER_OPEN: AtomicBool = AtomicBool::new(false);
static CAPTURE_OUTCOME: Mutex<Option<CaptureOutcome>> = Mutex::new(None);

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    Clips,
    Audio,
    Games,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListTarget {
    Exclude,
    Allow,
    Block,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    // List view
    Save,
    Record,
    Folder,
    Settings,
    Filter(usize),
    Play(usize),
    RowRename(usize),
    RowOpen(usize),
    RowFolder(usize),
    Delete(usize),
    PrevPage,
    NextPage,
    // Player view
    PlayerToggle,
    PlayerPrev,
    PlayerNext,
    PlayerSeek,
    PlayerMute,
    PlayerVolBar,
    PlayerSetIn,
    PlayerSetOut,
    PlayerTrimSave,
    PlayerOpen,
    PlayerRename,
    PlayerFolder,
    PlayerDelete,
    PlayerFull,
    PlayerBack,
    // Settings tabs & actions
    SetTab(SettingsTab),
    SettingsSave,
    SettingsBack,
    // General tab
    SetHotkey(usize),
    SetBuffer(usize),
    SetDesktop,
    SetSubfolder,
    SetAutostart,
    // Clips tab
    SetOutputBrowse,
    SetOutputReset,
    SetCodec(VideoCodec),
    SetFps(u32),
    SetBitratePrev,
    SetBitrateNext,
    // Audio tab
    SetLoopback,
    SetAudioMode(usize),
    SetMic,
    SetMicMode(usize),
    SetMicDevPrev,
    SetMicDevNext,
    SetExcludeAdd,
    SetExcludeRemove(usize),
    // Games tab
    SetAutoDetect,
    SetAllowAdd,
    SetAllowRemove(usize),
    SetBlockAdd,
    SetBlockRemove(usize),
    // In-menu app picker
    PickerItem(usize),
    PickerBack,
}

#[derive(Clone)]
struct Row {
    path: PathBuf,
    title: String,
    game: String,
    meta: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HotkeyField {
    Save,
    Record,
    Menu,
}

#[derive(Debug)]
enum CaptureOutcome {
    Label(String),
    Cancel,
    Invalid,
}

struct AppPickerState {
    target: ListTarget,
    apps: Vec<String>,
    top: usize,
}

struct SettingsState {
    tab: SettingsTab,
    // General
    save_hotkey: String,
    record_hotkey: String,
    menu_hotkey: String,
    buffer_secs: u32,
    capture_desktop: bool,
    subfolder_per_game: bool,
    autostart: bool,
    // Clips
    output_dir: String,
    codec: VideoCodec,
    fps: u32,
    bitrate_kbps: u32,
    // Audio
    loopback_audio: bool,
    audio_mode: AudioMode,
    audio_exclude: Vec<String>,
    microphone: bool,
    mic_mode: MicMode,
    mic_device: String,
    mic_ids: Vec<String>,
    mic_names: Vec<String>,
    // Games
    auto_detect_games: bool,
    allowlist: Vec<String>,
    blocklist: Vec<String>,
    // UI state
    capture: Option<HotkeyField>,
    picker: Option<AppPickerState>,
    error: Option<String>,
}

struct PanelFonts {
    eyebrow: isize,
    title: isize,
    index: isize,
    row_title: isize,
    meta: isize,
    button: isize,
    small_button: isize,
    micro: isize,
}

impl PanelFonts {
    unsafe fn create() -> Self {
        unsafe {
            Self {
                eyebrow: brand::font(Face::SemiBold, 10),
                title: brand::font(Face::DisplayBold, 28),
                index: brand::font(Face::DisplayBold, 16),
                row_title: brand::font(Face::SemiBold, 13),
                meta: brand::font(Face::Regular, 12),
                button: brand::font(Face::SemiBold, 12),
                small_button: brand::font(Face::SemiBold, 11),
                micro: brand::font(Face::Medium, 11),
            }
        }
    }

    unsafe fn delete(&self) {
        unsafe {
            for raw in [
                self.eyebrow,
                self.title,
                self.index,
                self.row_title,
                self.meta,
                self.button,
                self.small_button,
                self.micro,
            ] {
                if raw != 0 {
                    let _ = DeleteObject(brand::hgdi(raw));
                }
            }
        }
    }
}

/// The in-menu YouTube-style video player (Windows Media Foundation `mfplay`).
struct Player {
    path: PathBuf,
    title: String,
    meta: String,
    /// Index in the currently filtered clip list (`filtered_rows`).
    index: usize,
    fullscreen: bool,
    surface: HWND,
    overlay: HWND,
    media: IMFPMediaPlayer,
    playing: bool,
    muted: bool,
    volume: f32,
    pos: i64,
    dur: i64,
    overlay_visible: bool,
    last_activity: Instant,
    last_bucket: i64,
    /// Cursor x (panel client coords) while hovering or dragging the seek bar.
    seek_hover_x: Option<i32>,
    /// Optional trim in-point (100 ns units).
    trim_in: Option<i64>,
    /// Optional trim out-point (100 ns units).
    trim_out: Option<i64>,
}

struct Panel {
    hwnd: HWND,
    dir: PathBuf,
    /// All clips in `dir` and game subfolders, newest first.
    all_rows: Vec<Row>,
    /// Indices into `all_rows` matching the active game filter.
    filtered: Vec<usize>,
    /// Game filter pill labels: `["All", "Valorant", ...]`.
    filters: Vec<String>,
    /// Active filter index (`0` = All).
    active_filter: usize,
    /// First visible row in `filtered`.
    top: usize,
    hover: Option<Hit>,
    fonts: PanelFonts,
    w: i32,
    height: i32,
    hotkey: String,
    menu_hotkey: String,
    player: Option<Player>,
    settings: Option<SettingsState>,
    seeking: bool,
    vol_dragging: bool,
}

thread_local! {
    static PANEL: RefCell<Option<Panel>> = const { RefCell::new(None) };
}

// ---------------------------------------------------------------------------
// Public-in-crate entry points (unchanged signatures)
// ---------------------------------------------------------------------------

pub(crate) fn toggle(shared: &mut UiShared) {
    if is_open() {
        close();
    } else {
        open_panel(shared);
    }
}

pub(crate) fn is_open() -> bool {
    PANEL.with(|slot| slot.borrow().is_some())
}

pub(crate) fn is_capturing() -> bool {
    CAPTURE_ACTIVE.load(Ordering::SeqCst)
}

pub(crate) fn capture_key(vk: u32, alt_flag: bool) -> bool {
    if !is_capturing() {
        return false;
    }
    let is_modifier = matches!(vk, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0..=0xA5);
    if is_modifier {
        return false;
    }
    let outcome = if vk == 0x1B {
        CaptureOutcome::Cancel
    } else {
        let mods = unsafe { crate::hotkey_hook::current_modifiers(alt_flag) };
        match settings::hotkey_label(vk, mods) {
            Some(label) => CaptureOutcome::Label(label),
            None => CaptureOutcome::Invalid,
        }
    };
    let done = !matches!(outcome, CaptureOutcome::Invalid);
    if let Ok(mut slot) = CAPTURE_OUTCOME.lock() {
        *slot = Some(outcome);
    }
    if done {
        CAPTURE_ACTIVE.store(false, Ordering::SeqCst);
    }
    let raw = PANEL_HWND.load(Ordering::SeqCst);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(raw as *mut _)),
                WM_APP_PANEL_CAPTURE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
    true
}

pub(crate) fn request_escape() {
    let raw = PANEL_HWND.load(Ordering::SeqCst);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(raw as *mut _)),
                WM_APP_PANEL_ESCAPE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

pub(crate) fn handle_player_key(vk: u32) -> bool {
    if !PLAYER_OPEN.load(Ordering::SeqCst)
        || CAPTURE_ACTIVE.load(Ordering::SeqCst)
        || DIALOG_OPEN.load(Ordering::SeqCst)
    {
        return false;
    }
    let handled = matches!(
        vk,
        0x20 | 0x25 | 0x26 | 0x27 | 0x28 | 0x46 | 0x49 | 0x4D | 0x4F | 0xDB | 0xDD
    );
    if !handled {
        return false;
    }
    let raw = PANEL_HWND.load(Ordering::SeqCst);
    if raw == 0 {
        return false;
    }
    unsafe {
        let _ = PostMessageW(
            Some(HWND(raw as *mut _)),
            WM_APP_PANEL_KEY,
            WPARAM(vk as usize),
            LPARAM(0),
        );
    }
    true
}

pub(crate) fn close() {
    let raw = PANEL_HWND.swap(0, Ordering::SeqCst);
    CAPTURE_ACTIVE.store(false, Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    stop_player();
    unsafe {
        let hwnd = HWND(raw as *mut _);
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = DestroyWindow(hwnd);
        }
    }
}

fn rebuild_filters_and_view(p: &mut Panel) {
    let mut games: Vec<String> = Vec::new();
    for r in &p.all_rows {
        if !games.iter().any(|g| g.eq_ignore_ascii_case(&r.game)) {
            games.push(r.game.clone());
        }
    }
    let prev_label = p.filters.get(p.active_filter).cloned();
    p.filters.clear();
    if games.len() >= 2 {
        p.filters.push("All".to_string());
        for g in games.into_iter().take(MAX_FILTER_PILLS - 1) {
            p.filters.push(g);
        }
    }
    p.active_filter = prev_label
        .and_then(|lbl| p.filters.iter().position(|f| f == &lbl))
        .unwrap_or(0);
    p.filtered.clear();
    if p.active_filter == 0 || p.filters.is_empty() {
        p.filtered.extend(0..p.all_rows.len());
    } else {
        let target = &p.filters[p.active_filter];
        for (i, r) in p.all_rows.iter().enumerate() {
            if r.game.eq_ignore_ascii_case(target) {
                p.filtered.push(i);
            }
        }
    }
    p.top = p.top.min(max_top(p.filtered.len()));
}

fn has_filters(p: &Panel) -> bool {
    p.filters.len() >= 2
}

fn rows_top(p: &Panel) -> i32 {
    if has_filters(p) {
        ROWS_TOP_FILTERED
    } else {
        ROWS_TOP_PLAIN
    }
}

fn visible_rows(p: &Panel) -> usize {
    if p.player.is_some() || p.settings.is_some() {
        0
    } else {
        MAX_ROWS.min(p.filtered.len().saturating_sub(p.top))
    }
}

fn max_top(total: usize) -> usize {
    total.saturating_sub(MAX_ROWS)
}

fn panel_list_height(p: &Panel) -> i32 {
    let vis = visible_rows(p);
    let list_h = if vis == 0 {
        EMPTY_H
    } else {
        vis as i32 * ROW_H
    };
    rows_top(p) + list_h + FOOTER_H
}

fn open_panel(shared: &mut UiShared) {
    unsafe {
        let dir = shared.config.output_path();
        let all_rows = rows_from_dir(&dir);
        let Ok(hinstance) = GetModuleHandleW(None) else {
            return;
        };
        let class_name = wide(PANEL_CLASS);
        CLASS_ONCE.call_once(|| {
            let _ = register_class(
                pcwstr(&class_name),
                Some(panel_proc),
                hinstance,
                COLOR_WINDOW.0,
            );
        });
        let fonts = PanelFonts::create();
        let mut temp = Panel {
            hwnd: HWND(std::ptr::null_mut()),
            dir,
            all_rows,
            filtered: Vec::new(),
            filters: Vec::new(),
            active_filter: 0,
            top: 0,
            hover: None,
            fonts,
            w: LIST_W,
            height: 200,
            hotkey: shared.config.hotkey.clone(),
            menu_hotkey: shared.config.menu_hotkey.clone(),
            player: None,
            settings: None,
            seeking: false,
            vol_dragging: false,
        };
        rebuild_filters_and_view(&mut temp);
        let height = panel_list_height(&temp);
        temp.height = height;
        let (x, y) = panel_position(LIST_W, height);
        let hwnd = match CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            pcwstr(&class_name),
            w!("ringclip-clips"),
            WS_POPUP,
            x,
            y,
            LIST_W,
            height,
            None,
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                temp.fonts.delete();
                tracing::warn!(error = %e, "cannot create the clip menu window");
                return;
            }
        };
        temp.hwnd = hwnd;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, shared as *mut UiShared as isize);
        CAPTURE_ACTIVE.store(false, Ordering::SeqCst);
        PANEL.with(|slot| {
            *slot.borrow_mut() = Some(temp);
        });
        PANEL_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            LIST_W,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        SetTimer(Some(hwnd), TIMER_OUTSIDE, OUTSIDE_POLL_MS, None);
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
}

fn panel_position(w: i32, height: i32) -> (i32, i32) {
    unsafe {
        let fg = GetForegroundWindow();
        let monitor = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let rc = info.rcMonitor;
            let x = (rc.right - w - 16).max(rc.left + 8);
            let y = (rc.top + ((rc.bottom - rc.top) - height) / 2).max(rc.top + 8);
            (x, y)
        } else {
            (16, 16)
        }
    }
}

fn monitor_rect(hwnd: HWND) -> Option<RECT> {
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            Some(info.rcMonitor)
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Layout geometry & hit testing
// ---------------------------------------------------------------------------

fn button_rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

fn in_rect(r: RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn toolbar_rect(i: usize) -> RECT {
    let bw = (LIST_W - 2 * PAD_X - 3 * BTN_GAP) / 4;
    let x = PAD_X + i as i32 * (bw + BTN_GAP);
    button_rect(x, TOOLBAR_Y, bw, BTN_H)
}

fn filter_rect(count: usize, i: usize) -> RECT {
    let gap = 6;
    let avail = LIST_W - 2 * PAD_X - gap * (count.saturating_sub(1) as i32);
    let pw = (avail / count.max(1) as i32).clamp(58, 108);
    let x = PAD_X + i as i32 * (pw + gap);
    button_rect(x, FILTER_Y, pw, FILTER_H)
}

fn row_delete_rect(top_y: i32, i: usize) -> RECT {
    let y0 = top_y + i as i32 * ROW_H;
    button_rect(
        LIST_W - PAD_X - ROW_BTN_W,
        y0 + (ROW_H - ROW_BTN_H) / 2,
        ROW_BTN_W,
        ROW_BTN_H,
    )
}

fn row_folder_rect(top_y: i32, i: usize) -> RECT {
    let del = row_delete_rect(top_y, i);
    button_rect(
        del.left - ROW_BTN_GAP - ROW_BTN_W,
        del.top,
        ROW_BTN_W,
        ROW_BTN_H,
    )
}

fn row_open_rect(top_y: i32, i: usize) -> RECT {
    let folder = row_folder_rect(top_y, i);
    button_rect(
        folder.left - ROW_BTN_GAP - ROW_BTN_W,
        folder.top,
        ROW_BTN_W,
        ROW_BTN_H,
    )
}

fn row_rename_rect(top_y: i32, i: usize) -> RECT {
    let open = row_open_rect(top_y, i);
    button_rect(open.left - ROW_BTN_GAP - 56, open.top, 56, ROW_BTN_H)
}

fn page_prev_rect(height: i32) -> RECT {
    let y = height - FOOTER_H + (FOOTER_H - PAGE_BTN_H) / 2;
    let next_left = LIST_W - PAD_X - PAGE_BTN_W;
    button_rect(next_left - PAGE_BTN_GAP - PAGE_BTN_W, y, PAGE_BTN_W, PAGE_BTN_H)
}

fn page_next_rect(height: i32) -> RECT {
    let y = height - FOOTER_H + (FOOTER_H - PAGE_BTN_H) / 2;
    button_rect(LIST_W - PAD_X - PAGE_BTN_W, y, PAGE_BTN_W, PAGE_BTN_H)
}

// Player below-video action bar rects (normal mode).
fn player_delete_rect() -> RECT {
    button_rect(PLAYER_W - PAD_X - 54, INFO_Y + 6, 54, 28)
}

fn player_folder_rect() -> RECT {
    let d = player_delete_rect();
    button_rect(d.left - 5 - 52, d.top, 52, 28)
}

fn player_open_rect() -> RECT {
    let f = player_folder_rect();
    button_rect(f.left - 5 - 48, f.top, 48, 28)
}

fn player_rename_rect() -> RECT {
    let o = player_open_rect();
    button_rect(o.left - 5 - 56, o.top, 56, 28)
}

fn player_trim_save_rect() -> RECT {
    let r = player_rename_rect();
    button_rect(r.left - 17 - 48, r.top, 48, 28)
}

fn player_trim_out_rect() -> RECT {
    let t = player_trim_save_rect();
    button_rect(t.left - 4 - 46, t.top, 46, 28)
}

fn player_trim_in_rect() -> RECT {
    let o = player_trim_out_rect();
    button_rect(o.left - 4 - 42, o.top, 42, 28)
}

struct PlayerLayout {
    video: RECT,
    footer_top: Option<i32>,
}

fn player_layout(w: i32, h: i32, fullscreen: bool) -> PlayerLayout {
    if !fullscreen {
        return PlayerLayout {
            video: button_rect(VIDEO_X, VIDEO_Y, VIDEO_W, VIDEO_H),
            footer_top: Some(h - FOOTER_H),
        };
    }
    let vh = h.min(w * 9 / 16).max(1);
    let vw = (vh * 16 / 9).min(w).max(1);
    let vx = (w - vw) / 2;
    let vy = (h - vh) / 2;
    PlayerLayout {
        video: button_rect(vx, vy, vw, vh),
        footer_top: None,
    }
}

/// Single YouTube-style overlay bar at the bottom of the video:
/// full-width seek rail on top, crisp transport icons + inline volume slider
/// + time readout + Back/Fullscreen buttons below.
#[derive(Clone, Copy)]
struct OverlayLayout {
    band: RECT,
    seek: RECT,
    prev: RECT,
    toggle: RECT,
    next: RECT,
    mute: RECT,
    vol_bar: RECT,
    time: RECT,
    back: RECT,
    full: RECT,
}

fn overlay_band(video: RECT, fullscreen: bool) -> RECT {
    let want = if fullscreen { BAND_FULL_H } else { BAND_NORMAL_H };
    let h = want.min(video.bottom - video.top).max(1);
    RECT {
        left: video.left,
        top: video.bottom - h,
        right: video.right,
        bottom: video.bottom,
    }
}

fn overlay_layout(video: RECT, fullscreen: bool) -> OverlayLayout {
    let band = overlay_band(video, fullscreen);
    let inset = if fullscreen { 28 } else { 16 };
    let gap = if fullscreen { 10 } else { 6 };
    let seek_cy = band.top + if fullscreen { 32 } else { 26 };
    let seek = RECT {
        left: band.left + inset,
        top: seek_cy - 3,
        right: band.right - inset,
        bottom: seek_cy + 3,
    };
    let row_h = if fullscreen { 42 } else { 34 };
    let row_y = seek_cy + if fullscreen { 18 } else { 14 };
    let icon_w = if fullscreen { 40 } else { 32 };
    let mut x = band.left + inset;
    let prev = button_rect(x, row_y, icon_w, row_h);
    x += icon_w + gap;
    let toggle = button_rect(x, row_y, icon_w + 8, row_h);
    x += icon_w + 8 + gap;
    let next = button_rect(x, row_y, icon_w, row_h);
    x += icon_w + gap + 6;
    let mute = button_rect(x, row_y, icon_w, row_h);
    x += icon_w + 4;
    let vol_w = if fullscreen { 112 } else { 76 };
    let vol_bar = button_rect(x, row_y, vol_w, row_h);
    x += vol_w + if fullscreen { 22 } else { 16 };

    let full_w = if fullscreen { 44 } else { 34 };
    let back_w = if fullscreen { 84 } else { 68 };
    let full = button_rect(band.right - inset - full_w, row_y, full_w, row_h);
    let back = button_rect(full.left - gap - back_w, row_y, back_w, row_h);
    let time = RECT {
        left: x,
        top: row_y,
        right: (back.left - gap).max(x),
        bottom: row_y + row_h,
    };
    OverlayLayout {
        band,
        seek,
        prev,
        toggle,
        next,
        mute,
        vol_bar,
        time,
        back,
        full,
    }
}

// Settings tab bar and control rects.
fn set_tab_rect(i: usize) -> RECT {
    let tab_w = (SET_W - 2 * PAD_X) / 4;
    button_rect(PAD_X + i as i32 * tab_w, SET_TABS_Y, tab_w, SET_TABS_H)
}

fn set_save_rect() -> RECT {
    button_rect(PAD_X, SET_BTN_Y, 180, SET_BTN_H)
}

fn set_back_rect() -> RECT {
    button_rect(SET_W - PAD_X - 110, SET_BTN_Y, 110, SET_BTN_H)
}

fn set_hotkey_rect(i: usize) -> RECT {
    button_rect(220, SET_BODY_Y + i as i32 * 38, SET_W - PAD_X - 220, 28)
}

fn set_buffer_chip_rect(i: usize) -> RECT {
    let gap = 6;
    let total_w = SET_W - 2 * PAD_X;
    let cw = (total_w - gap * (BUFFER_CHOICES.len() as i32 - 1)) / BUFFER_CHOICES.len() as i32;
    button_rect(PAD_X + i as i32 * (cw + gap), SET_BODY_Y + 136, cw, 28)
}

fn set_general_check_rect(i: usize) -> RECT {
    button_rect(PAD_X, SET_BODY_Y + 182 + i as i32 * 32, SET_W - 2 * PAD_X, 24)
}

fn set_clips_browse_rect() -> RECT {
    button_rect(SET_W - PAD_X - 170, SET_BODY_Y + 26, 92, 28)
}

fn set_clips_reset_rect() -> RECT {
    button_rect(SET_W - PAD_X - 72, SET_BODY_Y + 26, 72, 28)
}

fn set_codec_rect(i: usize) -> RECT {
    button_rect(220 + i as i32 * 104, SET_BODY_Y + 80, 98, 30)
}

fn set_fps_rect(i: usize) -> RECT {
    button_rect(220 + i as i32 * 104, SET_BODY_Y + 124, 98, 30)
}

fn set_bitrate_prev_rect() -> RECT {
    button_rect(220, SET_BODY_Y + 168, 34, 30)
}

fn set_bitrate_next_rect() -> RECT {
    button_rect(220 + 166, SET_BODY_Y + 168, 34, 30)
}

fn set_audio_loopback_rect() -> RECT {
    button_rect(PAD_X, SET_BODY_Y + 2, SET_W - 2 * PAD_X, 24)
}

fn set_audio_mode_rect(i: usize) -> RECT {
    let gap = 6;
    let cw = (SET_W - 2 * PAD_X - gap * 2) / 3;
    button_rect(PAD_X + i as i32 * (cw + gap), SET_BODY_Y + 34, cw, 28)
}

fn set_exclude_add_rect() -> RECT {
    button_rect(SET_W - PAD_X - 96, SET_BODY_Y + 72, 96, 24)
}

fn set_audio_mic_rect() -> RECT {
    button_rect(PAD_X, SET_BODY_Y + 150, SET_W - 2 * PAD_X, 24)
}

fn set_mic_mode_rect(i: usize) -> RECT {
    let gap = 8;
    let cw = (SET_W - 2 * PAD_X - gap) / 2;
    button_rect(PAD_X + i as i32 * (cw + gap), SET_BODY_Y + 182, cw, 28)
}

fn set_mic_prev_rect() -> RECT {
    button_rect(PAD_X, SET_BODY_Y + 220, 32, 28)
}

fn set_mic_next_rect() -> RECT {
    button_rect(SET_W - PAD_X - 32, SET_BODY_Y + 220, 32, 28)
}

fn set_games_autodetect_rect() -> RECT {
    button_rect(PAD_X, SET_BODY_Y + 2, SET_W - 2 * PAD_X, 24)
}

fn set_allow_add_rect() -> RECT {
    button_rect(SET_W - PAD_X - 96, SET_BODY_Y + 42, 96, 24)
}

fn set_block_add_rect() -> RECT {
    button_rect(SET_W - PAD_X - 96, SET_BODY_Y + 160, 96, 24)
}

/// Computes clickable chip rects for an app list (up to 6 visible chips).
fn app_chip_rects(items: &[String], top_y: i32) -> Vec<(usize, RECT)> {
    let mut out = Vec::new();
    let max_x = SET_W - PAD_X;
    let mut x = PAD_X;
    let mut y = top_y;
    let mut rows_used = 0;
    for (idx, name) in items.iter().enumerate() {
        let est_w = (name.len() as i32 * 7 + 34).clamp(76, 170);
        if x + est_w > max_x && x > PAD_X {
            x = PAD_X;
            y += 28;
            rows_used += 1;
            if rows_used >= 2 {
                break;
            }
        }
        out.push((idx, button_rect(x, y, est_w.min(max_x - x), 24)));
        x += est_w + 6;
    }
    out
}

fn picker_item_rect(i: usize) -> RECT {
    button_rect(PAD_X, SET_BODY_Y + 34 + i as i32 * PICKER_ROW_H, SET_W - 2 * PAD_X, PICKER_ROW_H - 4)
}

fn hit_player(p: &Panel, x: i32, y: i32) -> Option<Hit> {
    let pl = p.player.as_ref()?;
    let video = player_layout(p.w, p.height, pl.fullscreen).video;
    let ov = overlay_layout(video, pl.fullscreen);
    if pl.overlay_visible {
        let pad = if pl.fullscreen { 12 } else { 9 };
        let seek_hit = RECT {
            left: ov.seek.left,
            top: ov.seek.top - pad,
            right: ov.seek.right,
            bottom: ov.seek.bottom + pad,
        };
        if in_rect(seek_hit, x, y) {
            return Some(Hit::PlayerSeek);
        }
        if in_rect(ov.prev, x, y) {
            return Some(Hit::PlayerPrev);
        }
        if in_rect(ov.toggle, x, y) {
            return Some(Hit::PlayerToggle);
        }
        if in_rect(ov.next, x, y) {
            return Some(Hit::PlayerNext);
        }
        if in_rect(ov.mute, x, y) {
            return Some(Hit::PlayerMute);
        }
        if in_rect(ov.vol_bar, x, y) {
            return Some(Hit::PlayerVolBar);
        }
        if in_rect(ov.back, x, y) {
            return Some(Hit::PlayerBack);
        }
        if in_rect(ov.full, x, y) {
            return Some(Hit::PlayerFull);
        }
    }
    if !pl.fullscreen {
        if in_rect(player_trim_in_rect(), x, y) {
            return Some(Hit::PlayerSetIn);
        }
        if in_rect(player_trim_out_rect(), x, y) {
            return Some(Hit::PlayerSetOut);
        }
        if in_rect(player_trim_save_rect(), x, y) {
            return Some(Hit::PlayerTrimSave);
        }
        if in_rect(player_rename_rect(), x, y) {
            return Some(Hit::PlayerRename);
        }
        if in_rect(player_open_rect(), x, y) {
            return Some(Hit::PlayerOpen);
        }
        if in_rect(player_folder_rect(), x, y) {
            return Some(Hit::PlayerFolder);
        }
        if in_rect(player_delete_rect(), x, y) {
            return Some(Hit::PlayerDelete);
        }
    }
    None
}

fn hit_settings(st: &SettingsState, x: i32, y: i32) -> Option<Hit> {
    if let Some(picker) = &st.picker {
        if in_rect(set_back_rect(), x, y) {
            return Some(Hit::PickerBack);
        }
        let end = (picker.top + MAX_PICKER_ROWS).min(picker.apps.len());
        for i in 0..(end.saturating_sub(picker.top)) {
            if in_rect(picker_item_rect(i), x, y) {
                return Some(Hit::PickerItem(picker.top + i));
            }
        }
        return None;
    }
    for (i, tab) in [
        SettingsTab::General,
        SettingsTab::Clips,
        SettingsTab::Audio,
        SettingsTab::Games,
    ]
    .iter()
    .enumerate()
    {
        if in_rect(set_tab_rect(i), x, y) {
            return Some(Hit::SetTab(*tab));
        }
    }
    if in_rect(set_save_rect(), x, y) {
        return Some(Hit::SettingsSave);
    }
    if in_rect(set_back_rect(), x, y) {
        return Some(Hit::SettingsBack);
    }
    match st.tab {
        SettingsTab::General => {
            for i in 0..3 {
                if in_rect(set_hotkey_rect(i), x, y) {
                    return Some(Hit::SetHotkey(i));
                }
            }
            for i in 0..BUFFER_CHOICES.len() {
                if in_rect(set_buffer_chip_rect(i), x, y) {
                    return Some(Hit::SetBuffer(i));
                }
            }
            if in_rect(set_general_check_rect(0), x, y) {
                return Some(Hit::SetDesktop);
            }
            if in_rect(set_general_check_rect(1), x, y) {
                return Some(Hit::SetSubfolder);
            }
            if in_rect(set_general_check_rect(2), x, y) {
                return Some(Hit::SetAutostart);
            }
        }
        SettingsTab::Clips => {
            if in_rect(set_clips_browse_rect(), x, y) {
                return Some(Hit::SetOutputBrowse);
            }
            if in_rect(set_clips_reset_rect(), x, y) {
                return Some(Hit::SetOutputReset);
            }
            if in_rect(set_codec_rect(0), x, y) {
                return Some(Hit::SetCodec(VideoCodec::H264));
            }
            if in_rect(set_codec_rect(1), x, y) {
                return Some(Hit::SetCodec(VideoCodec::Hevc));
            }
            if in_rect(set_fps_rect(0), x, y) {
                return Some(Hit::SetFps(30));
            }
            if in_rect(set_fps_rect(1), x, y) {
                return Some(Hit::SetFps(60));
            }
            if in_rect(set_bitrate_prev_rect(), x, y) {
                return Some(Hit::SetBitratePrev);
            }
            if in_rect(set_bitrate_next_rect(), x, y) {
                return Some(Hit::SetBitrateNext);
            }
        }
        SettingsTab::Audio => {
            if in_rect(set_audio_loopback_rect(), x, y) {
                return Some(Hit::SetLoopback);
            }
            for i in 0..AUDIO_MODES.len() {
                if in_rect(set_audio_mode_rect(i), x, y) {
                    return Some(Hit::SetAudioMode(i));
                }
            }
            if st.audio_mode == AudioMode::Exclude {
                if in_rect(set_exclude_add_rect(), x, y) {
                    return Some(Hit::SetExcludeAdd);
                }
                for (idx, r) in app_chip_rects(&st.audio_exclude, SET_BODY_Y + 98) {
                    if in_rect(r, x, y) {
                        return Some(Hit::SetExcludeRemove(idx));
                    }
                }
            }
            if in_rect(set_audio_mic_rect(), x, y) {
                return Some(Hit::SetMic);
            }
            for i in 0..MIC_MODES.len() {
                if in_rect(set_mic_mode_rect(i), x, y) {
                    return Some(Hit::SetMicMode(i));
                }
            }
            if in_rect(set_mic_prev_rect(), x, y) {
                return Some(Hit::SetMicDevPrev);
            }
            if in_rect(set_mic_next_rect(), x, y) {
                return Some(Hit::SetMicDevNext);
            }
        }
        SettingsTab::Games => {
            if in_rect(set_games_autodetect_rect(), x, y) {
                return Some(Hit::SetAutoDetect);
            }
            if in_rect(set_allow_add_rect(), x, y) {
                return Some(Hit::SetAllowAdd);
            }
            for (idx, r) in app_chip_rects(&st.allowlist, SET_BODY_Y + 72) {
                if in_rect(r, x, y) {
                    return Some(Hit::SetAllowRemove(idx));
                }
            }
            if in_rect(set_block_add_rect(), x, y) {
                return Some(Hit::SetBlockAdd);
            }
            for (idx, r) in app_chip_rects(&st.blocklist, SET_BODY_Y + 190) {
                if in_rect(r, x, y) {
                    return Some(Hit::SetBlockRemove(idx));
                }
            }
        }
    }
    None
}

fn hit_in_panel(p: &Panel, x: i32, y: i32) -> Option<Hit> {
    if p.player.is_some() {
        return hit_player(p, x, y);
    }
    if let Some(st) = &p.settings {
        return hit_settings(st, x, y);
    }
    for i in 0..4 {
        if in_rect(toolbar_rect(i), x, y) {
            return Some(match i {
                0 => Hit::Save,
                1 => Hit::Record,
                2 => Hit::Folder,
                _ => Hit::Settings,
            });
        }
    }
    if has_filters(p) {
        for i in 0..p.filters.len() {
            if in_rect(filter_rect(p.filters.len(), i), x, y) {
                return Some(Hit::Filter(i));
            }
        }
    }
    let top_y = rows_top(p);
    let visible = visible_rows(p);
    for i in 0..visible {
        let y0 = top_y + i as i32 * ROW_H;
        if y >= y0 && y < y0 + ROW_H {
            if in_rect(row_delete_rect(top_y, i), x, y) {
                return Some(Hit::Delete(i));
            }
            if in_rect(row_folder_rect(top_y, i), x, y) {
                return Some(Hit::RowFolder(i));
            }
            if in_rect(row_open_rect(top_y, i), x, y) {
                return Some(Hit::RowOpen(i));
            }
            if in_rect(row_rename_rect(top_y, i), x, y) {
                return Some(Hit::RowRename(i));
            }
            return Some(Hit::Play(i));
        }
    }
    if p.filtered.len() > MAX_ROWS {
        if in_rect(page_prev_rect(p.height), x, y) {
            return Some(Hit::PrevPage);
        }
        if in_rect(page_next_rect(p.height), x, y) {
            return Some(Hit::NextPage);
        }
    }
    None
}

fn lparam_xy(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

fn panel_inside(x: i32, y: i32) -> bool {
    PANEL.with(|slot| match slot.borrow().as_ref() {
        Some(p) => x >= 0 && y >= 0 && x < p.w && y < p.height,
        None => false,
    })
}

fn row_at(visible_idx: usize) -> Option<(Row, usize)> {
    PANEL.with(|slot| {
        let guard = slot.borrow();
        let p = guard.as_ref()?;
        let filtered_idx = p.top + visible_idx;
        let real_idx = *p.filtered.get(filtered_idx)?;
        p.all_rows.get(real_idx).cloned().map(|r| (r, filtered_idx))
    })
}

unsafe fn update_hover(x: i32, y: i32) {
    let (changed, hwnd) = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(p) = guard.as_mut() else {
            return (false, None);
        };
        let inside = x >= 0 && y >= 0 && x < p.w && y < p.height;
        let hit = if inside { hit_in_panel(p, x, y) } else { None };
        let mut dirty = p.hover != hit;
        p.hover = hit;
        if let Some(pl) = p.player.as_mut() {
            let next_seek_x = if p.seeking || hit == Some(Hit::PlayerSeek) {
                Some(x)
            } else {
                None
            };
            if pl.seek_hover_x != next_seek_x {
                pl.seek_hover_x = next_seek_x;
                dirty = true;
            }
        }
        (dirty, if dirty { Some(p.hwnd) } else { None })
    });
    if changed {
        if let Some(hwnd) = hwnd {
            invalidate_panel(hwnd);
        }
    }
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

unsafe fn activate(hwnd: HWND, hit: Hit) {
    unsafe {
        match hit {
            Hit::Save => {
                let shared = shared_from(hwnd);
                close();
                if let Some(shared) = shared {
                    (shared.callbacks.on_menu)(MenuAction::SaveClip);
                }
            }
            Hit::Record => {
                let shared = shared_from(hwnd);
                close();
                if let Some(shared) = shared {
                    (shared.callbacks.on_menu)(MenuAction::ToggleRecording);
                }
            }
            Hit::Folder => {
                let shared = shared_from(hwnd);
                close();
                if let Some(shared) = shared {
                    (shared.callbacks.on_menu)(MenuAction::OpenClipsFolder);
                }
            }
            Hit::Settings => enter_settings(hwnd),
            Hit::Filter(i) => apply_filter(hwnd, i),
            Hit::Play(i) => {
                if let Some((row, fidx)) = row_at(i) {
                    open_player(hwnd, row, fidx, false);
                }
            }
            Hit::RowRename(i) => {
                if let Some((row, _)) = row_at(i) {
                    rename_clip_modal(hwnd, &row.path);
                    rescan();
                }
            }
            Hit::RowOpen(i) => {
                if let Some((row, _)) = row_at(i) {
                    close();
                    shell_open(&row.path);
                }
            }
            Hit::RowFolder(i) => {
                if let Some((row, _)) = row_at(i) {
                    reveal_in_explorer(&row.path);
                    close();
                }
            }
            Hit::Delete(i) => {
                if let Some((row, _)) = row_at(i) {
                    crate::thumbs::evict(&row.path);
                    if let Err(e) = std::fs::remove_file(&row.path) {
                        tracing::warn!(path = %row.path.display(), error = %e, "cannot delete clip");
                    }
                }
                rescan();
            }
            Hit::PrevPage => scroll_rows(-(MAX_ROWS as isize)),
            Hit::NextPage => scroll_rows(MAX_ROWS as isize),
            Hit::PlayerToggle => toggle_playback(),
            Hit::PlayerPrev => switch_clip(-1),
            Hit::PlayerNext => switch_clip(1),
            Hit::PlayerSeek | Hit::PlayerVolBar => {}
            Hit::PlayerMute => toggle_mute(),
            Hit::PlayerSetIn => set_trim_point(hwnd, true),
            Hit::PlayerSetOut => set_trim_point(hwnd, false),
            Hit::PlayerTrimSave => save_trimmed_clip(hwnd),
            Hit::PlayerOpen => {
                let path = player_path();
                close();
                if let Some(path) = path {
                    shell_open(&path);
                }
            }
            Hit::PlayerRename => rename_current_clip(hwnd),
            Hit::PlayerFolder => {
                if let Some(path) = player_path() {
                    reveal_in_explorer(&path);
                }
            }
            Hit::PlayerDelete => delete_current_clip(hwnd),
            Hit::PlayerFull => toggle_fullscreen(),
            Hit::PlayerBack => back_to_list(),
            // Settings navigation
            Hit::SetTab(tab) => {
                CAPTURE_ACTIVE.store(false, Ordering::SeqCst);
                edit_settings(hwnd, |st| {
                    st.tab = tab;
                    st.capture = None;
                    st.picker = None;
                    st.error = None;
                });
            }
            Hit::SettingsSave => save_inline_settings(hwnd),
            Hit::SettingsBack => {
                CAPTURE_ACTIVE.store(false, Ordering::SeqCst);
                reset_to_list_window(hwnd, true);
            }
            // General
            Hit::SetHotkey(i) => {
                let field = match i {
                    0 => HotkeyField::Save,
                    1 => HotkeyField::Record,
                    _ => HotkeyField::Menu,
                };
                begin_capture(field);
            }
            Hit::SetBuffer(i) => edit_settings(hwnd, |st| {
                st.buffer_secs = BUFFER_CHOICES[i.min(BUFFER_CHOICES.len() - 1)];
                st.error = None;
            }),
            Hit::SetDesktop => edit_settings(hwnd, |st| st.capture_desktop = !st.capture_desktop),
            Hit::SetSubfolder => {
                edit_settings(hwnd, |st| st.subfolder_per_game = !st.subfolder_per_game)
            }
            Hit::SetAutostart => edit_settings(hwnd, |st| st.autostart = !st.autostart),
            // Clips
            Hit::SetOutputBrowse => {
                let current = PANEL.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .and_then(|p| p.settings.as_ref().map(|s| s.output_dir.clone()))
                });
                if let Some(picked) = pick_output_folder(hwnd, current.as_deref()) {
                    edit_settings(hwnd, |st| {
                        st.output_dir = picked;
                        st.error = None;
                    });
                }
            }
            Hit::SetOutputReset => edit_settings(hwnd, |st| {
                st.output_dir.clear();
                st.error = None;
            }),
            Hit::SetCodec(codec) => edit_settings(hwnd, |st| st.codec = codec),
            Hit::SetFps(fps) => edit_settings(hwnd, |st| st.fps = fps),
            Hit::SetBitratePrev => edit_settings(hwnd, |st| {
                let cur = BITRATE_PRESETS
                    .iter()
                    .position(|&b| b == st.bitrate_kbps)
                    .unwrap_or(0);
                let next = if cur == 0 {
                    BITRATE_PRESETS.len() - 1
                } else {
                    cur - 1
                };
                st.bitrate_kbps = BITRATE_PRESETS[next];
            }),
            Hit::SetBitrateNext => edit_settings(hwnd, |st| {
                let cur = BITRATE_PRESETS
                    .iter()
                    .position(|&b| b == st.bitrate_kbps)
                    .unwrap_or(0);
                st.bitrate_kbps = BITRATE_PRESETS[(cur + 1) % BITRATE_PRESETS.len()];
            }),
            // Audio
            Hit::SetLoopback => edit_settings(hwnd, |st| st.loopback_audio = !st.loopback_audio),
            Hit::SetAudioMode(i) => edit_settings(hwnd, |st| {
                st.audio_mode = AUDIO_MODES[i.min(AUDIO_MODES.len() - 1)];
            }),
            Hit::SetMic => edit_settings(hwnd, |st| st.microphone = !st.microphone),
            Hit::SetMicMode(i) => edit_settings(hwnd, |st| {
                st.mic_mode = MIC_MODES[i.min(MIC_MODES.len() - 1)];
            }),
            Hit::SetMicDevPrev => cycle_mic_device(hwnd, -1),
            Hit::SetMicDevNext => cycle_mic_device(hwnd, 1),
            Hit::SetExcludeAdd => open_app_picker(hwnd, ListTarget::Exclude),
            Hit::SetExcludeRemove(idx) => edit_settings(hwnd, |st| {
                if idx < st.audio_exclude.len() {
                    st.audio_exclude.remove(idx);
                }
            }),
            // Games
            Hit::SetAutoDetect => {
                edit_settings(hwnd, |st| st.auto_detect_games = !st.auto_detect_games)
            }
            Hit::SetAllowAdd => open_app_picker(hwnd, ListTarget::Allow),
            Hit::SetAllowRemove(idx) => edit_settings(hwnd, |st| {
                if idx < st.allowlist.len() {
                    st.allowlist.remove(idx);
                }
            }),
            Hit::SetBlockAdd => open_app_picker(hwnd, ListTarget::Block),
            Hit::SetBlockRemove(idx) => edit_settings(hwnd, |st| {
                if idx < st.blocklist.len() {
                    st.blocklist.remove(idx);
                }
            }),
            // Picker
            Hit::PickerItem(idx) => edit_settings(hwnd, |st| {
                if let Some(picker) = st.picker.take() {
                    if let Some(app) = picker.apps.get(idx) {
                        let list = match picker.target {
                            ListTarget::Exclude => &mut st.audio_exclude,
                            ListTarget::Allow => &mut st.allowlist,
                            ListTarget::Block => &mut st.blocklist,
                        };
                        if !list.iter().any(|x| x.eq_ignore_ascii_case(app)) {
                            list.push(app.clone());
                        }
                    }
                }
            }),
            Hit::PickerBack => edit_settings(hwnd, |st| st.picker = None),
        }
    }
}

fn apply_filter(hwnd: HWND, idx: usize) {
    let height = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        if idx >= p.filters.len() {
            return None;
        }
        p.active_filter = idx;
        p.top = 0;
        p.hover = None;
        rebuild_filters_and_view(p);
        let h = panel_list_height(p);
        p.height = h;
        Some(h)
    });
    if let Some(h) = height {
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                LIST_W,
                h,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            let _ = InvalidateRect(Some(hwnd), None, true);
        }
    }
}

fn scroll_rows(delta: isize) {
    let hwnd = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        if let Some(st) = p.settings.as_mut() {
            if let Some(picker) = st.picker.as_mut() {
                if picker.apps.len() > MAX_PICKER_ROWS {
                    let max = picker.apps.len().saturating_sub(MAX_PICKER_ROWS);
                    picker.top = if delta < 0 {
                        picker.top.saturating_sub(delta.unsigned_abs())
                    } else {
                        (picker.top + delta as usize).min(max)
                    };
                    return Some(p.hwnd);
                }
            }
            return None;
        }
        if p.player.is_some() {
            return None;
        }
        if p.filtered.len() <= MAX_ROWS {
            return None;
        }
        let max = max_top(p.filtered.len());
        let new_top = if delta < 0 {
            p.top.saturating_sub(delta.unsigned_abs())
        } else {
            (p.top + delta as usize).min(max)
        };
        if new_top == p.top {
            return None;
        }
        p.top = new_top;
        p.hover = None;
        Some(p.hwnd)
    });
    if let Some(hwnd) = hwnd {
        invalidate_panel(hwnd);
    }
}

fn player_path() -> Option<PathBuf> {
    PANEL.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|p| p.player.as_ref())
            .map(|pl| pl.path.clone())
    })
}

fn stop_player() {
    PLAYER_OPEN.store(false, Ordering::SeqCst);
    let player = PANEL.with(|slot| slot.borrow_mut().as_mut().and_then(|p| p.player.take()));
    if let Some(pl) = player {
        unsafe {
            release_player(pl);
        }
    }
}

unsafe fn release_player(pl: Player) {
    unsafe {
        let _ = pl.media.Stop();
        let _ = pl.media.ClearMediaItem();
        let _ = pl.media.Shutdown();
        if IsWindow(Some(pl.overlay)).as_bool() {
            let _ = DestroyWindow(pl.overlay);
        }
        if IsWindow(Some(pl.surface)).as_bool() {
            let _ = DestroyWindow(pl.surface);
        }
    }
}

unsafe fn open_player(parent: HWND, row: Row, index: usize, fullscreen: bool) {
    unsafe {
        stop_player();
        match start_player(parent, &row, index) {
            Some(mut player) => {
                player.fullscreen = fullscreen;
                PANEL.with(|slot| {
                    if let Some(p) = slot.borrow_mut().as_mut() {
                        p.player = Some(player);
                        p.settings = None;
                        p.hover = None;
                        p.seeking = false;
                        p.vol_dragging = false;
                    }
                });
                PLAYER_OPEN.store(true, Ordering::SeqCst);
                layout_player_window(parent, fullscreen);
            }
            None => {
                tracing::warn!(
                    path = %row.path.display(),
                    "in-menu player failed; opening the clip with the default app"
                );
                shell_open(&row.path);
            }
        }
    }
}

unsafe fn start_player(parent: HWND, row: &Row, index: usize) -> Option<Player> {
    unsafe {
        let hinstance = GetModuleHandleW(None).ok()?;
        let class = wide(VIDEO_CLASS);
        VIDEO_CLASS_ONCE.call_once(|| {
            let _ = register_class(
                pcwstr(&class),
                Some(video_proc),
                hinstance,
                COLOR_WINDOW.0,
            );
        });
        let surface = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            pcwstr(&class),
            w!(""),
            WS_CHILD,
            0,
            0,
            VIDEO_W,
            VIDEO_H,
            Some(parent),
            None,
            Some(hinstance.into()),
            None,
        )
        .ok()?;
        let overlay_class = wide(OVERLAY_CLASS);
        OVERLAY_CLASS_ONCE.call_once(|| {
            // -1 gives a NULL background brush so GDI never paints over an
            // UpdateLayeredWindow popup.
            let _ = register_class(
                pcwstr(&overlay_class),
                Some(overlay_proc),
                hinstance,
                -1,
            );
        });
        let overlay = match CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            pcwstr(&overlay_class),
            w!(""),
            WS_POPUP,
            0,
            0,
            1,
            1,
            Some(parent),
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(error = %e, "cannot create the player control overlay");
                let _ = DestroyWindow(surface);
                return None;
            }
        };
        let fail_windows = |s: HWND, o: HWND| {
            let _ = DestroyWindow(o);
            let _ = DestroyWindow(s);
        };
        let mut media: Option<IMFPMediaPlayer> = None;
        if let Err(e) = MFPCreateMediaPlayer(
            PCWSTR::null(),
            false,
            MFP_OPTION_NONE,
            None::<&IMFPMediaPlayerCallback>,
            Some(surface),
            Some(&mut media),
        ) {
            tracing::warn!(error = %e, "MFPCreateMediaPlayer failed");
            fail_windows(surface, overlay);
            return None;
        }
        let Some(media) = media else {
            fail_windows(surface, overlay);
            return None;
        };
        let mut item: Option<IMFPMediaItem> = None;
        let url = wide(&row.path.to_string_lossy());
        let created = media
            .CreateMediaItemFromURL(pcwstr(&url), true, 0, Some(&mut item))
            .map_err(|e| format!("{e}"))
            .and_then(|()| item.ok_or_else(|| "no media item".to_string()));
        let item = match created {
            Ok(item) => item,
            Err(e) => {
                tracing::warn!(error = %e, path = %row.path.display(), "cannot open clip in the menu player");
                let _ = media.Shutdown();
                fail_windows(surface, overlay);
                return None;
            }
        };
        if let Err(e) = media.SetMediaItem(&item) {
            tracing::warn!(error = %e, "SetMediaItem failed");
            let _ = media.Shutdown();
            fail_windows(surface, overlay);
            return None;
        }
        if let Err(e) = media.Play() {
            tracing::warn!(error = %e, "Play failed");
            let _ = media.Shutdown();
            fail_windows(surface, overlay);
            return None;
        }
        let playing = matches!(media.GetState(), Ok(s) if s == MFP_MEDIAPLAYER_STATE_PLAYING);
        Some(Player {
            path: row.path.clone(),
            title: row.title.clone(),
            meta: row.meta.clone(),
            index,
            fullscreen: false,
            surface,
            overlay,
            media,
            playing,
            muted: false,
            volume: 1.0,
            pos: 0,
            dur: 0,
            overlay_visible: true,
            last_activity: Instant::now(),
            last_bucket: i64::MIN,
            seek_hover_x: None,
            trim_in: None,
            trim_out: None,
        })
    }
}

fn layout_player_window(hwnd: HWND, fullscreen: bool) {
    unsafe {
        if fullscreen {
            if let Some(mon) = monitor_rect(hwnd) {
                let mw = mon.right - mon.left;
                let mh = mon.bottom - mon.top;
                PANEL.with(|slot| {
                    if let Some(p) = slot.borrow_mut().as_mut() {
                        p.w = mw;
                        p.height = mh;
                        p.hover = None;
                    }
                });
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    mon.left,
                    mon.top,
                    mw,
                    mh,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        } else {
            PANEL.with(|slot| {
                if let Some(p) = slot.borrow_mut().as_mut() {
                    p.w = PLAYER_W;
                    p.height = PLAYER_H;
                    p.hover = None;
                }
            });
            let (x, y) = panel_position(PLAYER_W, PLAYER_H);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                PLAYER_W,
                PLAYER_H,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
        let parts = PANEL.with(|slot| {
            let mut guard = slot.borrow_mut();
            let p = guard.as_mut()?;
            let pl = p.player.as_mut()?;
            let lay = player_layout(p.w, p.height, pl.fullscreen);
            let band = overlay_band(lay.video, pl.fullscreen);
            pl.overlay_visible = true;
            pl.last_activity = Instant::now();
            p.hover = None;
            Some((pl.surface, pl.overlay, pl.media.clone(), lay.video, band))
        });
        if let Some((surface, overlay, media, v, band)) = parts {
            let _ = SetWindowPos(
                surface,
                None,
                v.left,
                v.top,
                v.right - v.left,
                v.bottom - v.top,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            // Tell MFPlay/EVR to resize its video backbuffer to the new window
            // size so fullscreen renders at native resolution instead of
            // stretching the initial 640x360 buffer.
            let _ = media.UpdateVideo();
            let mut rc = RECT::default();
            let _ = GetWindowRect(hwnd, &mut rc);
            let _ = SetWindowPos(
                overlay,
                Some(HWND_TOPMOST),
                rc.left + band.left,
                rc.top + band.top,
                band.right - band.left,
                band.bottom - band.top,
                SWP_NOACTIVATE,
            );
            // Commit the layered bitmap before showing the popup so Windows
            // never sends a GDI BeginPaint that breaks UpdateLayeredWindow.
            paint_overlay();
            let _ = ShowWindow(overlay, SW_SHOWNOACTIVATE);
        }
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
}

fn toggle_fullscreen() {
    let state = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        let pl = p.player.as_mut()?;
        pl.fullscreen = !pl.fullscreen;
        Some((p.hwnd, pl.fullscreen))
    });
    if let Some((hwnd, fullscreen)) = state {
        layout_player_window(hwnd, fullscreen);
    }
}

fn set_trim_point(hwnd: HWND, is_in: bool) {
    let changed = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        let pl = p.player.as_mut()?;
        if is_in {
            pl.trim_in = Some(pl.pos.max(0));
            if pl.trim_out.is_some_and(|o| o <= pl.pos) {
                pl.trim_out = None;
            }
        } else {
            pl.trim_out = Some(pl.pos.max(0));
            if pl.trim_in.is_some_and(|i| i >= pl.pos) {
                pl.trim_in = None;
            }
        }
        Some(())
    });
    if changed.is_some() {
        paint_overlay();
        invalidate_panel(hwnd);
    }
}

fn next_trimmed_path(src: &Path) -> PathBuf {
    let parent = src.parent().unwrap_or_else(|| Path::new("."));
    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let first = parent.join(format!("{stem}_trim.mp4"));
    if !first.exists() {
        return first;
    }
    let mut n = 2usize;
    loop {
        let cand = parent.join(format!("{stem}_trim_{n}.mp4"));
        if !cand.exists() {
            return cand;
        }
        n += 1;
    }
}

fn save_trimmed_clip(hwnd: HWND) {
    let req = PANEL.with(|slot| {
        let guard = slot.borrow();
        let p = guard.as_ref()?;
        let pl = p.player.as_ref()?;
        let a = pl.trim_in?;
        let b = pl.trim_out?;
        if b <= a {
            return None;
        }
        Some((
            pl.path.clone(),
            (a / 10_000).max(0) as u64,
            (b / 10_000).max(0) as u64,
        ))
    });
    let Some((src, start_ms, end_ms)) = req else {
        crate::overlay::show_toast(
            crate::NoticeKind::Info,
            "Set trim points first",
            "Seek to start -> In, seek to end -> Out, then click Trim.",
        );
        return;
    };
    let dst = next_trimmed_path(&src);
    match ringclip_muxer::trim_mp4(&src, &dst, start_ms, end_ms) {
        Ok(summary) => {
            let name = dst
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("trimmed.mp4");
            let secs = summary.mux.movie_duration_ms as f64 / 1000.0;
            crate::overlay::show_toast(
                crate::NoticeKind::Info,
                "Clip trimmed",
                &format!("Saved {name} ({secs:.1} s)"),
            );
            PANEL.with(|slot| {
                if let Some(p) = slot.borrow_mut().as_mut() {
                    if let Some(pl) = p.player.as_mut() {
                        pl.trim_in = None;
                        pl.trim_out = None;
                    }
                    p.all_rows = rows_from_dir(&p.dir);
                    rebuild_filters_and_view(p);
                }
            });
            paint_overlay();
            invalidate_panel(hwnd);
        }
        Err(e) => {
            tracing::warn!(src = %src.display(), error = %e, "clip trim failed");
            crate::overlay::show_toast(
                crate::NoticeKind::Error,
                "Trim failed",
                &e.to_string(),
            );
        }
    }
}

fn sanitize_clip_stem(input: &str) -> String {
    let trimmed = input
        .trim()
        .trim_end_matches(['.', ' ']);
    let stem = trimmed
        .strip_suffix(".mp4")
        .or_else(|| trimmed.strip_suffix(".MP4"))
        .unwrap_or(trimmed);
    stem.chars()
        .filter(|c| !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
        .collect::<String>()
        .trim()
        .to_string()
}

const RENAME_CLASS: &str = "RingClipRenameDialog";
const IDC_RENAME_EDIT: i32 = 401;
const IDC_RENAME_OK: i32 = 402;
const IDC_RENAME_CANCEL: i32 = 403;

static RENAME_DONE: AtomicBool = AtomicBool::new(false);
static RENAME_VALUE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

unsafe extern "system" fn rename_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                brand::plate(dc, rc, brand::DEEP_INK, Some(brand::GRAPHITE), 0);
                brand::fill_rect(dc, RECT { left: 0, top: 0, right: rc.right, bottom: 3 }, brand::VERMILION);
                let f_title = brand::font(Face::DisplayBold, 18);
                brand::draw_text(
                    dc,
                    "RENAME CLIP",
                    RECT { left: 16, top: 12, right: rc.right - 16, bottom: 34 },
                    brand::hgdi(f_title),
                    brand::CHALK,
                    LINE | DT_LEFT.0,
                    1,
                );
                let _ = DeleteObject(brand::hgdi(f_title));
                brand::frame(dc, RECT { left: 16, top: 44, right: rc.right - 16, bottom: 72 }, brand::GRAPHITE, 1);
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                if id == IDC_RENAME_OK {
                    if let Ok(edit) = GetDlgItem(Some(hwnd), IDC_RENAME_EDIT) {
                        let len = GetWindowTextLengthW(edit).max(0) as usize;
                        let mut buf = vec![0u16; len + 1];
                        let n = GetWindowTextW(edit, &mut buf).max(0) as usize;
                        let text = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
                        if let Ok(mut slot) = RENAME_VALUE.lock() {
                            *slot = Some(text);
                        }
                    }
                    let _ = DestroyWindow(hwnd);
                } else if id == IDC_RENAME_CANCEL {
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                RENAME_DONE.store(true, Ordering::Relaxed);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

unsafe fn rename_clip_modal(owner: HWND, path: &Path) -> Option<PathBuf> {
    let old_stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_string();
    let Ok(hinstance) = (unsafe { GetModuleHandleW(None) }) else {
        return None;
    };
    let cls = wide(RENAME_CLASS);
    static REG: Once = Once::new();
    REG.call_once(|| {
        let _ = register_class(pcwstr(&cls), Some(rename_proc), hinstance, -1);
    });
    if let Ok(mut slot) = RENAME_VALUE.lock() {
        *slot = None;
    }
    RENAME_DONE.store(false, Ordering::Relaxed);
    DIALOG_OPEN.store(true, Ordering::SeqCst);
    let dw = 360;
    let dh = 124;
    let mut orc = RECT::default();
    let (dx, dy) = if unsafe { GetWindowRect(owner, &mut orc).is_ok() } {
        (
            orc.left + ((orc.right - orc.left) - dw) / 2,
            orc.top + ((orc.bottom - orc.top) - dh) / 2,
        )
    } else {
        (200, 200)
    };
    let Ok(dlg) = (unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            pcwstr(&cls),
            w!("Rename clip"),
            WS_POPUP | WS_VISIBLE,
            dx,
            dy,
            dw,
            dh,
            Some(owner),
            None,
            Some(hinstance.into()),
            None,
        )
    }) else {
        DIALOG_OPEN.store(false, Ordering::SeqCst);
        return None;
    };
    unsafe {
        let edit_txt = wide(&old_stem);
        let _ = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            pcwstr(&edit_txt),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | ES_AUTOHSCROLL as u32),
            17,
            45,
            dw - 34,
            26,
            Some(dlg),
            Some(HMENU(IDC_RENAME_EDIT as usize as *mut _)),
            Some(hinstance.into()),
            None,
        );
        let _ = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            w!("Save"),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | BS_DEFPUSHBUTTON as u32),
            dw - 172,
            82,
            76,
            28,
            Some(dlg),
            Some(HMENU(IDC_RENAME_OK as usize as *mut _)),
            Some(hinstance.into()),
            None,
        );
        let _ = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("BUTTON"),
            w!("Cancel"),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0),
            dw - 90,
            82,
            74,
            28,
            Some(dlg),
            Some(HMENU(IDC_RENAME_CANCEL as usize as *mut _)),
            Some(hinstance.into()),
            None,
        );
        let _ = SetForegroundWindow(dlg);
        let mut msg = MSG::default();
        while !RENAME_DONE.load(Ordering::Relaxed) {
            let r = GetMessageW(&mut msg, None, 0, 0);
            if !r.as_bool() {
                PostQuitMessage(msg.wParam.0 as i32);
                break;
            }
            if msg.message == WM_KEYDOWN && msg.wParam.0 == 0x0D {
                let _ = PostMessageW(Some(dlg), WM_COMMAND, WPARAM(IDC_RENAME_OK as usize), LPARAM(0));
                continue;
            }
            if msg.message == WM_KEYDOWN && msg.wParam.0 == 0x1B {
                let _ = DestroyWindow(dlg);
                continue;
            }
            let _ = TranslateMessage(&msg);
            let _ = DispatchMessageW(&msg);
        }
    }
    DIALOG_OPEN.store(false, Ordering::SeqCst);
    let new_raw = RENAME_VALUE.lock().ok().and_then(|mut s| s.take());
    let new_raw = new_raw?;
    let clean = sanitize_clip_stem(&new_raw);
    if clean.is_empty() || clean == old_stem {
        return None;
    }
    let target = path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{clean}.mp4"));
    if target.exists() {
        crate::overlay::show_toast(
            crate::NoticeKind::Warning,
            "Cannot rename",
            "A clip with that name already exists.",
        );
        return None;
    }
    match std::fs::rename(path, &target) {
        Ok(()) => {
            crate::thumbs::evict(path);
            crate::overlay::show_toast(
                crate::NoticeKind::Info,
                "Clip renamed",
                &format!("{clean}.mp4"),
            );
            Some(target)
        }
        Err(e) => {
            tracing::warn!(error = %e, "cannot rename clip");
            crate::overlay::show_toast(
                crate::NoticeKind::Error,
                "Rename failed",
                &e.to_string(),
            );
            None
        }
    }
}

fn rename_current_clip(hwnd: HWND) {
    let saved = PANEL.with(|slot| {
        let guard = slot.borrow();
        let p = guard.as_ref()?;
        let pl = p.player.as_ref()?;
        let real = *p.filtered.get(pl.index)?;
        let row = p.all_rows.get(real)?.clone();
        Some((row, pl.index, pl.fullscreen, pl.pos, pl.dur))
    });
    let Some((old_row, index, fullscreen, saved_pos, saved_dur)) = saved else {
        return;
    };
    // Release MFPlay's file handle before renaming on Windows.
    stop_player();
    let renamed = unsafe { rename_clip_modal(hwnd, &old_row.path) };
    rescan();
    let target_path = renamed.as_deref().unwrap_or(&old_row.path);
    let reopen = PANEL.with(|slot| {
        let guard = slot.borrow();
        let p = guard.as_ref()?;
        let fidx = p
            .filtered
            .iter()
            .position(|&ri| p.all_rows.get(ri).is_some_and(|r| r.path == target_path))
            .unwrap_or_else(|| index.min(p.filtered.len().saturating_sub(1)));
        let real = *p.filtered.get(fidx)?;
        Some((p.all_rows.get(real)?.clone(), fidx))
    });
    if let Some((row, fidx)) = reopen {
        unsafe {
            open_player(hwnd, row, fidx, fullscreen);
            if saved_dur > 0 && saved_pos > 0 {
                if let Some(media) = player_media() {
                    seek_media(&media, saved_pos as f32 / saved_dur as f32);
                }
            }
        }
    }
}

fn seek_relative(delta_100ns: i64) {
    let Some(media) = player_media() else {
        return;
    };
    let (pos, dur) = unsafe { player_times(&media) };
    if dur <= 0 {
        return;
    }
    let target = (pos + delta_100ns).clamp(0, dur);
    unsafe {
        let mut pv: PROPVARIANT = std::mem::zeroed();
        {
            let inner = &mut *pv.Anonymous.Anonymous;
            inner.vt = VT_I8;
            inner.Anonymous.hVal = target;
        }
        let guid = GUID::from_u128(0);
        let _ = media.SetPosition(&guid, &pv);
    }
    note_activity();
    let hwnd = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        let pl = p.player.as_mut()?;
        pl.pos = target;
        Some(p.hwnd)
    });
    if let Some(hwnd) = hwnd {
        paint_overlay();
        invalidate_panel(hwnd);
    }
}

fn dispatch_player_key(hwnd: HWND, vk: u32) {
    match vk {
        0x20 => toggle_playback(),          // Space
        0x25 => seek_relative(-50_000_000), // Left  (-5s)
        0x27 => seek_relative(50_000_000),  // Right (+5s)
        0x26 => adjust_volume(0.05),        // Up    (+5%)
        0x28 => adjust_volume(-0.05),       // Down  (-5%)
        0x4D => toggle_mute(),              // M
        0x46 => toggle_fullscreen(),        // F
        0x49 => set_trim_point(hwnd, true), // I
        0x4F => set_trim_point(hwnd, false),// O
        0xDB => switch_clip(-1),            // [
        0xDD => switch_clip(1),             // ]
        _ => {}
    }
}

fn switch_clip(step: isize) {
    let info = PANEL.with(|slot| {
        let guard = slot.borrow();
        let p = guard.as_ref()?;
        let pl = p.player.as_ref()?;
        if p.filtered.is_empty() {
            return None;
        }
        let len = p.filtered.len() as isize;
        let target = (pl.index as isize + step).rem_euclid(len) as usize;
        let real = *p.filtered.get(target)?;
        Some((p.hwnd, p.all_rows.get(real)?.clone(), target, pl.fullscreen))
    });
    if let Some((hwnd, row, index, fullscreen)) = info {
        unsafe {
            open_player(hwnd, row, index, fullscreen);
        }
    }
}

fn delete_current_clip(hwnd: HWND) {
    let next = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        let pl = p.player.as_ref()?;
        let del_path = pl.path.clone();
        let cur_idx = pl.index;
        let fullscreen = pl.fullscreen;
        Some((del_path, cur_idx, fullscreen))
    });
    let Some((del_path, cur_idx, fullscreen)) = next else {
        return;
    };
    stop_player();
    crate::thumbs::evict(&del_path);
    if let Err(e) = std::fs::remove_file(&del_path) {
        tracing::warn!(path = %del_path.display(), error = %e, "cannot delete clip");
    }
    let replacement = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        p.all_rows = rows_from_dir(&p.dir);
        rebuild_filters_and_view(p);
        if p.filtered.is_empty() {
            return None;
        }
        let target = cur_idx.min(p.filtered.len() - 1);
        let real = *p.filtered.get(target)?;
        Some((p.all_rows.get(real)?.clone(), target))
    });
    match replacement {
        Some((row, idx)) => unsafe { open_player(hwnd, row, idx, fullscreen) },
        None => reset_to_list_window(hwnd, false),
    }
}

fn player_media() -> Option<IMFPMediaPlayer> {
    PANEL.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|p| p.player.as_ref().map(|pl| pl.media.clone()))
    })
}

unsafe fn player_times(media: &IMFPMediaPlayer) -> (i64, i64) {
    unsafe {
        let guid = GUID::from_u128(0);
        let read = |res: windows::core::Result<PROPVARIANT>| {
            res.ok()
                .and_then(|pv| PropVariantToInt64(&pv).ok())
                .unwrap_or(0)
        };
        let pos = read(media.GetPosition(&guid)).max(0);
        let dur = read(media.GetDuration(&guid)).max(0);
        (pos, dur)
    }
}

unsafe fn seek_media(media: &IMFPMediaPlayer, frac: f32) {
    unsafe {
        let (_, dur) = player_times(media);
        if dur <= 0 {
            return;
        }
        let target = (dur as f64 * frac.clamp(0.0, 1.0) as f64).round() as i64;
        let mut pv: PROPVARIANT = std::mem::zeroed();
        {
            let inner = &mut *pv.Anonymous.Anonymous;
            inner.vt = VT_I8;
            inner.Anonymous.hVal = target;
        }
        let guid = GUID::from_u128(0);
        let _ = media.SetPosition(&guid, &pv);
    }
}

fn seek_at_x(x: i32) {
    let target = PANEL.with(|slot| {
        let guard = slot.borrow();
        let p = guard.as_ref()?;
        let pl = p.player.as_ref()?;
        let video = player_layout(p.w, p.height, pl.fullscreen).video;
        let ov = overlay_layout(video, pl.fullscreen);
        let span = (ov.seek.right - ov.seek.left).max(1);
        let frac = (x - ov.seek.left) as f32 / span as f32;
        Some((pl.media.clone(), frac))
    });
    let Some((media, frac)) = target else {
        return;
    };
    unsafe {
        seek_media(&media, frac);
    }
    let hwnd = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        let pl = p.player.as_mut()?;
        pl.last_bucket = i64::MIN;
        pl.seek_hover_x = Some(x);
        pl.last_activity = Instant::now();
        Some(p.hwnd)
    });
    if let Some(hwnd) = hwnd {
        invalidate_panel(hwnd);
    }
}

fn set_volume_at_x(x: i32) {
    let target = PANEL.with(|slot| {
        let guard = slot.borrow();
        let p = guard.as_ref()?;
        let pl = p.player.as_ref()?;
        let video = player_layout(p.w, p.height, pl.fullscreen).video;
        let ov = overlay_layout(video, pl.fullscreen);
        let span = (ov.vol_bar.right - ov.vol_bar.left).max(1);
        let vol = ((x - ov.vol_bar.left) as f32 / span as f32).clamp(0.0, 1.0);
        Some((pl.media.clone(), vol))
    });
    let Some((media, vol)) = target else {
        return;
    };
    unsafe {
        let _ = media.SetVolume(vol);
        let _ = media.SetMute(vol <= 0.001);
    }
    let hwnd = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        let pl = p.player.as_mut()?;
        pl.volume = vol;
        pl.muted = vol <= 0.001;
        pl.last_activity = Instant::now();
        Some(p.hwnd)
    });
    if let Some(hwnd) = hwnd {
        invalidate_panel(hwnd);
    }
}

fn adjust_volume(delta: f32) {
    let Some(media) = player_media() else {
        return;
    };
    let volume = unsafe { media.GetVolume() }.unwrap_or(1.0);
    let next = (volume + delta).clamp(0.0, 1.0);
    unsafe {
        let _ = media.SetVolume(next);
        if next > 0.001 {
            let _ = media.SetMute(false);
        }
    }
    let hwnd = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        let pl = p.player.as_mut()?;
        pl.volume = next;
        pl.muted = next <= 0.001;
        pl.last_activity = Instant::now();
        Some(p.hwnd)
    });
    if let Some(hwnd) = hwnd {
        invalidate_panel(hwnd);
    }
}

fn toggle_playback() {
    let Some(media) = player_media() else {
        return;
    };
    let playing = matches!(
        unsafe { media.GetState() },
        Ok(s) if s == MFP_MEDIAPLAYER_STATE_PLAYING
    );
    unsafe {
        if playing {
            let _ = media.Pause();
        } else {
            let _ = media.Play();
        }
    }
    let now_playing = matches!(
        unsafe { media.GetState() },
        Ok(s) if s == MFP_MEDIAPLAYER_STATE_PLAYING
    );
    let hwnd = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        let pl = p.player.as_mut()?;
        pl.playing = now_playing;
        pl.last_activity = Instant::now();
        let show = if pl.overlay_visible {
            None
        } else {
            pl.overlay_visible = true;
            Some(pl.overlay)
        };
        Some((p.hwnd, show))
    });
    if let Some((hwnd, show)) = hwnd {
        unsafe {
            if let Some(overlay) = show {
                let _ = ShowWindow(overlay, SW_SHOWNOACTIVATE);
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

fn toggle_mute() {
    let Some(media) = player_media() else {
        return;
    };
    let muted = unsafe { media.GetMute() }
        .map(|b| b.as_bool())
        .unwrap_or(false);
    let _ = unsafe { media.SetMute(!muted) };
    let hwnd = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        let pl = p.player.as_mut()?;
        pl.muted = !muted;
        pl.last_activity = Instant::now();
        Some(p.hwnd)
    });
    if let Some(hwnd) = hwnd {
        invalidate_panel(hwnd);
    }
}

unsafe fn poll_player() {
    let Some(media) = player_media() else {
        return;
    };
    let playing = matches!(
        unsafe { media.GetState() },
        Ok(s) if s == MFP_MEDIAPLAYER_STATE_PLAYING
    );
    let (pos, dur) = unsafe { player_times(&media) };
    let muted = unsafe { media.GetMute() }
        .map(|b| b.as_bool())
        .unwrap_or(false);
    let volume = unsafe { media.GetVolume() }.unwrap_or(1.0);
    let bucket = pos / 2_000_000;
    let hwnd = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        let pl = p.player.as_mut()?;
        let mut dirty =
            playing != pl.playing || muted != pl.muted || (volume - pl.volume).abs() > 0.005;
        pl.playing = playing;
        pl.pos = pos;
        pl.dur = dur;
        pl.muted = muted;
        pl.volume = volume;
        if bucket != pl.last_bucket {
            pl.last_bucket = bucket;
            dirty = true;
        }
        if dirty { Some(p.hwnd) } else { None }
    });
    if let Some(hwnd) = hwnd {
        invalidate_panel(hwnd);
    }
}

fn back_to_list() {
    stop_player();
    let hwnd = PANEL.with(|slot| slot.borrow().as_ref().map(|p| p.hwnd));
    if let Some(hwnd) = hwnd {
        reset_to_list_window(hwnd, true);
    }
}

fn reset_to_list_window(hwnd: HWND, rescan: bool) {
    CAPTURE_ACTIVE.store(false, Ordering::SeqCst);
    let height = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        if rescan {
            p.all_rows = rows_from_dir(&p.dir);
            rebuild_filters_and_view(p);
        }
        p.settings = None;
        p.seeking = false;
        p.vol_dragging = false;
        p.hover = None;
        p.w = LIST_W;
        let h = panel_list_height(p);
        p.height = h;
        Some(h)
    });
    if let Some(height) = height {
        let (x, y) = panel_position(LIST_W, height);
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                LIST_W,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = InvalidateRect(Some(hwnd), None, true);
        }
    }
}

fn rescan() {
    let info = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        p.all_rows = rows_from_dir(&p.dir);
        rebuild_filters_and_view(p);
        let h = panel_list_height(p);
        let resized = h != p.height;
        p.height = h;
        p.hover = None;
        Some((p.hwnd, h, resized))
    });
    if let Some((hwnd, height, resized)) = info {
        unsafe {
            if resized {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    LIST_W,
                    height,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            let _ = InvalidateRect(Some(hwnd), None, true);
        }
    }
}

// ---------------------------------------------------------------------------
// Full in-menu tabbed Settings (zero separate window)
// ---------------------------------------------------------------------------

unsafe fn enter_settings(hwnd: HWND) {
    unsafe {
        let Some(shared) = shared_from(hwnd) else {
            return;
        };
        let cfg = shared.config.clone();
        let mut mic_ids = vec![String::new()];
        let mut mic_names = vec!["Default microphone".to_string()];
        for (id, name) in list_microphones() {
            mic_ids.push(id);
            mic_names.push(name);
        }
        let state = SettingsState {
            tab: SettingsTab::General,
            save_hotkey: cfg.hotkey,
            record_hotkey: cfg.record_hotkey,
            menu_hotkey: cfg.menu_hotkey,
            buffer_secs: cfg.buffer_secs,
            capture_desktop: cfg.capture_desktop,
            subfolder_per_game: cfg.subfolder_per_game,
            autostart: autostart::is_enabled(),
            output_dir: cfg.output_dir,
            codec: cfg.codec,
            fps: cfg.fps,
            bitrate_kbps: cfg.bitrate_kbps,
            loopback_audio: cfg.loopback_audio,
            audio_mode: cfg.audio_mode,
            audio_exclude: cfg.audio_exclude,
            microphone: cfg.microphone,
            mic_mode: cfg.mic_mode,
            mic_device: cfg.microphone_device,
            mic_ids,
            mic_names,
            auto_detect_games: cfg.auto_detect_games,
            allowlist: cfg.allowlist,
            blocklist: cfg.blocklist,
            capture: None,
            picker: None,
            error: None,
        };
        CAPTURE_ACTIVE.store(false, Ordering::SeqCst);
        PANEL.with(|slot| {
            if let Some(p) = slot.borrow_mut().as_mut() {
                p.settings = Some(state);
                p.w = SET_W;
                p.height = SET_H;
                p.hover = None;
            }
        });
        let (x, y) = panel_position(SET_W, SET_H);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            SET_W,
            SET_H,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
}

fn edit_settings(hwnd: HWND, f: impl FnOnce(&mut SettingsState)) {
    PANEL.with(|slot| {
        if let Some(p) = slot.borrow_mut().as_mut() {
            if let Some(st) = p.settings.as_mut() {
                f(st);
                st.error = None;
            }
        }
    });
    invalidate_panel(hwnd);
}

fn cycle_mic_device(hwnd: HWND, step: isize) {
    edit_settings(hwnd, |st| {
        if st.mic_ids.is_empty() {
            return;
        }
        let cur = st
            .mic_ids
            .iter()
            .position(|id| id == &st.mic_device)
            .unwrap_or(0) as isize;
        let len = st.mic_ids.len() as isize;
        let next = (cur + step).rem_euclid(len) as usize;
        st.mic_device = st.mic_ids[next].clone();
    });
}

fn open_app_picker(hwnd: HWND, target: ListTarget) {
    let apps = settings::running_apps();
    edit_settings(hwnd, |st| {
        st.picker = Some(AppPickerState {
            target,
            apps,
            top: 0,
        });
    });
}

fn pick_output_folder(owner: HWND, current: Option<&str>) -> Option<String> {
    DIALOG_OPEN.store(true, Ordering::SeqCst);
    let result = unsafe {
        let dialog: Option<IFileOpenDialog> =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok();
        let Some(dialog) = dialog else {
            DIALOG_OPEN.store(false, Ordering::SeqCst);
            return None;
        };
        if let Ok(mut opts) = dialog.GetOptions() {
            opts |= FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM;
            let _ = dialog.SetOptions(opts);
        }
        let _ = dialog.SetTitle(w!("Choose clips folder"));
        let _ = current;
        if dialog.Show(Some(owner)).is_ok() {
            if let Ok(item) = dialog.GetResult() {
                if let Ok(pwstr) = item.GetDisplayName(SIGDN_FILESYSPATH) {
                    let s = pwstr.to_string().ok();
                    CoTaskMemFree(Some(pwstr.0 as *const _));
                    s
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        }
    };
    DIALOG_OPEN.store(false, Ordering::SeqCst);
    result
}

fn begin_capture(field: HotkeyField) {
    if let Ok(mut slot) = CAPTURE_OUTCOME.lock() {
        *slot = None;
    }
    CAPTURE_ACTIVE.store(true, Ordering::SeqCst);
    let hwnd = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        let st = p.settings.as_mut()?;
        st.capture = Some(field);
        st.error = None;
        Some(p.hwnd)
    });
    if let Some(hwnd) = hwnd {
        invalidate_panel(hwnd);
    }
}

fn settings_error(hwnd: HWND, message: String) {
    let target = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        let st = p.settings.as_mut()?;
        st.error = Some(message);
        Some(p.hwnd)
    });
    invalidate_panel(target.unwrap_or(hwnd));
}

unsafe fn save_inline_settings(hwnd: HWND) {
    unsafe {
        let snapshot = PANEL.with(|slot| {
            let guard = slot.borrow();
            let p = guard.as_ref()?;
            let st = p.settings.as_ref()?;
            Some((
                st.save_hotkey.clone(),
                st.record_hotkey.clone(),
                st.menu_hotkey.clone(),
                st.buffer_secs,
                st.capture_desktop,
                st.subfolder_per_game,
                st.autostart,
                st.output_dir.clone(),
                st.codec,
                st.fps,
                st.bitrate_kbps,
                st.loopback_audio,
                st.audio_mode,
                st.audio_exclude.clone(),
                st.microphone,
                st.mic_mode,
                st.mic_device.clone(),
                st.auto_detect_games,
                st.allowlist.clone(),
                st.blocklist.clone(),
            ))
        });
        let Some((
            save_text,
            record_text,
            menu_text,
            buffer_secs,
            capture_desktop,
            subfolder_per_game,
            want_autostart,
            output_dir,
            codec,
            fps,
            bitrate_kbps,
            loopback_audio,
            audio_mode,
            audio_exclude,
            microphone,
            mic_mode,
            mic_device,
            auto_detect_games,
            allowlist,
            blocklist,
        )) = snapshot
        else {
            return;
        };
        let Some(save) = parse_hotkey(save_text.trim()) else {
            settings_error(hwnd, format!("\"{save_text}\" is not a valid save hotkey."));
            return;
        };
        let Some(record) = parse_hotkey(record_text.trim()) else {
            settings_error(
                hwnd,
                format!("\"{record_text}\" is not a valid record hotkey."),
            );
            return;
        };
        let Some(menu) = parse_hotkey(menu_text.trim()) else {
            settings_error(hwnd, format!("\"{menu_text}\" is not a valid menu hotkey."));
            return;
        };
        if record == save || menu == save || menu == record {
            settings_error(hwnd, "Each hotkey must use a different combination.".into());
            return;
        }
        let Some(shared) = shared_from(hwnd) else {
            return;
        };
        let mut cfg = shared.config.clone();
        cfg.hotkey = save.label();
        cfg.record_hotkey = record.label();
        cfg.menu_hotkey = menu.label();
        cfg.buffer_secs = buffer_secs;
        cfg.capture_desktop = capture_desktop;
        cfg.subfolder_per_game = subfolder_per_game;
        cfg.output_dir = output_dir;
        cfg.codec = codec;
        cfg.fps = fps;
        cfg.bitrate_kbps = bitrate_kbps;
        cfg.loopback_audio = loopback_audio;
        cfg.audio_mode = audio_mode;
        cfg.audio_exclude = audio_exclude;
        cfg.microphone = microphone;
        cfg.mic_mode = mic_mode;
        cfg.microphone_device = mic_device;
        cfg.auto_detect_games = auto_detect_games;
        cfg.allowlist = allowlist;
        cfg.blocklist = blocklist;
        cfg.normalize();

        match (shared.callbacks.on_save_settings)(cfg.clone()) {
            Ok(()) => {
                shared.config = cfg.clone();
                if let Err(e) = autostart::set_enabled(want_autostart) {
                    tracing::warn!(error = %e, "cannot update start-with-Windows setting");
                }
                if let Err(msg) = shared.apply_hotkey() {
                    tracing::warn!("{msg}");
                    shared
                        .notifier()
                        .notify(NoticeKind::Warning, "ringclip", &msg);
                }
                let new_dir = cfg.output_path();
                PANEL.with(|slot| {
                    if let Some(p) = slot.borrow_mut().as_mut() {
                        p.dir = new_dir;
                        p.hotkey = cfg.hotkey.clone();
                        p.menu_hotkey = cfg.menu_hotkey.clone();
                    }
                });
                reset_to_list_window(hwnd, true);
            }
            Err(msg) => settings_error(hwnd, format!("Cannot save: {msg}")),
        }
    }
}

fn invalidate_panel(hwnd: HWND) {
    unsafe {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

fn shell_open(path: &Path) {
    let target = wide(&path.to_string_lossy());
    unsafe {
        let res = ShellExecuteW(
            None,
            w!("open"),
            pcwstr(&target),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        if res.0 as isize <= 32 {
            tracing::warn!(path = %path.display(), "cannot open clip file");
        }
    }
}

fn reveal_in_explorer(path: &Path) {
    let exe = wide("explorer.exe");
    let params = wide(&format!("/select,\"{}\"", path.display()));
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            pcwstr(&exe),
            pcwstr(&params),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

unsafe fn cleanup() {
    CAPTURE_ACTIVE.store(false, Ordering::SeqCst);
    DIALOG_OPEN.store(false, Ordering::SeqCst);
    let panel = PANEL.with(|slot| slot.borrow_mut().take());
    if let Some(p) = panel {
        if let Some(pl) = p.player {
            unsafe {
                release_player(pl);
            }
        }
        unsafe {
            p.fonts.delete();
        }
    }
    PANEL_HWND.store(0, Ordering::SeqCst);
    unsafe {
        let _ = K32EmptyWorkingSet(GetCurrentProcess());
    }
}

// ---------------------------------------------------------------------------
// Painting & vector icons
// ---------------------------------------------------------------------------

const LINE: u32 = DT_SINGLELINE.0 | DT_VCENTER.0 | DT_NOPREFIX.0;

#[derive(Clone, Copy)]
enum ButtonKind {
    Primary,
    Secondary,
    Active,
    Ghost,
    Danger,
}

unsafe fn draw_button(
    dc: HDC,
    rect: RECT,
    label: &str,
    font: isize,
    hovered: bool,
    kind: ButtonKind,
) {
    let (bg, border, fg) = match kind {
        ButtonKind::Primary => (
            if hovered {
                brand::VERMILION_DEEP
            } else {
                brand::VERMILION
            },
            None,
            brand::DEEP_INK,
        ),
        ButtonKind::Secondary => (
            if hovered {
                brand::CARBON_HOVER
            } else {
                brand::CARBON
            },
            Some(if hovered {
                brand::MUTED
            } else {
                brand::GRAPHITE
            }),
            brand::CHALK,
        ),
        ButtonKind::Active => (
            if hovered {
                brand::CARBON_HOVER
            } else {
                brand::CARBON
            },
            Some(brand::VERMILION),
            brand::CHALK,
        ),
        ButtonKind::Ghost => (
            if hovered {
                brand::CARBON_HOVER
            } else {
                brand::DEEP_INK
            },
            None,
            if hovered { brand::CHALK } else { brand::MUTED },
        ),
        ButtonKind::Danger => (
            if hovered {
                brand::VERMILION
            } else {
                brand::CARBON
            },
            Some(if hovered {
                brand::VERMILION
            } else {
                brand::GRAPHITE
            }),
            if hovered {
                brand::DEEP_INK
            } else {
                brand::CHALK
            },
        ),
    };
    unsafe {
        brand::plate(dc, rect, bg, border, RADIUS);
        brand::draw_text(
            dc,
            label,
            rect,
            brand::hgdi(font),
            fg,
            LINE | DT_CENTER.0,
            0,
        );
    }
}

unsafe fn draw_tri(dc: HDC, pts: [POINT; 3], color: u32) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(color));
        let old_b = SelectObject(dc, HGDIOBJ(brush.0));
        let old_p = SelectObject(dc, GetStockObject(NULL_PEN));
        let _ = Polygon(dc, &pts);
        SelectObject(dc, old_p);
        SelectObject(dc, old_b);
        let _ = DeleteObject(brush.into());
    }
}

unsafe fn draw_play_icon(dc: HDC, cx: i32, cy: i32, s: i32, color: u32) {
    let pts = [
        POINT {
            x: cx - s + 1,
            y: cy - s,
        },
        POINT {
            x: cx + s + 1,
            y: cy,
        },
        POINT {
            x: cx - s + 1,
            y: cy + s,
        },
    ];
    unsafe { draw_tri(dc, pts, color) };
}

unsafe fn draw_pause_icon(dc: HDC, cx: i32, cy: i32, s: i32, color: u32) {
    let bar_w = (s / 2).max(2);
    let gap = (s / 2).max(2);
    unsafe {
        brand::fill_rect(dc, RECT { left: cx - gap - bar_w, top: cy - s, right: cx - gap, bottom: cy + s }, color);
        brand::fill_rect(dc, RECT { left: cx + gap, top: cy - s, right: cx + gap + bar_w, bottom: cy + s }, color);
    }
}

unsafe fn draw_prev_icon(dc: HDC, cx: i32, cy: i32, s: i32, color: u32) {
    unsafe {
        brand::fill_rect(
            dc,
            RECT {
                left: cx - s,
                top: cy - s,
                right: cx - s + 2,
                bottom: cy + s,
            },
            color,
        );
        let pts = [
            POINT { x: cx + s, y: cy - s },
            POINT {
                x: cx - s + 3,
                y: cy,
            },
            POINT { x: cx + s, y: cy + s },
        ];
        draw_tri(dc, pts, color);
    }
}

unsafe fn draw_next_icon(dc: HDC, cx: i32, cy: i32, s: i32, color: u32) {
    unsafe {
        let pts = [
            POINT { x: cx - s, y: cy - s },
            POINT {
                x: cx + s - 3,
                y: cy,
            },
            POINT { x: cx - s, y: cy + s },
        ];
        draw_tri(dc, pts, color);
        brand::fill_rect(
            dc,
            RECT {
                left: cx + s - 2,
                top: cy - s,
                right: cx + s,
                bottom: cy + s,
            },
            color,
        );
    }
}

unsafe fn draw_speaker_icon(dc: HDC, cx: i32, cy: i32, s: i32, muted: bool, color: u32) {
    unsafe {
        // Speaker body.
        brand::fill_rect(
            dc,
            RECT {
                left: cx - s,
                top: cy - s / 2 + 1,
                right: cx - s / 3,
                bottom: cy + s / 2,
            },
            color,
        );
        let cone = [
            POINT {
                x: cx - s / 3,
                y: cy - s / 2 + 1,
            },
            POINT {
                x: cx + 2,
                y: cy - s + 1,
            },
            POINT {
                x: cx + 2,
                y: cy + s,
            },
        ];
        draw_tri(dc, cone, color);
        let cone2 = [
            POINT {
                x: cx - s / 3,
                y: cy + s / 2,
            },
            POINT {
                x: cx - s / 3,
                y: cy - s / 2 + 1,
            },
            POINT {
                x: cx + 2,
                y: cy + s,
            },
        ];
        draw_tri(dc, cone2, color);
        let pen = CreatePen(PS_SOLID, 2, COLORREF(color));
        let old = SelectObject(dc, HGDIOBJ(pen.0));
        if muted {
            let _ = MoveToEx(dc, cx + 5, cy - 3, None);
            let _ = LineTo(dc, cx + 10, cy + 3);
            let _ = MoveToEx(dc, cx + 10, cy - 3, None);
            let _ = LineTo(dc, cx + 5, cy + 3);
        } else {
            let _ = MoveToEx(dc, cx + 6, cy - 3, None);
            let _ = LineTo(dc, cx + 6, cy + 3);
            let _ = MoveToEx(dc, cx + 9, cy - 5, None);
            let _ = LineTo(dc, cx + 9, cy + 5);
        }
        SelectObject(dc, old);
        let _ = DeleteObject(pen.into());
    }
}

unsafe fn draw_fullscreen_icon(dc: HDC, cx: i32, cy: i32, s: i32, exit: bool, color: u32) {
    unsafe {
        let pen = CreatePen(PS_SOLID, 2, COLORREF(color));
        let old = SelectObject(dc, HGDIOBJ(pen.0));
        let a = s;
        let b = (s / 2).max(3);
        if !exit {
            for (sx, sy) in [(-1, -1), (1, -1), (-1, 1), (1, 1)] {
                let _ = MoveToEx(dc, cx + sx * a, cy + sy * (a - b), None);
                let _ = LineTo(dc, cx + sx * a, cy + sy * a);
                let _ = LineTo(dc, cx + sx * (a - b), cy + sy * a);
            }
        } else {
            for (sx, sy) in [(-1, -1), (1, -1), (-1, 1), (1, 1)] {
                let _ = MoveToEx(dc, cx + sx * (a - b), cy + sy * a, None);
                let _ = LineTo(dc, cx + sx * (a - b), cy + sy * (a - b));
                let _ = LineTo(dc, cx + sx * a, cy + sy * (a - b));
            }
        }
        SelectObject(dc, old);
        let _ = DeleteObject(pen.into());
    }
}

unsafe fn draw_back_icon(dc: HDC, cx: i32, cy: i32, s: i32, color: u32) {
    unsafe {
        let pen = CreatePen(PS_SOLID, 2, COLORREF(color));
        let old = SelectObject(dc, HGDIOBJ(pen.0));
        let tip = cx - (s / 2).max(3);
        let arm = (s / 2).max(3);
        let _ = MoveToEx(dc, tip + arm, cy - arm, None);
        let _ = LineTo(dc, tip, cy);
        let _ = LineTo(dc, tip + arm, cy + arm);
        let _ = MoveToEx(dc, tip, cy, None);
        let _ = LineTo(dc, tip + s + 1, cy);
        SelectObject(dc, old);
        let _ = DeleteObject(pen.into());
    }
}

unsafe fn paint_panel(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        PANEL.with(|slot| {
            let guard = slot.borrow();
            let Some(p) = guard.as_ref() else {
                return;
            };
            let w = p.w;
            let h = p.height;
            let screen = dc;
            let mem = CreateCompatibleDC(Some(screen));
            let bmp = CreateCompatibleBitmap(screen, w, h);
            let old_bmp = SelectObject(mem, HGDIOBJ(bmp.0));
            let dc = mem;
            brand::fill_rect(dc, button_rect(0, 0, w, h), brand::DEEP_INK);
            brand::frame(dc, button_rect(0, 0, w, h), brand::GRAPHITE, 1);
            brand::fill_rect(dc, RECT { left: 1, top: 1, right: w - 1, bottom: TOP_RULE + 1 }, brand::VERMILION);

            let fullscreen = p.player.as_ref().map(|pl| pl.fullscreen).unwrap_or(false);
            if !fullscreen {
                let title = if p.player.is_some() {
                    "NOW PLAYING"
                } else if let Some(st) = &p.settings {
                    if st.picker.is_some() { "ADD APP" } else { "SETTINGS" }
                } else {
                    "ALL CLIPS"
                };
                brand::draw_text(
                    dc,
                    title,
                    RECT { left: PAD_X, top: TITLE_Y, right: w - PAD_X, bottom: TITLE_Y + TITLE_H },
                    brand::hgdi(p.fonts.title),
                    brand::CHALK,
                    LINE | DT_LEFT.0,
                    1,
                );
                let top_right = if let Some(pl) = &p.player {
                    format!("{:02} / {:02}", pl.index + 1, p.filtered.len().max(1))
                } else if p.settings.is_some() {
                    "ESC  CLOSE".to_string()
                } else if p.menu_hotkey.is_empty() {
                    format!("{} CLIPS", p.filtered.len())
                } else {
                    format!("{} CLIPS  ·  {}", p.filtered.len(), p.menu_hotkey.to_uppercase())
                };
                brand::draw_text(
                    dc,
                    &top_right,
                    RECT { left: w / 2, top: TITLE_Y + 2, right: w - PAD_X, bottom: TITLE_Y + TITLE_H },
                    brand::hgdi(p.fonts.eyebrow),
                    brand::MUTED,
                    LINE | DT_RIGHT.0,
                    2,
                );
            }

            if let Some(pl) = &p.player {
                paint_player_view(dc, p, pl);
            } else if p.settings.is_some() {
                paint_settings_view(dc, p);
            } else {
                paint_list_view(dc, p);
            }

            let _ = BitBlt(screen, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);
            SelectObject(mem, old_bmp);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DeleteObject(HGDIOBJ(mem.0));
        });
        paint_overlay();
        let _ = EndPaint(hwnd, &ps);
    }
}

unsafe fn paint_list_view(dc: HDC, p: &Panel) {
    unsafe {
        const LABELS: [&str; 4] = ["Save clip", "Record", "Folder", "Settings"];
        for (i, label) in LABELS.iter().enumerate() {
            let hit = match i {
                0 => Hit::Save,
                1 => Hit::Record,
                2 => Hit::Folder,
                _ => Hit::Settings,
            };
            draw_button(
                dc,
                toolbar_rect(i),
                label,
                p.fonts.button,
                p.hover == Some(hit),
                match i {
                    0 => ButtonKind::Primary,
                    1 => ButtonKind::Secondary,
                    _ => ButtonKind::Ghost,
                },
            );
        }
        if has_filters(p) {
            for (i, label) in p.filters.iter().enumerate() {
                let active = i == p.active_filter;
                let hovered = p.hover == Some(Hit::Filter(i));
                let r = filter_rect(p.filters.len(), i);
                brand::plate(
                    dc,
                    r,
                    if active { brand::VERMILION } else if hovered { brand::CARBON_HOVER } else { brand::CARBON },
                    if active { None } else { Some(if hovered { brand::MUTED } else { brand::GRAPHITE }) },
                    RADIUS,
                );
                brand::draw_text(
                    dc,
                    label,
                    r,
                    brand::hgdi(p.fonts.micro),
                    if active { brand::DEEP_INK } else { brand::CHALK },
                    LINE | DT_CENTER.0 | DT_END_ELLIPSIS.0,
                    0,
                );
            }
        }
        let top_y = rows_top(p);
        if p.filtered.is_empty() {
            brand::draw_text(
                dc,
                "NO CLIPS YET",
                RECT { left: PAD_X, top: top_y + 18, right: LIST_W - PAD_X, bottom: top_y + 48 },
                brand::hgdi(p.fonts.title),
                brand::CHALK,
                LINE | DT_CENTER.0,
                1,
            );
            let hint = if p.hotkey.is_empty() {
                "Save a replay to watch it here.".to_string()
            } else {
                format!("Press {} to save a replay.", p.hotkey)
            };
            brand::draw_text(
                dc,
                &hint,
                RECT { left: PAD_X, top: top_y + 52, right: LIST_W - PAD_X, bottom: top_y + 72 },
                brand::hgdi(p.fonts.meta),
                brand::MUTED,
                LINE | DT_CENTER.0,
                0,
            );
        } else {
            let start = p.top;
            let end = (start + MAX_ROWS).min(p.filtered.len());
            for (vi, &real_idx) in p.filtered[start..end].iter().enumerate() {
                let row = &p.all_rows[real_idx];
                let y0 = top_y + vi as i32 * ROW_H;
                let row_hover = matches!(
                    p.hover,
                    Some(
                        Hit::Play(j)
                            | Hit::RowRename(j)
                            | Hit::RowOpen(j)
                            | Hit::RowFolder(j)
                            | Hit::Delete(j)
                    ) if j == vi
                );
                if row_hover {
                    brand::fill_rect(dc, RECT { left: 1, top: y0, right: LIST_W - 1, bottom: y0 + ROW_H }, brand::CARBON);
                }
                let thumb_w = 80;
                let thumb_h = 45;
                let thumb_x = PAD_X;
                let thumb_y = y0 + (ROW_H - thumb_h) / 2;
                let has_thumb = crate::thumbs::draw_thumb(dc, &row.path, thumb_x, thumb_y, thumb_w, thumb_h);
                if !has_thumb {
                    brand::plate(dc, button_rect(thumb_x, thumb_y, thumb_w, thumb_h), brand::CARBON_HOVER, Some(if row_hover { brand::VERMILION } else { brand::GRAPHITE }), 3);
                    let index = format!("{:02}", start + vi + 1);
                    brand::draw_text(
                        dc,
                        &index,
                        button_rect(thumb_x, thumb_y, thumb_w, thumb_h),
                        brand::hgdi(p.fonts.index),
                        if row_hover { brand::VERMILION } else { brand::MUTED },
                        LINE | DT_CENTER.0,
                        1,
                    );
                } else {
                    brand::frame(dc, button_rect(thumb_x, thumb_y, thumb_w, thumb_h), if row_hover { brand::VERMILION } else { brand::GRAPHITE }, 1);
                }
                let text_left = thumb_x + thumb_w + 14;
                // Progressive disclosure: show full-width title at rest, reveal row actions on hover.
                let title_right = if row_hover {
                    row_rename_rect(top_y, vi).left - 12
                } else {
                    LIST_W - PAD_X
                };
                brand::draw_text(
                    dc,
                    &row.title,
                    RECT { left: text_left, top: y0 + 11, right: title_right, bottom: y0 + 31 },
                    brand::hgdi(p.fonts.row_title),
                    brand::CHALK,
                    (DT_LEFT | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0,
                    0,
                );
                brand::draw_text(
                    dc,
                    &row.meta,
                    RECT { left: text_left, top: y0 + 32, right: title_right, bottom: y0 + 49 },
                    brand::hgdi(p.fonts.meta),
                    brand::MUTED,
                    (DT_LEFT | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0,
                    0,
                );
                if row_hover {
                    draw_button(dc, row_rename_rect(top_y, vi), "Rename", p.fonts.small_button, p.hover == Some(Hit::RowRename(vi)), ButtonKind::Ghost);
                    draw_button(dc, row_open_rect(top_y, vi), "Open", p.fonts.small_button, p.hover == Some(Hit::RowOpen(vi)), ButtonKind::Ghost);
                    draw_button(dc, row_folder_rect(top_y, vi), "Folder", p.fonts.small_button, p.hover == Some(Hit::RowFolder(vi)), ButtonKind::Ghost);
                    draw_button(dc, row_delete_rect(top_y, vi), "Delete", p.fonts.small_button, p.hover == Some(Hit::Delete(vi)), ButtonKind::Danger);
                }
                if vi + 1 < end - start {
                    brand::fill_rect(dc, RECT { left: PAD_X, top: y0 + ROW_H - 1, right: LIST_W - PAD_X, bottom: y0 + ROW_H }, brand::DIVIDER);
                }
            }
        }
        let footer_top = p.height - FOOTER_H;
        brand::fill_rect(dc, RECT { left: PAD_X, top: footer_top, right: LIST_W - PAD_X, bottom: footer_top + 1 }, brand::DIVIDER);
        let paged = p.filtered.len() > MAX_ROWS;
        let info = if paged {
            let first = p.top + 1;
            let last = (p.top + visible_rows(p)).min(p.filtered.len());
            format!("{first}-{last} OF {}  ·  Click any clip to watch", p.filtered.len())
        } else {
            "Click any clip to watch inside the menu".to_string()
        };
        let info_right = if paged { page_prev_rect(p.height).left - 10 } else { LIST_W - PAD_X };
        brand::draw_text(
            dc,
            &info,
            RECT { left: PAD_X, top: footer_top + 1, right: info_right, bottom: p.height - 1 },
            brand::hgdi(p.fonts.micro),
            brand::MUTED,
            LINE | DT_LEFT.0,
            0,
        );
        if paged {
            draw_button(dc, page_prev_rect(p.height), "Prev", p.fonts.small_button, p.hover == Some(Hit::PrevPage), ButtonKind::Secondary);
            draw_button(dc, page_next_rect(p.height), "Next", p.fonts.small_button, p.hover == Some(Hit::NextPage), ButtonKind::Secondary);
        }
    }
}

fn fmt_time(ticks_100ns: i64) -> String {
    let secs = (ticks_100ns / 10_000_000).max(0);
    let m = secs / 60;
    let s = secs % 60;
    if m >= 60 {
        format!("{}:{:02}:{:02}", m / 60, m % 60, s)
    } else {
        format!("{m}:{s:02}")
    }
}

unsafe fn paint_player_view(dc: HDC, p: &Panel, pl: &Player) {
    unsafe {
        let lay = player_layout(p.w, p.height, pl.fullscreen);
        brand::frame(
            dc,
            RECT {
                left: lay.video.left - 1,
                top: lay.video.top - 1,
                right: lay.video.right + 1,
                bottom: lay.video.bottom + 1,
            },
            brand::GRAPHITE,
            1,
        );
        if !pl.fullscreen {
            let text_right = player_trim_in_rect().left - 10;
            brand::draw_text(
                dc,
                &pl.title,
                RECT { left: PAD_X, top: INFO_Y, right: text_right, bottom: INFO_Y + 20 },
                brand::hgdi(p.fonts.row_title),
                brand::CHALK,
                (DT_LEFT | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0,
                0,
            );
            let meta_text = match (pl.trim_in, pl.trim_out) {
                (Some(a), Some(b)) if b > a => {
                    format!("{}  ·  Trim {} – {}", pl.meta, fmt_time(a), fmt_time(b))
                }
                (Some(a), None) => format!("{}  ·  In {}", pl.meta, fmt_time(a)),
                (None, Some(b)) => format!("{}  ·  Out {}", pl.meta, fmt_time(b)),
                _ => pl.meta.clone(),
            };
            brand::draw_text(
                dc,
                &meta_text,
                RECT { left: PAD_X, top: INFO_Y + 20, right: text_right, bottom: INFO_Y + 38 },
                brand::hgdi(p.fonts.meta),
                brand::MUTED,
                (DT_LEFT | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0,
                0,
            );
            let trim_ready = matches!((pl.trim_in, pl.trim_out), (Some(a), Some(b)) if b > a);
            draw_button(
                dc,
                player_trim_in_rect(),
                "In",
                p.fonts.small_button,
                p.hover == Some(Hit::PlayerSetIn),
                if pl.trim_in.is_some() { ButtonKind::Active } else { ButtonKind::Secondary },
            );
            draw_button(
                dc,
                player_trim_out_rect(),
                "Out",
                p.fonts.small_button,
                p.hover == Some(Hit::PlayerSetOut),
                if pl.trim_out.is_some() { ButtonKind::Active } else { ButtonKind::Secondary },
            );
            draw_button(
                dc,
                player_trim_save_rect(),
                "Trim",
                p.fonts.small_button,
                p.hover == Some(Hit::PlayerTrimSave),
                if trim_ready { ButtonKind::Primary } else { ButtonKind::Secondary },
            );
            let div_x = player_rename_rect().left - 9;
            brand::fill_rect(
                dc,
                RECT { left: div_x, top: player_rename_rect().top + 5, right: div_x + 1, bottom: player_rename_rect().bottom - 5 },
                brand::DIVIDER,
            );
            draw_button(dc, player_rename_rect(), "Rename", p.fonts.small_button, p.hover == Some(Hit::PlayerRename), ButtonKind::Ghost);
            draw_button(dc, player_open_rect(), "Open", p.fonts.small_button, p.hover == Some(Hit::PlayerOpen), ButtonKind::Ghost);
            draw_button(dc, player_folder_rect(), "Folder", p.fonts.small_button, p.hover == Some(Hit::PlayerFolder), ButtonKind::Ghost);
            draw_button(dc, player_delete_rect(), "Delete", p.fonts.small_button, p.hover == Some(Hit::PlayerDelete), ButtonKind::Danger);
        }
        if let Some(footer_top) = lay.footer_top {
            brand::fill_rect(dc, RECT { left: PAD_X, top: footer_top, right: p.w - PAD_X, bottom: footer_top + 1 }, brand::DIVIDER);
            brand::draw_text(
                dc,
                "Space play  ·  ←/→ ±5s  ·  ↑/↓ vol  ·  M mute  ·  F full  ·  I/O trim  ·  [ / ] clip",
                RECT { left: PAD_X, top: footer_top + 1, right: p.w - PAD_X, bottom: p.height - 1 },
                brand::hgdi(p.fonts.micro),
                brand::MUTED,
                LINE | DT_LEFT.0,
                0,
            );
        }
    }
}

#[derive(Clone, Copy)]
struct OverlayFrame {
    parent: HWND,
    overlay: HWND,
    layout: OverlayLayout,
    fullscreen: bool,
    playing: bool,
    muted: bool,
    pos: i64,
    dur: i64,
    volume: f32,
    seeking: bool,
    vol_dragging: bool,
    seek_hover_x: Option<i32>,
    trim_in: Option<i64>,
    trim_out: Option<i64>,
    hover: Option<Hit>,
    font_small: isize,
    font_micro: isize,
}

fn overlay_frame() -> Option<OverlayFrame> {
    PANEL.with(|slot| {
        let guard = slot.borrow();
        let p = guard.as_ref()?;
        let pl = p.player.as_ref()?;
        if !pl.overlay_visible {
            return None;
        }
        let video = player_layout(p.w, p.height, pl.fullscreen).video;
        let layout = overlay_layout(video, pl.fullscreen);
        Some(OverlayFrame {
            parent: p.hwnd,
            overlay: pl.overlay,
            layout,
            fullscreen: pl.fullscreen,
            playing: pl.playing,
            muted: pl.muted,
            pos: pl.pos,
            dur: pl.dur,
            volume: pl.volume,
            seeking: p.seeking,
            vol_dragging: p.vol_dragging,
            seek_hover_x: pl.seek_hover_x,
            trim_in: pl.trim_in,
            trim_out: pl.trim_out,
            hover: p.hover,
            font_small: p.fonts.small_button,
            font_micro: p.fonts.micro,
        })
    })
}

fn paint_overlay() {
    let Some(frame) = overlay_frame() else {
        return;
    };
    unsafe { paint_overlay_frame(&frame) };
}

unsafe fn paint_overlay_frame(f: &OverlayFrame) {
    unsafe {
        let band = f.layout.band;
        let bw = band.right - band.left;
        let bh = band.bottom - band.top;
        if bw <= 0 || bh <= 0 || bw > 8192 || bh > 4096 {
            return;
        }
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: bw,
                biHeight: -bh,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(Some(screen), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteObject(HGDIOBJ(mem.0));
            ReleaseDC(None, screen);
            return;
        };
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DeleteObject(HGDIOBJ(mem.0));
            ReleaseDC(None, screen);
            return;
        }
        std::ptr::write_bytes(bits as *mut u8, 0, (bw as usize) * (bh as usize) * 4);
        let old = SelectObject(mem, HGDIOBJ(bmp.0));
        draw_overlay_controls(mem, f, band.left, band.top);
        let _ = GdiFlush();
        let pixels = bits as *mut u8;
        for y in 0..bh {
            let t = y as f32 / (bh - 1).max(1) as f32;
            let alpha = (t.powf(1.35) * 244.0).round() as u32;
            for x in 0..bw {
                let p = pixels.add(((y * bw + x) as usize) * 4);
                if *p == 0 && *p.add(1) == 0 && *p.add(2) == 0 {
                    *p = (21 * alpha / 255) as u8;
                    *p.add(1) = (19 * alpha / 255) as u8;
                    *p.add(2) = (17 * alpha / 255) as u8;
                    *p.add(3) = alpha as u8;
                } else {
                    *p.add(3) = 255;
                }
            }
        }
        let size = SIZE { cx: bw, cy: bh };
        let src = POINT { x: 0, y: 0 };
        let mut parent_rc = RECT::default();
        let _ = GetWindowRect(f.parent, &mut parent_rc);
        let dst = POINT {
            x: parent_rc.left + band.left,
            y: parent_rc.top + band.top,
        };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        if let Err(e) = UpdateLayeredWindow(
            f.overlay,
            Some(screen),
            Some(&dst),
            Some(&size),
            Some(mem),
            Some(&src),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        ) {
            tracing::warn!(error = %e, "cannot paint the player control overlay");
        }
        SelectObject(mem, old);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteObject(HGDIOBJ(mem.0));
        ReleaseDC(None, screen);
    }
}

unsafe fn draw_icon_bg(dc: HDC, r: RECT, hovered: bool, accent: bool) {
    if hovered {
        unsafe {
            brand::fill_round(
                dc,
                r,
                if accent { brand::VERMILION_DEEP } else { brand::CARBON_HOVER },
                4,
            );
        }
    } else if accent {
        unsafe {
            brand::fill_round(dc, r, brand::VERMILION, 4);
        }
    }
}

unsafe fn draw_overlay_controls(dc: HDC, f: &OverlayFrame, dx: i32, dy: i32) {
    unsafe {
        let shift = |r: RECT| RECT {
            left: r.left - dx,
            top: r.top - dy,
            right: r.right - dx,
            bottom: r.bottom - dy,
        };
        let lay = f.layout;
        let icon_s = if f.fullscreen { 8 } else { 6 };

        // 1. YouTube-style full-width seek rail on top.
        let seek = shift(lay.seek);
        let cy = (seek.top + seek.bottom) / 2;
        let active_seek = f.seeking || f.hover == Some(Hit::PlayerSeek);
        let thick = if active_seek {
            if f.fullscreen { 4 } else { 3 }
        } else if f.fullscreen {
            3
        } else {
            2
        };
        brand::fill_rect(dc, RECT { left: seek.left, top: cy - thick, right: seek.right, bottom: cy + thick }, brand::GRAPHITE);
        let frac = if f.dur > 0 { (f.pos as f32 / f.dur as f32).clamp(0.0, 1.0) } else { 0.0 };
        let span = (seek.right - seek.left).max(1);
        let knob_x = seek.left + (frac * span as f32).round() as i32;
        if knob_x > seek.left {
            brand::fill_rect(dc, RECT { left: seek.left, top: cy - thick, right: knob_x, bottom: cy + thick }, brand::VERMILION);
        }
        // Highlight active Trim [In..Out] range and draw Chalk ticks on the seek rail.
        if f.dur > 0 {
            if let (Some(a), Some(b)) = (f.trim_in, f.trim_out) {
                if b > a {
                    let x0 = seek.left + ((a as f32 / f.dur as f32).clamp(0.0, 1.0) * span as f32).round() as i32;
                    let x1 = seek.left + ((b as f32 / f.dur as f32).clamp(0.0, 1.0) * span as f32).round() as i32;
                    if x1 > x0 {
                        brand::fill_rect(
                            dc,
                            RECT { left: x0, top: cy - thick - 1, right: x1, bottom: cy + thick + 1 },
                            brand::VERMILION_DEEP,
                        );
                    }
                }
            }
            for mark in [f.trim_in, f.trim_out].into_iter().flatten() {
                let mf = (mark as f32 / f.dur as f32).clamp(0.0, 1.0);
                let mx = seek.left + (mf * span as f32).round() as i32;
                brand::fill_rect(
                    dc,
                    RECT { left: mx - 1, top: cy - thick - 5, right: mx + 1, bottom: cy + thick + 5 },
                    brand::CHALK,
                );
            }
        }
        let kr = if active_seek { if f.fullscreen { 8 } else { 7 } } else if f.fullscreen { 6 } else { 5 };
        let brush = CreateSolidBrush(COLORREF(if active_seek { brand::CHALK } else { brand::VERMILION }));
        let old_b = SelectObject(dc, HGDIOBJ(brush.0));
        let old_p = SelectObject(dc, GetStockObject(NULL_PEN));
        let _ = Ellipse(dc, knob_x - kr, cy - kr, knob_x + kr, cy + kr);
        SelectObject(dc, old_p);
        SelectObject(dc, old_b);
        let _ = DeleteObject(brush.into());

        // Hover timestamp pill right above the cursor when scrubbing/hovering.
        if active_seek && f.dur > 0 {
            if let Some(hx_panel) = f.seek_hover_x {
                let hx = (hx_panel - dx).clamp(seek.left, seek.right);
                let h_frac = (hx - seek.left) as f32 / span as f32;
                let tip = fmt_time((f.dur as f64 * h_frac as f64) as i64);
                let pill_w = 46;
                let pill_h = 18;
                let px = (hx - pill_w / 2).clamp(seek.left, (seek.right - pill_w).max(seek.left));
                let py = (cy - kr - pill_h - 3).max(2);
                let pill = button_rect(px, py, pill_w, pill_h);
                brand::plate(dc, pill, brand::DEEP_INK, Some(brand::GRAPHITE), 3);
                brand::draw_text(dc, &tip, pill, brand::hgdi(f.font_micro), brand::CHALK, LINE | DT_CENTER.0, 0);
            }
        }

        // 2. Transport buttons (vector icons).
        let prev = shift(lay.prev);
        draw_icon_bg(dc, prev, f.hover == Some(Hit::PlayerPrev), false);
        draw_prev_icon(dc, (prev.left + prev.right) / 2, (prev.top + prev.bottom) / 2, icon_s, brand::CHALK);

        let toggle = shift(lay.toggle);
        draw_icon_bg(dc, toggle, f.hover == Some(Hit::PlayerToggle), true);
        let tcx = (toggle.left + toggle.right) / 2;
        let tcy = (toggle.top + toggle.bottom) / 2;
        if f.playing {
            draw_pause_icon(dc, tcx, tcy, icon_s, brand::DEEP_INK);
        } else {
            draw_play_icon(dc, tcx, tcy, icon_s, brand::DEEP_INK);
        }

        let next = shift(lay.next);
        draw_icon_bg(dc, next, f.hover == Some(Hit::PlayerNext), false);
        draw_next_icon(dc, (next.left + next.right) / 2, (next.top + next.bottom) / 2, icon_s, brand::CHALK);

        let mute = shift(lay.mute);
        draw_icon_bg(dc, mute, f.hover == Some(Hit::PlayerMute), false);
        draw_speaker_icon(dc, (mute.left + mute.right) / 2 - 2, (mute.top + mute.bottom) / 2, icon_s, f.muted || f.volume <= 0.001, brand::CHALK);

        // Inline draggable volume slider.
        let vbar = shift(lay.vol_bar);
        let vcy = (vbar.top + vbar.bottom) / 2;
        let vleft = vbar.left + 4;
        let vright = vbar.right - 4;
        let vspan = (vright - vleft).max(1);
        brand::fill_rect(dc, RECT { left: vleft, top: vcy - 2, right: vright, bottom: vcy + 2 }, brand::GRAPHITE);
        let eff_vol = if f.muted { 0.0 } else { f.volume.clamp(0.0, 1.0) };
        let vx = vleft + (eff_vol * vspan as f32).round() as i32;
        if vx > vleft {
            brand::fill_rect(dc, RECT { left: vleft, top: vcy - 2, right: vx, bottom: vcy + 2 }, brand::CHALK);
        }
        let vkr = if f.vol_dragging || f.hover == Some(Hit::PlayerVolBar) { 6 } else { 4 };
        let vbrush = CreateSolidBrush(COLORREF(brand::CHALK));
        let old_vb = SelectObject(dc, HGDIOBJ(vbrush.0));
        let old_vp = SelectObject(dc, GetStockObject(NULL_PEN));
        let _ = Ellipse(dc, vx - vkr, vcy - vkr, vx + vkr, vcy + vkr);
        SelectObject(dc, old_vp);
        SelectObject(dc, old_vb);
        let _ = DeleteObject(vbrush.into());

        // Time readout (current time in Chalk, total duration in Muted, exact measured spacing).
        let time_font = brand::hgdi(if f.fullscreen { f.font_small } else { f.font_micro });
        let cur_text = fmt_time(f.pos);
        let tot_text = format!(" / {}", fmt_time(f.dur));
        let tr = shift(lay.time);
        let cur_w = {
            let old_f = SelectObject(dc, HGDIOBJ(time_font.0));
            let cur_wstr = wide(&cur_text);
            let mut sz = SIZE::default();
            let _ = windows::Win32::Graphics::Gdi::GetTextExtentPoint32W(dc, &cur_wstr[..cur_wstr.len().saturating_sub(1)], &mut sz);
            SelectObject(dc, old_f);
            sz.cx.max(1)
        };
        brand::draw_text(
            dc,
            &cur_text,
            RECT { left: tr.left, top: tr.top, right: (tr.left + cur_w + 2).min(tr.right), bottom: tr.bottom },
            time_font,
            brand::CHALK,
            LINE | DT_LEFT.0,
            0,
        );
        brand::draw_text(
            dc,
            &tot_text,
            RECT { left: (tr.left + cur_w).min(tr.right), top: tr.top, right: tr.right, bottom: tr.bottom },
            time_font,
            brand::MUTED,
            LINE | DT_LEFT.0,
            0,
        );

        // Right cluster: sleek Back button & Fullscreen icon.
        let back = shift(lay.back);
        draw_icon_bg(dc, back, f.hover == Some(Hit::PlayerBack), false);
        let bcy = (back.top + back.bottom) / 2;
        draw_back_icon(dc, back.left + if f.fullscreen { 16 } else { 13 }, bcy, if f.fullscreen { 7 } else { 6 }, brand::CHALK);
        brand::draw_text(
            dc,
            "Back",
            RECT { left: back.left + if f.fullscreen { 24 } else { 20 }, top: back.top, right: back.right - 4, bottom: back.bottom },
            brand::hgdi(if f.fullscreen { f.font_small } else { f.font_micro }),
            brand::CHALK,
            LINE | DT_LEFT.0,
            0,
        );
        let full = shift(lay.full);
        draw_icon_bg(dc, full, f.hover == Some(Hit::PlayerFull), false);
        draw_fullscreen_icon(dc, (full.left + full.right) / 2, (full.top + full.bottom) / 2, icon_s, f.fullscreen, brand::CHALK);
    }
}

// ---------------------------------------------------------------------------
// Settings painting
// ---------------------------------------------------------------------------

unsafe fn draw_check_at(dc: HDC, x: i32, y: i32, label: &str, checked: bool, hovered: bool, font: isize) {
    unsafe {
        let bx = button_rect(x, y, 16, 16);
        brand::plate(
            dc,
            bx,
            if hovered { brand::CARBON_HOVER } else { brand::CARBON },
            Some(if checked { brand::VERMILION } else if hovered { brand::MUTED } else { brand::GRAPHITE }),
            2,
        );
        if checked {
            brand::fill_rect(dc, RECT { left: bx.left + 4, top: bx.top + 4, right: bx.right - 4, bottom: bx.bottom - 4 }, brand::VERMILION);
        }
        brand::draw_text(
            dc,
            label,
            RECT { left: x + 24, top: y - 2, right: SET_W - PAD_X, bottom: y + 18 },
            brand::hgdi(font),
            brand::CHALK,
            LINE | DT_LEFT.0,
            0,
        );
    }
}

unsafe fn draw_seg(dc: HDC, r: RECT, label: &str, active: bool, hovered: bool, font: isize) {
    unsafe {
        brand::plate(
            dc,
            r,
            if active { brand::VERMILION } else if hovered { brand::CARBON_HOVER } else { brand::CARBON },
            if active { None } else { Some(if hovered { brand::MUTED } else { brand::GRAPHITE }) },
            RADIUS,
        );
        brand::draw_text(
            dc,
            label,
            r,
            brand::hgdi(font),
            if active { brand::DEEP_INK } else { brand::CHALK },
            LINE | DT_CENTER.0 | DT_END_ELLIPSIS.0,
            0,
        );
    }
}

unsafe fn draw_app_chips(dc: HDC, items: &[String], top_y: i32, empty: &str, hover_fn: impl Fn(usize) -> bool, font: isize) {
    unsafe {
        if items.is_empty() {
            brand::draw_text(
                dc,
                empty,
                RECT { left: PAD_X, top: top_y, right: SET_W - PAD_X, bottom: top_y + 24 },
                brand::hgdi(font),
                brand::MUTED,
                LINE | DT_LEFT.0,
                0,
            );
            return;
        }
        for (idx, r) in app_chip_rects(items, top_y) {
            let hovered = hover_fn(idx);
            let label = format!("{}  ×", items[idx]);
            brand::plate(
                dc,
                r,
                if hovered { brand::VERMILION } else { brand::CARBON },
                Some(if hovered { brand::VERMILION } else { brand::GRAPHITE }),
                RADIUS,
            );
            brand::draw_text(
                dc,
                &label,
                RECT { left: r.left + 8, top: r.top, right: r.right - 6, bottom: r.bottom },
                brand::hgdi(font),
                if hovered { brand::DEEP_INK } else { brand::CHALK },
                LINE | DT_LEFT.0 | DT_END_ELLIPSIS.0,
                0,
            );
        }
    }
}

unsafe fn paint_settings_view(dc: HDC, p: &Panel) {
    unsafe {
        let Some(st) = p.settings.as_ref() else {
            return;
        };
        if let Some(picker) = &st.picker {
            let heading = match picker.target {
                ListTarget::Exclude => "Choose an open app to exclude from audio:",
                ListTarget::Allow => "Choose an open app to always record:",
                ListTarget::Block => "Choose an open app to never record:",
            };
            brand::draw_text(
                dc,
                heading,
                RECT { left: PAD_X, top: SET_TABS_Y + 6, right: SET_W - PAD_X, bottom: SET_TABS_Y + 26 },
                brand::hgdi(p.fonts.meta),
                brand::MUTED,
                LINE | DT_LEFT.0,
                0,
            );
            if picker.apps.is_empty() {
                brand::draw_text(
                    dc,
                    "No open apps found.",
                    RECT { left: PAD_X, top: SET_BODY_Y + 40, right: SET_W - PAD_X, bottom: SET_BODY_Y + 64 },
                    brand::hgdi(p.fonts.meta),
                    brand::MUTED,
                    LINE | DT_CENTER.0,
                    0,
                );
            } else {
                let end = (picker.top + MAX_PICKER_ROWS).min(picker.apps.len());
                for (vi, idx) in (picker.top..end).enumerate() {
                    let r = picker_item_rect(vi);
                    let hovered = p.hover == Some(Hit::PickerItem(idx));
                    brand::plate(
                        dc,
                        r,
                        if hovered { brand::CARBON_HOVER } else { brand::CARBON },
                        Some(if hovered { brand::VERMILION } else { brand::GRAPHITE }),
                        RADIUS,
                    );
                    brand::draw_text(
                        dc,
                        &picker.apps[idx],
                        RECT { left: r.left + 12, top: r.top, right: r.right - 12, bottom: r.bottom },
                        brand::hgdi(p.fonts.meta),
                        brand::CHALK,
                        LINE | DT_LEFT.0 | DT_END_ELLIPSIS.0,
                        0,
                    );
                }
            }
            draw_button(dc, set_back_rect(), "Back", p.fonts.button, p.hover == Some(Hit::PickerBack), ButtonKind::Secondary);
            return;
        }

        // Tab bar.
        const TABS: [(&str, SettingsTab); 4] = [
            ("GENERAL", SettingsTab::General),
            ("CLIPS", SettingsTab::Clips),
            ("AUDIO", SettingsTab::Audio),
            ("GAMES", SettingsTab::Games),
        ];
        for (i, (label, tab)) in TABS.iter().enumerate() {
            let r = set_tab_rect(i);
            let active = st.tab == *tab;
            let hovered = p.hover == Some(Hit::SetTab(*tab));
            if hovered && !active {
                brand::fill_rect(dc, r, brand::CARBON);
            }
            brand::draw_text(
                dc,
                label,
                r,
                brand::hgdi(p.fonts.eyebrow),
                if active { brand::CHALK } else { brand::MUTED },
                LINE | DT_CENTER.0,
                2,
            );
            brand::fill_rect(
                dc,
                RECT {
                    left: r.left,
                    top: r.bottom - if active { 2 } else { 1 },
                    right: r.right,
                    bottom: r.bottom,
                },
                if active { brand::VERMILION } else { brand::GRAPHITE },
            );
        }

        match st.tab {
            SettingsTab::General => {
                let rows: [(&str, &str, HotkeyField); 3] = [
                    ("Save clip hotkey", &st.save_hotkey, HotkeyField::Save),
                    ("Record hotkey", &st.record_hotkey, HotkeyField::Record),
                    ("Clip menu hotkey", &st.menu_hotkey, HotkeyField::Menu),
                ];
                for (i, (label, value, field)) in rows.iter().enumerate() {
                    let r = set_hotkey_rect(i);
                    brand::draw_text(
                        dc,
                        label,
                        RECT { left: PAD_X, top: r.top, right: r.left - 8, bottom: r.bottom },
                        brand::hgdi(p.fonts.button),
                        brand::CHALK,
                        LINE | DT_LEFT.0,
                        0,
                    );
                    let capturing = st.capture == Some(*field);
                    brand::plate(
                        dc,
                        r,
                        brand::CARBON,
                        Some(if capturing { brand::VERMILION } else if p.hover == Some(Hit::SetHotkey(i)) { brand::MUTED } else { brand::GRAPHITE }),
                        RADIUS,
                    );
                    brand::draw_text(
                        dc,
                        if capturing { "Press keys…" } else { value },
                        RECT { left: r.left + 10, top: r.top, right: r.right - 8, bottom: r.bottom },
                        brand::hgdi(p.fonts.meta),
                        if capturing { brand::MUTED } else { brand::CHALK },
                        LINE | DT_LEFT.0 | DT_END_ELLIPSIS.0,
                        0,
                    );
                }
                brand::draw_text(
                    dc,
                    "Replay buffer length",
                    RECT { left: PAD_X, top: SET_BODY_Y + 114, right: SET_W - PAD_X, bottom: SET_BODY_Y + 132 },
                    brand::hgdi(p.fonts.button),
                    brand::CHALK,
                    LINE | DT_LEFT.0,
                    0,
                );
                for (i, &secs) in BUFFER_CHOICES.iter().enumerate() {
                    draw_seg(
                        dc,
                        set_buffer_chip_rect(i),
                        &settings::buffer_label(secs),
                        st.buffer_secs == secs,
                        p.hover == Some(Hit::SetBuffer(i)),
                        p.fonts.micro,
                    );
                }
                draw_check_at(dc, PAD_X, SET_BODY_Y + 186, "Capture desktop at all times (no game needed)", st.capture_desktop, p.hover == Some(Hit::SetDesktop), p.fonts.meta);
                draw_check_at(dc, PAD_X, SET_BODY_Y + 218, "Save each game in its own subfolder", st.subfolder_per_game, p.hover == Some(Hit::SetSubfolder), p.fonts.meta);
                draw_check_at(dc, PAD_X, SET_BODY_Y + 250, "Start ringclip with Windows", st.autostart, p.hover == Some(Hit::SetAutostart), p.fonts.meta);
            }
            SettingsTab::Clips => {
                brand::draw_text(
                    dc,
                    "Output folder",
                    RECT { left: PAD_X, top: SET_BODY_Y, right: SET_W - PAD_X, bottom: SET_BODY_Y + 20 },
                    brand::hgdi(p.fonts.button),
                    brand::CHALK,
                    LINE | DT_LEFT.0,
                    0,
                );
                let shown_dir = if st.output_dir.trim().is_empty() {
                    default_output_dir()
                } else {
                    st.output_dir.clone()
                };
                let path_box = RECT { left: PAD_X, top: SET_BODY_Y + 26, right: set_clips_browse_rect().left - 6, bottom: SET_BODY_Y + 54 };
                brand::plate(dc, path_box, brand::CARBON, Some(brand::GRAPHITE), RADIUS);
                brand::draw_text(
                    dc,
                    &shown_dir,
                    RECT { left: path_box.left + 10, top: path_box.top, right: path_box.right - 8, bottom: path_box.bottom },
                    brand::hgdi(p.fonts.micro),
                    brand::CHALK,
                    LINE | DT_LEFT.0 | DT_END_ELLIPSIS.0,
                    0,
                );
                draw_button(dc, set_clips_browse_rect(), "Change…", p.fonts.small_button, p.hover == Some(Hit::SetOutputBrowse), ButtonKind::Secondary);
                draw_button(dc, set_clips_reset_rect(), "Default", p.fonts.small_button, p.hover == Some(Hit::SetOutputReset), ButtonKind::Secondary);

                brand::draw_text(dc, "Video codec", RECT { left: PAD_X, top: SET_BODY_Y + 84, right: 212, bottom: SET_BODY_Y + 106 }, brand::hgdi(p.fonts.button), brand::CHALK, LINE | DT_LEFT.0, 0);
                draw_seg(dc, set_codec_rect(0), "H.264", st.codec == VideoCodec::H264, p.hover == Some(Hit::SetCodec(VideoCodec::H264)), p.fonts.meta);
                draw_seg(dc, set_codec_rect(1), "HEVC", st.codec == VideoCodec::Hevc, p.hover == Some(Hit::SetCodec(VideoCodec::Hevc)), p.fonts.meta);

                brand::draw_text(dc, "Frame rate", RECT { left: PAD_X, top: SET_BODY_Y + 128, right: 212, bottom: SET_BODY_Y + 150 }, brand::hgdi(p.fonts.button), brand::CHALK, LINE | DT_LEFT.0, 0);
                draw_seg(dc, set_fps_rect(0), "30 FPS", st.fps == 30, p.hover == Some(Hit::SetFps(30)), p.fonts.meta);
                draw_seg(dc, set_fps_rect(1), "60 FPS", st.fps == 60, p.hover == Some(Hit::SetFps(60)), p.fonts.meta);

                brand::draw_text(dc, "Video bitrate", RECT { left: PAD_X, top: SET_BODY_Y + 172, right: 212, bottom: SET_BODY_Y + 194 }, brand::hgdi(p.fonts.button), brand::CHALK, LINE | DT_LEFT.0, 0);
                draw_button(dc, set_bitrate_prev_rect(), "<", p.fonts.small_button, p.hover == Some(Hit::SetBitratePrev), ButtonKind::Secondary);
                let br_box = RECT { left: 258, top: SET_BODY_Y + 168, right: 382, bottom: SET_BODY_Y + 198 };
                brand::plate(dc, br_box, brand::CARBON, Some(brand::GRAPHITE), RADIUS);
                let br_label = if st.bitrate_kbps == 0 {
                    "Auto".to_string()
                } else {
                    format!("{} Mbps", st.bitrate_kbps / 1000)
                };
                brand::draw_text(dc, &br_label, br_box, brand::hgdi(p.fonts.meta), brand::CHALK, LINE | DT_CENTER.0, 0);
                draw_button(dc, set_bitrate_next_rect(), ">", p.fonts.small_button, p.hover == Some(Hit::SetBitrateNext), ButtonKind::Secondary);
                brand::draw_text(
                    dc,
                    "Codec, frame rate and bitrate apply when the next capture session starts.",
                    RECT { left: PAD_X, top: SET_BODY_Y + 216, right: SET_W - PAD_X, bottom: SET_BODY_Y + 236 },
                    brand::hgdi(p.fonts.micro),
                    brand::MUTED,
                    LINE | DT_LEFT.0 | DT_END_ELLIPSIS.0,
                    0,
                );
            }
            SettingsTab::Audio => {
                draw_check_at(dc, PAD_X, SET_BODY_Y + 6, "Record system / game audio", st.loopback_audio, p.hover == Some(Hit::SetLoopback), p.fonts.meta);
                for (i, mode) in AUDIO_MODES.iter().enumerate() {
                    let lbl = match mode {
                        AudioMode::All => "All audio",
                        AudioMode::GameOnly => "Game only",
                        AudioMode::Exclude => "Exclude apps",
                    };
                    draw_seg(dc, set_audio_mode_rect(i), lbl, st.audio_mode == *mode, p.hover == Some(Hit::SetAudioMode(i)), p.fonts.micro);
                }
                if st.audio_mode == AudioMode::Exclude {
                    brand::draw_text(dc, "Excluded apps (click to remove)", RECT { left: PAD_X, top: SET_BODY_Y + 72, right: 380, bottom: SET_BODY_Y + 94 }, brand::hgdi(p.fonts.micro), brand::MUTED, LINE | DT_LEFT.0, 0);
                    draw_button(dc, set_exclude_add_rect(), "+ Add app", p.fonts.small_button, p.hover == Some(Hit::SetExcludeAdd), ButtonKind::Secondary);
                    draw_app_chips(dc, &st.audio_exclude, SET_BODY_Y + 98, "No excluded apps yet.", |i| p.hover == Some(Hit::SetExcludeRemove(i)), p.fonts.micro);
                } else {
                    brand::draw_text(
                        dc,
                        if st.audio_mode == AudioMode::GameOnly {
                            "Only the active game and its child processes are recorded."
                        } else {
                            "All system audio is recorded on the game track."
                        },
                        RECT { left: PAD_X, top: SET_BODY_Y + 86, right: SET_W - PAD_X, bottom: SET_BODY_Y + 112 },
                        brand::hgdi(p.fonts.micro),
                        brand::MUTED,
                        LINE | DT_LEFT.0 | DT_END_ELLIPSIS.0,
                        0,
                    );
                }
                draw_check_at(dc, PAD_X, SET_BODY_Y + 154, "Record microphone", st.microphone, p.hover == Some(Hit::SetMic), p.fonts.meta);
                for (i, mode) in MIC_MODES.iter().enumerate() {
                    let lbl = match mode {
                        MicMode::Mix => "Mix with game audio",
                        MicMode::Separate => "Separate audio track",
                    };
                    draw_seg(dc, set_mic_mode_rect(i), lbl, st.mic_mode == *mode, p.hover == Some(Hit::SetMicMode(i)), p.fonts.micro);
                }
                draw_button(dc, set_mic_prev_rect(), "<", p.fonts.small_button, p.hover == Some(Hit::SetMicDevPrev), ButtonKind::Secondary);
                let dev_box = RECT { left: PAD_X + 38, top: SET_BODY_Y + 220, right: SET_W - PAD_X - 38, bottom: SET_BODY_Y + 248 };
                brand::plate(dc, dev_box, brand::CARBON, Some(brand::GRAPHITE), RADIUS);
                let mic_idx = st.mic_ids.iter().position(|id| id == &st.mic_device).unwrap_or(0);
                let mic_name = st.mic_names.get(mic_idx).map(String::as_str).unwrap_or("Default microphone");
                brand::draw_text(dc, mic_name, RECT { left: dev_box.left + 10, top: dev_box.top, right: dev_box.right - 10, bottom: dev_box.bottom }, brand::hgdi(p.fonts.micro), brand::CHALK, LINE | DT_CENTER.0 | DT_END_ELLIPSIS.0, 0);
                draw_button(dc, set_mic_next_rect(), ">", p.fonts.small_button, p.hover == Some(Hit::SetMicDevNext), ButtonKind::Secondary);
            }
            SettingsTab::Games => {
                draw_check_at(dc, PAD_X, SET_BODY_Y + 6, "Detect fullscreen games automatically", st.auto_detect_games, p.hover == Some(Hit::SetAutoDetect), p.fonts.meta);
                brand::draw_text(dc, "Allowlist — always record these apps", RECT { left: PAD_X, top: SET_BODY_Y + 42, right: 380, bottom: SET_BODY_Y + 64 }, brand::hgdi(p.fonts.button), brand::CHALK, LINE | DT_LEFT.0, 0);
                draw_button(dc, set_allow_add_rect(), "+ Add app", p.fonts.small_button, p.hover == Some(Hit::SetAllowAdd), ButtonKind::Secondary);
                draw_app_chips(dc, &st.allowlist, SET_BODY_Y + 72, "Empty — all fullscreen games are detected.", |i| p.hover == Some(Hit::SetAllowRemove(i)), p.fonts.micro);

                brand::draw_text(dc, "Blocklist — never record these apps", RECT { left: PAD_X, top: SET_BODY_Y + 160, right: 380, bottom: SET_BODY_Y + 182 }, brand::hgdi(p.fonts.button), brand::CHALK, LINE | DT_LEFT.0, 0);
                draw_button(dc, set_block_add_rect(), "+ Add app", p.fonts.small_button, p.hover == Some(Hit::SetBlockAdd), ButtonKind::Secondary);
                draw_app_chips(dc, &st.blocklist, SET_BODY_Y + 190, "Empty — no apps are blocked.", |i| p.hover == Some(Hit::SetBlockRemove(i)), p.fonts.micro);
            }
        }

        if let Some(err) = &st.error {
            brand::draw_text(
                dc,
                err,
                RECT { left: PAD_X, top: SET_ERROR_Y, right: SET_W - PAD_X, bottom: SET_ERROR_Y + 18 },
                brand::hgdi(p.fonts.micro),
                brand::VERMILION,
                LINE | DT_LEFT.0 | DT_END_ELLIPSIS.0,
                0,
            );
        }
        draw_button(dc, set_save_rect(), "Save changes", p.fonts.button, p.hover == Some(Hit::SettingsSave), ButtonKind::Primary);
        draw_button(dc, set_back_rect(), "Back", p.fonts.button, p.hover == Some(Hit::SettingsBack), ButtonKind::Secondary);
        let footer_top = p.height - FOOTER_H;
        brand::fill_rect(dc, RECT { left: PAD_X, top: footer_top, right: SET_W - PAD_X, bottom: footer_top + 1 }, brand::GRAPHITE);
        brand::draw_text(
            dc,
            "All settings live inside Alt+Z  ·  Save changes applies immediately",
            RECT { left: PAD_X, top: footer_top + 1, right: SET_W - PAD_X, bottom: p.height - 1 },
            brand::hgdi(p.fonts.micro),
            brand::MUTED,
            LINE | DT_LEFT.0,
            0,
        );
    }
}

// ---------------------------------------------------------------------------
// Window procedures & input handling
// ---------------------------------------------------------------------------

unsafe extern "system" fn video_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_SIZE => {
                let media = PANEL.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .and_then(|p| p.player.as_ref())
                        .map(|pl| pl.media.clone())
                });
                if let Some(m) = media {
                    let _ = m.UpdateVideo();
                }
                LRESULT(0)
            }
            WM_PAINT => {
                let media = PANEL.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .and_then(|p| p.player.as_ref())
                        .map(|pl| pl.media.clone())
                });
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetWindowRect(hwnd, &mut rc);
                brand::fill_rect(dc, button_rect(0, 0, (rc.right - rc.left).max(1), (rc.bottom - rc.top).max(1)), 0);
                let _ = EndPaint(hwnd, &ps);
                if let Some(m) = media {
                    let _ = m.UpdateVideo();
                }
                LRESULT(0)
            }
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_MOUSEMOVE => {
                note_activity();
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16;
                if delta != 0 {
                    note_activity();
                    adjust_volume(if delta > 0 { 0.05 } else { -0.05 });
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                video_click();
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

fn note_activity() {
    let info = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        let pl = p.player.as_mut()?;
        pl.last_activity = Instant::now();
        if !pl.overlay_visible {
            pl.overlay_visible = true;
            Some((p.hwnd, pl.overlay))
        } else {
            None
        }
    });
    if let Some((hwnd, overlay)) = info {
        unsafe {
            let _ = ShowWindow(overlay, SW_SHOWNOACTIVATE);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

fn hide_idle_overlay() {
    let hide = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        let pl = p.player.as_mut()?;
        if pl.overlay_visible
            && pl.playing
            && !p.seeking
            && !p.vol_dragging
            && pl.last_activity.elapsed() >= Duration::from_millis(IDLE_HIDE_MS)
        {
            pl.overlay_visible = false;
            pl.seek_hover_x = None;
            p.hover = None;
            Some((p.hwnd, pl.overlay))
        } else {
            None
        }
    });
    if let Some((hwnd, overlay)) = hide {
        unsafe {
            let _ = ShowWindow(overlay, SW_HIDE);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

unsafe fn poll_drags(hwnd: HWND) {
    unsafe {
        let (seeking, vol_dragging) = PANEL.with(|slot| {
            slot.borrow()
                .as_ref()
                .map(|p| (p.seeking, p.vol_dragging))
                .unwrap_or((false, false))
        });
        if !seeking && !vol_dragging {
            return;
        }
        if GetAsyncKeyState(VK_LBUTTON.0 as i32) >= 0 {
            PANEL.with(|slot| {
                if let Some(p) = slot.borrow_mut().as_mut() {
                    p.seeking = false;
                    p.vol_dragging = false;
                }
            });
            invalidate_panel(hwnd);
            return;
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = ScreenToClient(hwnd, &mut pt);
        if seeking {
            seek_at_x(pt.x);
        } else if vol_dragging {
            set_volume_at_x(pt.x);
        }
    }
}

fn panel_hwnd() -> Option<HWND> {
    PANEL.with(|slot| slot.borrow().as_ref().map(|p| p.hwnd))
}

fn overlay_to_panel(hwnd: HWND, lparam: LPARAM) -> (i32, i32) {
    let (x, y) = lparam_xy(lparam);
    let mut pt = POINT { x, y };
    unsafe {
        let _ = ClientToScreen(hwnd, &mut pt);
        if let Some(panel) = panel_hwnd() {
            let _ = ScreenToClient(panel, &mut pt);
        }
    }
    (pt.x, pt.y)
}

fn handle_mouse_move(x: i32, y: i32) {
    let (seeking, vol_dragging) = PANEL.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|p| (p.seeking, p.vol_dragging))
            .unwrap_or((false, false))
    });
    if seeking {
        if unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } < 0 {
            seek_at_x(x);
        } else {
            PANEL.with(|slot| {
                if let Some(p) = slot.borrow_mut().as_mut() {
                    p.seeking = false;
                }
            });
            unsafe { update_hover(x, y) };
        }
    } else if vol_dragging {
        if unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } < 0 {
            set_volume_at_x(x);
        } else {
            PANEL.with(|slot| {
                if let Some(p) = slot.borrow_mut().as_mut() {
                    p.vol_dragging = false;
                }
            });
            unsafe { update_hover(x, y) };
        }
    } else {
        unsafe { update_hover(x, y) };
    }
}

fn handle_lbutton_down(hwnd: HWND, x: i32, y: i32) {
    if !panel_inside(x, y) {
        close();
        return;
    }
    let drag_kind = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        p.player.as_ref()?;
        match hit_in_panel(p, x, y) {
            Some(Hit::PlayerSeek) => {
                p.seeking = true;
                p.hover = Some(Hit::PlayerSeek);
                Some(Hit::PlayerSeek)
            }
            Some(Hit::PlayerVolBar) => {
                p.vol_dragging = true;
                p.hover = Some(Hit::PlayerVolBar);
                Some(Hit::PlayerVolBar)
            }
            _ => None,
        }
    });
    match drag_kind {
        Some(Hit::PlayerSeek) => seek_at_x(x),
        Some(Hit::PlayerVolBar) => set_volume_at_x(x),
        _ => {}
    }
    invalidate_panel(hwnd);
}

fn handle_lbutton_up(hwnd: HWND, x: i32, y: i32) {
    let (was_seeking, was_vol) = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(p) = guard.as_mut() else {
            return (false, false);
        };
        let s = p.seeking;
        let v = p.vol_dragging;
        p.seeking = false;
        p.vol_dragging = false;
        (s, v)
    });
    if was_seeking {
        seek_at_x(x);
        return;
    }
    if was_vol {
        set_volume_at_x(x);
        return;
    }
    if !panel_inside(x, y) {
        close();
        return;
    }
    let hit = PANEL.with(|slot| slot.borrow().as_ref().and_then(|p| hit_in_panel(p, x, y)));
    if let Some(hit) = hit {
        unsafe { activate(hwnd, hit) };
    }
}

fn video_click() {
    let was_drag = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(p) = guard.as_mut() else {
            return false;
        };
        let d = p.seeking || p.vol_dragging;
        p.seeking = false;
        p.vol_dragging = false;
        d
    });
    if was_drag {
        return;
    }
    note_activity();
    toggle_playback();
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_PAINT => {
                // Content comes from UpdateLayeredWindow; never call BeginPaint
                // on an ULW layered window or subsequent updates fail with 0x8007001F.
                let _ = ValidateRect(Some(hwnd), None);
                LRESULT(0)
            }
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_SETCURSOR => {
                if let Ok(cursor) = LoadCursorW(None, IDC_ARROW) {
                    SetCursor(Some(cursor));
                }
                LRESULT(1)
            }
            WM_MOUSEMOVE => {
                let (x, y) = overlay_to_panel(hwnd, lparam);
                note_activity();
                handle_mouse_move(x, y);
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16;
                if delta != 0 {
                    note_activity();
                    adjust_volume(if delta > 0 { 0.05 } else { -0.05 });
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = overlay_to_panel(hwnd, lparam);
                note_activity();
                if let Some(panel) = panel_hwnd() {
                    handle_lbutton_down(panel, x, y);
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let (x, y) = overlay_to_panel(hwnd, lparam);
                note_activity();
                if let Some(panel) = panel_hwnd() {
                    handle_lbutton_up(panel, x, y);
                }
                LRESULT(0)
            }
            WM_RBUTTONDOWN => {
                close();
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

fn apply_capture_outcome() {
    let outcome = CAPTURE_OUTCOME.lock().ok().and_then(|mut slot| slot.take());
    let Some(outcome) = outcome else {
        return;
    };
    let hwnd = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        let st = p.settings.as_mut()?;
        match outcome {
            CaptureOutcome::Label(label) => {
                match st.capture {
                    Some(HotkeyField::Save) => st.save_hotkey = label,
                    Some(HotkeyField::Record) => st.record_hotkey = label,
                    Some(HotkeyField::Menu) => st.menu_hotkey = label,
                    None => {}
                }
                st.capture = None;
                st.error = None;
            }
            CaptureOutcome::Cancel => {
                st.capture = None;
                st.error = None;
            }
            CaptureOutcome::Invalid => {
                st.error = Some("Add a modifier key, like Alt or Ctrl.".to_string());
            }
        }
        Some(p.hwnd)
    });
    if let Some(hwnd) = hwnd {
        invalidate_panel(hwnd);
    }
}

unsafe fn close_on_outside_click(hwnd: HWND) {
    if DIALOG_OPEN.load(Ordering::SeqCst) {
        return;
    }
    unsafe {
        let down = |vk: i32| GetAsyncKeyState(vk) < 0;
        if !(down(VK_LBUTTON.0 as i32) || down(VK_RBUTTON.0 as i32) || down(VK_MBUTTON.0 as i32)) {
            return;
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc).is_ok()
            && (pt.x < rc.left || pt.x >= rc.right || pt.y < rc.top || pt.y >= rc.bottom)
        {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

unsafe extern "system" fn panel_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                paint_panel(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_SETCURSOR => {
                if let Ok(cursor) = LoadCursorW(None, IDC_ARROW) {
                    SetCursor(Some(cursor));
                }
                LRESULT(1)
            }
            WM_TIMER if wparam.0 == TIMER_OUTSIDE => {
                close_on_outside_click(hwnd);
                poll_player();
                hide_idle_overlay();
                poll_drags(hwnd);
                LRESULT(0)
            }
            WM_APP_PANEL_CAPTURE => {
                apply_capture_outcome();
                LRESULT(0)
            }
            WM_APP_PANEL_ESCAPE => {
                let in_fullscreen = PANEL.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .and_then(|p| p.player.as_ref())
                        .is_some_and(|pl| pl.fullscreen)
                });
                if in_fullscreen {
                    toggle_fullscreen();
                } else {
                    close();
                }
                LRESULT(0)
            }
            WM_APP_PANEL_KEY => {
                dispatch_player_key(hwnd, wparam.0 as u32);
                LRESULT(0)
            }
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_MOUSEMOVE => {
                let (x, y) = lparam_xy(lparam);
                note_activity();
                handle_mouse_move(x, y);
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16;
                if delta != 0 {
                    let is_player = PANEL.with(|s| s.borrow().as_ref().map(|p| p.player.is_some()).unwrap_or(false));
                    if is_player {
                        note_activity();
                        adjust_volume(if delta > 0 { 0.05 } else { -0.05 });
                    } else {
                        scroll_rows(if delta > 0 { -1 } else { 1 });
                    }
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = lparam_xy(lparam);
                note_activity();
                handle_lbutton_down(hwnd, x, y);
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let (x, y) = lparam_xy(lparam);
                handle_lbutton_up(hwnd, x, y);
                LRESULT(0)
            }
            WM_RBUTTONDOWN => {
                close();
                LRESULT(0)
            }
            WM_CLOSE => {
                stop_player();
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                cleanup();
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

// ---------------------------------------------------------------------------
// Clip scanning and labels
// ---------------------------------------------------------------------------

struct ClipEntry {
    path: PathBuf,
    name: String,
    game: String,
    size: u64,
    modified: Option<SystemTime>,
}

fn rows_from_dir(dir: &Path) -> Vec<Row> {
    scan_clips(dir)
        .into_iter()
        .map(|e| Row {
            path: e.path,
            title: e.name,
            meta: format!(
                "{}  ·  {}  ·  {}",
                e.game,
                size_label(e.size),
                time_label(e.modified)
            ),
            game: e.game,
        })
        .collect()
}

fn scan_clips(dir: &Path) -> Vec<ClipEntry> {
    let mut out: Vec<ClipEntry> = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let folder = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Ok(sub) = std::fs::read_dir(&path) {
                for child in sub.flatten() {
                    push_clip(&mut out, child.path(), &folder);
                }
            }
        } else {
            push_clip(&mut out, path, "Desktop");
        }
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.modified));
    out
}

fn push_clip(out: &mut Vec<ClipEntry>, path: PathBuf, game: &str) {
    let is_mp4 = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("mp4"))
        .unwrap_or(false);
    if !is_mp4 {
        return;
    }
    let Ok(meta) = std::fs::metadata(&path) else {
        return;
    };
    if !meta.is_file() {
        return;
    }
    let name = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    out.push(ClipEntry {
        path,
        name,
        game: game.to_string(),
        size: meta.len(),
        modified: meta.modified().ok(),
    });
}

fn size_label(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    }
}

fn time_label(t: Option<SystemTime>) -> String {
    let Some(t) = t else {
        return String::new();
    };
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
        + local_offset_secs();
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (_, month, day) = civil_from_days(days);
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month_name = MONTHS[(month - 1).clamp(0, 11) as usize];
    format!("{month_name} {day}, {:02}:{:02}", rem / 3600, (rem % 3600) / 60)
}

fn local_offset_secs() -> i64 {
    unsafe {
        let local = systime_to_unix(&GetLocalTime());
        let utc = systime_to_unix(&GetSystemTime());
        ((((local - utc) as f64) / 900.0).round() as i64) * 900
    }
}

fn systime_to_unix(st: &SYSTEMTIME) -> i64 {
    days_from_civil(st.wYear as i64, st.wMonth as i64, st.wDay as i64) * 86_400
        + st.wHour as i64 * 3600
        + st.wMinute as i64 * 60
        + st.wSecond as i64
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_conversion_round_trips() {
        for (y, m, d) in [(1970, 1, 1), (2000, 2, 29), (2026, 12, 25), (1999, 12, 31)] {
            let days = days_from_civil(y, m, d);
            assert_eq!(civil_from_days(days), (y, m, d));
        }
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(1970, 1, 2), 1);
    }

    #[test]
    fn scans_clips_from_game_folders_and_desktop() {
        let dir = std::env::temp_dir().join(format!("ringclip-panel-test-{}", std::process::id()));
        let game = dir.join("Valorant");
        std::fs::create_dir_all(&game).unwrap();
        let desktop = dir.join("ringclip_desktop.mp4");
        let in_game = game.join("ringclip_game.mp4");
        let other = game.join("notes.txt");
        std::fs::write(&desktop, b"x").unwrap();
        std::fs::write(&in_game, b"xx").unwrap();
        std::fs::write(&other, b"x").unwrap();
        let clips = scan_clips(&dir);
        assert_eq!(clips.len(), 2);
        assert!(clips.iter().any(|c| c.game == "Valorant"));
        assert!(clips.iter().any(|c| c.game == "Desktop"));
        for i in 0..12 {
            std::fs::write(game.join(format!("clip_{i}.mp4")), b"x").unwrap();
        }
        assert_eq!(scan_clips(&dir).len(), 14);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn paging_clamps_the_first_visible_row() {
        assert_eq!(max_top(0), 0);
        assert_eq!(max_top(5), 0);
        assert_eq!(max_top(8), 0);
        assert_eq!(max_top(9), 1);
        assert_eq!(max_top(100), 92);
    }

    #[test]
    fn player_overlay_layout_is_clean_and_non_overlapping() {
        let normal = player_layout(PLAYER_W, PLAYER_H, false);
        assert_eq!(normal.video.right - normal.video.left, 640);
        assert_eq!(normal.video.bottom - normal.video.top, 360);
        assert_eq!(normal.footer_top, Some(PLAYER_H - FOOTER_H));
        let full = player_layout(1600, 900, true);
        assert!(full.footer_top.is_none());
        assert_eq!(full.video.right - full.video.left, 1600);
        assert_eq!(full.video.bottom - full.video.top, 900);
        for (video, is_full) in [(normal.video, false), (full.video, true)] {
            let ov = overlay_layout(video, is_full);
            assert!(ov.band.top >= video.top && ov.band.bottom == video.bottom);
            assert!(ov.seek.left >= ov.band.left && ov.seek.right <= ov.band.right);
            assert!(ov.seek.bottom < ov.toggle.top);
            assert!(ov.prev.right < ov.toggle.left);
            assert!(ov.toggle.right < ov.next.left);
            assert!(ov.next.right < ov.mute.left);
            assert!(ov.mute.right <= ov.vol_bar.left);
            assert!(ov.vol_bar.right < ov.time.left);
            assert!(ov.time.right <= ov.back.left);
            assert!(ov.back.right < ov.full.left);
            assert!(ov.full.right <= ov.band.right);
        }
    }

    #[test]
    fn time_format_reads_minutes_and_hours() {
        assert_eq!(fmt_time(0), "0:00");
        assert_eq!(fmt_time(125_000_000), "0:12");
        assert_eq!(fmt_time(615_000_000), "1:01");
        assert_eq!(fmt_time(37_250_000_000), "1:02:05");
    }

    #[test]
    fn labels_are_readable() {
        assert_eq!(size_label(1_048_576), "1.0 MB");
        assert_eq!(size_label(512 * 1024), "512 KB");
    }

    #[test]
    fn layered_overlay_updates_without_error() {
        unsafe {
            let hinstance = GetModuleHandleW(None).unwrap();
            let class_name = wide(OVERLAY_CLASS);
            OVERLAY_CLASS_ONCE.call_once(|| {
                let _ = register_class(pcwstr(&class_name), Some(overlay_proc), hinstance, -1);
            });
            let parent = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                pcwstr(&class_name),
                w!("test-parent"),
                WS_POPUP,
                100,
                100,
                680,
                508,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
            .unwrap();
            let overlay = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                pcwstr(&class_name),
                w!("test-overlay"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                Some(parent),
                None,
                Some(hinstance.into()),
                None,
            )
            .unwrap();
            let fonts = PanelFonts::create();
            let video = player_layout(PLAYER_W, PLAYER_H, false).video;
            let layout = overlay_layout(video, false);
            let frame = OverlayFrame {
                parent,
                overlay,
                layout,
                fullscreen: false,
                playing: true,
                muted: false,
                pos: 50_000_000,
                dur: 120_000_000,
                trim_in: None,
                trim_out: None,
                volume: 0.75,
                seeking: false,
                vol_dragging: false,
                seek_hover_x: Some(video.left + 120),
                hover: Some(Hit::PlayerSeek),
                font_small: fonts.small_button,
                font_micro: fonts.micro,
            };
            // Verify UpdateLayeredWindow succeeds directly with the exact parameters used at runtime.
            let bw = layout.band.right - layout.band.left;
            let bh = layout.band.bottom - layout.band.top;
            let screen = GetDC(None);
            let mem = CreateCompatibleDC(Some(screen));
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: bw,
                    biHeight: -bh,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let bmp = CreateDIBSection(Some(screen), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            std::ptr::write_bytes(bits as *mut u8, 0, (bw as usize) * (bh as usize) * 4);
            let old = SelectObject(mem, HGDIOBJ(bmp.0));
            draw_overlay_controls(mem, &frame, layout.band.left, layout.band.top);
            let _ = GdiFlush();
            let pixels = bits as *mut u8;
            let mut drawn_pixels = 0usize;
            for i in 0..((bw as usize) * (bh as usize)) {
                let p = pixels.add(i * 4);
                if *p != 0 || *p.add(1) != 0 || *p.add(2) != 0 {
                    *p.add(3) = 255;
                    drawn_pixels += 1;
                }
            }
            assert!(drawn_pixels > 500, "expected controls to be drawn, got {drawn_pixels} pixels");
            let size = SIZE { cx: bw, cy: bh };
            let src = POINT { x: 0, y: 0 };
            let dst = POINT { x: 100 + layout.band.left, y: 100 + layout.band.top };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let res = UpdateLayeredWindow(
                overlay,
                Some(screen),
                Some(&dst),
                Some(&size),
                Some(mem),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
            assert!(res.is_ok(), "UpdateLayeredWindow failed: {:?}", res.err());
            SelectObject(mem, old);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DeleteObject(HGDIOBJ(mem.0));
            ReleaseDC(None, screen);
            let _ = DestroyWindow(overlay);
            let _ = DestroyWindow(parent);
            fonts.delete();
        }
    }
}
