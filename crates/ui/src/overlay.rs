//! In-game topmost overlay toast and synthesized notification chime.
//!
//! Normal Windows tray balloons (`Shell_NotifyIconW` with `NIF_INFO`) are
//! suppressed by Windows Focus Assist / Do Not Disturb whenever a fullscreen
//! game is active, and the taskbar is hidden behind the game window. This
//! module adds a tiny click-through, non-activating topmost popup toast in the
//! top-right corner of the active monitor plus a soft in-memory PCM chime via
//! `winmm.dll!PlaySoundW` (so the user still gets immediate feedback even in
//! exclusive fullscreen games).

use crate::{NoticeKind, pcwstr, register_class, wide};
use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::{Once, OnceLock};
use std::time::Instant;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateFontIndirectW, CreateRoundRectRgn, CreateSolidBrush, DEFAULT_GUI_FONT,
    DT_CALCRECT, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_WORDBREAK,
    DeleteObject, DrawTextW, EndPaint, FillRect, FillRgn, GetStockObject, HGDIOBJ, InvalidateRect,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow, PAINTSTRUCT, SelectObject, SetBkMode,
    SetTextColor, SetWindowRgn, TRANSPARENT, GetMonitorInfoW,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetForegroundWindow, HWND_TOPMOST,
    KillTimer, MA_NOACTIVATE, NONCLIENTMETRICSW, SPI_GETNONCLIENTMETRICS,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SW_HIDE, SWP_NOACTIVATE, SWP_SHOWWINDOW,
    SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow, SystemParametersInfoW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WM_TIMER, HTTRANSPARENT, LWA_ALPHA,
};
use windows::core::{s, w};

const OVERLAY_CLASS: &str = "RingClipToastOverlay";
const TIMER_ANIM: usize = 1;
const ANIM_INTERVAL_MS: u32 = 16;
const MARGIN_PX: i32 = 24;
const MAX_WIDTH: i32 = 420;
const MIN_WIDTH: i32 = 250;
const PAD_X: i32 = 16;
const PAD_Y: i32 = 12;
const ACCENT_X: i32 = 6;
const ACCENT_W: i32 = 4;
const TEXT_LEFT: i32 = 20;
const LINE_GAP: i32 = 3;
const CORNER_RADIUS: i32 = 14;
const BAR_H: i32 = 6;
const BAR_GAP: i32 = 8;
const TARGET_ALPHA: f32 = 236.0;
const FADE_IN_SECS: f32 = 0.12;
const FADE_OUT_SECS: f32 = 0.30;

const SND_ASYNC: u32 = 0x0001;
const SND_NODEFAULT: u32 = 0x0002;
const SND_MEMORY: u32 = 0x0004;

static REGISTER_ONCE: Once = Once::new();

/// Optional progress bar at the bottom of the toast.
#[derive(Clone, Copy)]
enum Bar {
    None,
    Indeterminate,
    Determinate(f32),
}

struct ToastState {
    hwnd: HWND,
    title_font: isize,
    body_font: isize,
    kind: NoticeKind,
    title: String,
    body: String,
    width: i32,
    height: i32,
    title_h: i32,
    shown_at: Instant,
    hold_secs: f32,
    alpha: u8,
    visible: bool,
    in_hold: bool,
    sticky: bool,
    bar: Bar,
}

thread_local! {
    static OVERLAY: RefCell<Option<ToastState>> = const { RefCell::new(None) };
}

type PlaySoundFn = unsafe extern "system" fn(*const u16, *mut c_void, u32) -> i32;

static PLAY_SOUND: OnceLock<Option<PlaySoundFn>> = OnceLock::new();
static CHIME_INFO: OnceLock<Vec<u8>> = OnceLock::new();
static CHIME_WARN: OnceLock<Vec<u8>> = OnceLock::new();
static CHIME_ERR: OnceLock<Vec<u8>> = OnceLock::new();

/// Shows (or updates) the non-activating topmost overlay toast and plays a
/// short synthesized sound chime. Must be called on the UI thread.
pub(crate) fn show_toast(kind: NoticeKind, title: &str, body: &str) {
    play_chime(kind);
    let title = title.trim().to_string();
    let body = body.trim().to_string();
    OVERLAY.with(|slot| {
        if slot.borrow().is_none() {
            let Some(state) = create_overlay() else {
                return;
            };
            *slot.borrow_mut() = Some(state);
        }
        let mut slot_guard = slot.borrow_mut();
        let Some(state) = slot_guard.as_mut() else {
            return;
        };
        let was_visible = state.visible;
        state.kind = kind;
        state.title = title;
        state.body = body;
        state.sticky = false;
        state.bar = Bar::None;
        state.hold_secs = match kind {
            NoticeKind::Info => 2.8,
            NoticeKind::Warning | NoticeKind::Error => 4.2,
        };
        let (w, h, title_h) = measure_toast(state);
        state.width = w;
        state.height = h;
        state.title_h = title_h;
        let (x, y) = top_right_on_active_monitor(w);
        state.shown_at = Instant::now();
        // Skip fade-in flicker when replacing an already visible toast.
        state.alpha = if was_visible { TARGET_ALPHA as u8 } else { 12 };
        state.visible = true;
        state.in_hold = false;
        unsafe {
            let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, CORNER_RADIUS, CORNER_RADIUS);
            let _ = SetWindowRgn(state.hwnd, Some(rgn), true);
            let _ = SetLayeredWindowAttributes(state.hwnd, COLORREF(0), state.alpha, LWA_ALPHA);
            let _ = SetWindowPos(
                state.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = InvalidateRect(Some(state.hwnd), None, true);
            let _ = SetTimer(Some(state.hwnd), TIMER_ANIM, ANIM_INTERVAL_MS, None);
        }
    });
}

/// Shows or updates a sticky progress toast. `fraction` is 0.0..=1.0 for a
/// determinate bar, or `None` for an animated bar when the total is unknown.
/// Must be called on the UI thread.
pub(crate) fn show_progress(title: &str, body: &str, fraction: Option<f32>) {
    let title = title.trim().to_string();
    let body = body.trim().to_string();
    OVERLAY.with(|slot| {
        if slot.borrow().is_none() {
            let Some(state) = create_overlay() else {
                return;
            };
            *slot.borrow_mut() = Some(state);
        }
        let mut slot_guard = slot.borrow_mut();
        let Some(state) = slot_guard.as_mut() else {
            return;
        };
        let was_visible = state.visible;
        state.kind = NoticeKind::Info;
        state.title = title;
        state.body = body;
        state.sticky = true;
        state.bar = match fraction {
            Some(f) => Bar::Determinate(f.clamp(0.0, 1.0)),
            None => Bar::Indeterminate,
        };
        let (w, h, title_h) = measure_toast(state);
        let size_changed = w != state.width || h != state.height;
        state.width = w;
        state.height = h;
        state.title_h = title_h;
        let (x, y) = top_right_on_active_monitor(w);
        if !was_visible {
            state.shown_at = Instant::now();
            state.alpha = 12;
        }
        state.visible = true;
        state.in_hold = false;
        unsafe {
            if size_changed {
                let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, CORNER_RADIUS, CORNER_RADIUS);
                let _ = SetWindowRgn(state.hwnd, Some(rgn), true);
            }
            let _ = SetLayeredWindowAttributes(state.hwnd, COLORREF(0), state.alpha, LWA_ALPHA);
            let _ = SetWindowPos(
                state.hwnd,
                Some(HWND_TOPMOST),
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            let _ = InvalidateRect(Some(state.hwnd), None, true);
            let _ = SetTimer(Some(state.hwnd), TIMER_ANIM, ANIM_INTERVAL_MS, None);
        }
    });
}

/// Hides the sticky progress toast, if one is visible (UI thread).
pub(crate) fn clear_progress() {
    OVERLAY.with(|slot| {
        let mut guard = slot.borrow_mut();
        if let Some(state) = guard.as_mut() {
            if state.sticky {
                state.sticky = false;
                state.bar = Bar::None;
                state.visible = false;
                state.alpha = 0;
                unsafe {
                    let _ = KillTimer(Some(state.hwnd), TIMER_ANIM);
                    let _ = ShowWindow(state.hwnd, SW_HIDE);
                }
            }
        }
    });
}

/// Destroys the overlay window and frees its GDI resources (UI thread).
pub(crate) fn destroy() {
    OVERLAY.with(|slot| {
        if let Some(state) = slot.borrow_mut().take() {
            unsafe {
                let _ = KillTimer(Some(state.hwnd), TIMER_ANIM);
                let _ = DestroyWindow(state.hwnd);
                if state.title_font != 0 {
                    let _ = DeleteObject(HGDIOBJ(state.title_font as *mut _));
                }
                if state.body_font != 0 {
                    let _ = DeleteObject(HGDIOBJ(state.body_font as *mut _));
                }
            }
        }
    });
}

fn create_overlay() -> Option<ToastState> {
    unsafe {
        let hinstance = GetModuleHandleW(None).ok()?;
        let class_name = wide(OVERLAY_CLASS);
        REGISTER_ONCE.call_once(|| {
            let _ = register_class(pcwstr(&class_name), Some(overlay_proc), hinstance, 0);
        });
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            pcwstr(&class_name),
            w!("ringclip-toast"),
            WS_POPUP,
            0,
            0,
            MIN_WIDTH,
            64,
            None,
            None,
            Some(hinstance.into()),
            None,
        )
        .map_err(|e| {
            tracing::warn!(error = %e, "cannot create overlay toast window");
            e
        })
        .ok()?;
        let (title_font, body_font) = create_fonts();
        Some(ToastState {
            hwnd,
            title_font,
            body_font,
            kind: NoticeKind::Info,
            title: String::new(),
            body: String::new(),
            width: MIN_WIDTH,
            height: 64,
            title_h: 20,
            shown_at: Instant::now(),
            hold_secs: 2.8,
            alpha: 0,
            visible: false,
            in_hold: false,
            sticky: false,
            bar: Bar::None,
        })
    }
}

unsafe fn create_fonts() -> (isize, isize) {
    unsafe {
        let mut ncm = NONCLIENTMETRICSW {
            cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        if SystemParametersInfoW(
            SPI_GETNONCLIENTMETRICS,
            ncm.cbSize,
            Some(&mut ncm as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_err()
        {
            return (0, 0);
        }
        let mut body_lf = ncm.lfMessageFont;
        body_lf.lfHeight = if body_lf.lfHeight < 0 {
            (body_lf.lfHeight - 1).min(-12)
        } else {
            13
        };
        let mut title_lf = body_lf;
        title_lf.lfWeight = 600;
        title_lf.lfHeight = if title_lf.lfHeight < 0 {
            title_lf.lfHeight - 1
        } else {
            14
        };
        let title_font = CreateFontIndirectW(&title_lf).0 as isize;
        let body_font = CreateFontIndirectW(&body_lf).0 as isize;
        (title_font, body_font)
    }
}

fn measure_toast(state: &ToastState) -> (i32, i32, i32) {
    unsafe {
        let dc = windows::Win32::Graphics::Gdi::GetDC(Some(state.hwnd));
        if dc.0.is_null() {
            return (MIN_WIDTH, 64, 20);
        }
        let max_text_w = MAX_WIDTH - TEXT_LEFT - PAD_X;
        let title_h_font = font_or_default(state.title_font);
        let body_h_font = font_or_default(state.body_font);

        let old = SelectObject(dc, title_h_font);
        let mut title_rc = RECT {
            left: 0,
            top: 0,
            right: max_text_w,
            bottom: 0,
        };
        let mut title_w: Vec<u16> = state.title.encode_utf16().collect();
        if !title_w.is_empty() {
            DrawTextW(
                dc,
                &mut title_w,
                &mut title_rc,
                DT_CALCRECT | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
        }
        let title_text_w = (title_rc.right - title_rc.left).min(max_text_w);
        let title_h = (title_rc.bottom - title_rc.top).max(16);

        SelectObject(dc, body_h_font);
        let mut body_rc = RECT {
            left: 0,
            top: 0,
            right: max_text_w,
            bottom: 0,
        };
        let mut body_text_w = 0;
        let mut body_h = 0;
        if !state.body.is_empty() {
            let mut body_w: Vec<u16> = state.body.encode_utf16().collect();
            DrawTextW(
                dc,
                &mut body_w,
                &mut body_rc,
                DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX | DT_LEFT,
            );
            body_text_w = (body_rc.right - body_rc.left).min(max_text_w);
            // Cap to ~2 lines so very long errors never block much of the game.
            body_h = (body_rc.bottom - body_rc.top).clamp(14, 38);
        }
        SelectObject(dc, old);
        let _ = windows::Win32::Graphics::Gdi::ReleaseDC(Some(state.hwnd), dc);

        let width = (TEXT_LEFT + title_text_w.max(body_text_w) + PAD_X).clamp(MIN_WIDTH, MAX_WIDTH);
        let content_h = if body_h > 0 {
            title_h + LINE_GAP + body_h
        } else {
            title_h
        };
        let content_h = if matches!(state.bar, Bar::None) {
            content_h
        } else {
            content_h + BAR_GAP + BAR_H
        };
        let height = (PAD_Y * 2 + content_h).max(48);
        (width, height, title_h)
    }
}

unsafe fn font_or_default(raw: isize) -> HGDIOBJ {
    if raw != 0 {
        HGDIOBJ(raw as *mut _)
    } else {
        unsafe { GetStockObject(DEFAULT_GUI_FONT) }
    }
}

fn top_right_on_active_monitor(width: i32) -> (i32, i32) {
    unsafe {
        let fg = GetForegroundWindow();
        let monitor = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let rc = info.rcMonitor;
            (rc.right - width - MARGIN_PX, rc.top + MARGIN_PX)
        } else {
            (MARGIN_PX, MARGIN_PX)
        }
    }
}

fn accent_color(kind: NoticeKind) -> u32 {
    // Win32 COLORREF is 0x00BBGGRR.
    match kind {
        NoticeKind::Info => 0x00F8_BD38,    // #38BDF8 sky blue
        NoticeKind::Warning => 0x000B_9EF5, // #F59E0B amber
        NoticeKind::Error => 0x0044_44EF,   // #EF4444 red
    }
}

unsafe fn paint_overlay(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut ps);
        OVERLAY.with(|slot| {
            let guard = slot.borrow();
            let Some(state) = guard.as_ref() else {
                return;
            };
            let w = state.width;
            let h = state.height;
            // Subtle outer border brush, then inner dark slate surface.
            let border = CreateSolidBrush(COLORREF(0x0068_5042)); // #425068
            let full_rc = RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            };
            FillRect(dc, &full_rc, border);
            let _ = DeleteObject(border.into());

            let inner_rgn = CreateRoundRectRgn(1, 1, w, h, CORNER_RADIUS - 1, CORNER_RADIUS - 1);
            let bg = CreateSolidBrush(COLORREF(0x0022_1814)); // #141822 dark slate
            let _ = FillRgn(dc, inner_rgn, bg);
            let _ = DeleteObject(bg.into());
            let _ = DeleteObject(inner_rgn.into());

            // Accent pill on the left side.
            let accent_rgn = CreateRoundRectRgn(ACCENT_X, 11, ACCENT_X + ACCENT_W, h - 10, 4, 4);
            let accent = CreateSolidBrush(COLORREF(accent_color(state.kind)));
            let _ = FillRgn(dc, accent_rgn, accent);
            let _ = DeleteObject(accent.into());
            let _ = DeleteObject(accent_rgn.into());

            let _ = SetBkMode(dc, TRANSPARENT);
            let old = SelectObject(dc, font_or_default(state.title_font));
            let _ = SetTextColor(dc, COLORREF(0x00FC_FAF8)); // #F8FAFC
            let mut title_rc = RECT {
                left: TEXT_LEFT,
                top: PAD_Y,
                right: w - PAD_X,
                bottom: PAD_Y + state.title_h,
            };
            let mut title_w: Vec<u16> = state.title.encode_utf16().collect();
            if !title_w.is_empty() {
                DrawTextW(
                    dc,
                    &mut title_w,
                    &mut title_rc,
                    DT_SINGLELINE | DT_NOPREFIX | DT_LEFT | DT_END_ELLIPSIS,
                );
            }
            let text_bottom = if matches!(state.bar, Bar::None) {
                h - PAD_Y
            } else {
                h - PAD_Y - BAR_GAP - BAR_H
            };
            if !state.body.is_empty() {
                SelectObject(dc, font_or_default(state.body_font));
                let _ = SetTextColor(dc, COLORREF(0x00E1_D5CB)); // #CBD5E1
                let mut body_rc = RECT {
                    left: TEXT_LEFT,
                    top: title_rc.bottom + LINE_GAP,
                    right: w - PAD_X,
                    bottom: text_bottom,
                };
                let mut body_w: Vec<u16> = state.body.encode_utf16().collect();
                DrawTextW(
                    dc,
                    &mut body_w,
                    &mut body_rc,
                    DT_WORDBREAK | DT_NOPREFIX | DT_LEFT | DT_END_ELLIPSIS,
                );
            }
            SelectObject(dc, old);

            // Progress bar track and fill.
            match state.bar {
                Bar::None => {}
                Bar::Indeterminate | Bar::Determinate(_) => {
                    let x0 = TEXT_LEFT;
                    let x1 = w - PAD_X;
                    let y0 = h - PAD_Y - BAR_H;
                    let y1 = y0 + BAR_H;
                    let track_rgn = CreateRoundRectRgn(x0, y0, x1 + 1, y1 + 1, BAR_H, BAR_H);
                    let track = CreateSolidBrush(COLORREF(0x0046_342A)); // #2A3446
                    let _ = FillRgn(dc, track_rgn, track);
                    let _ = DeleteObject(track.into());
                    let _ = DeleteObject(track_rgn.into());
                    let track_w = (x1 - x0).max(1);
                    let (fx0, fx1) = match state.bar {
                        Bar::Determinate(f) => {
                            let fw = ((track_w as f32) * f.clamp(0.0, 1.0)).round() as i32;
                            (x0, x0 + fw)
                        }
                        Bar::Indeterminate => {
                            let block = (track_w / 3).max(BAR_H * 2);
                            let travel = (track_w - block).max(1);
                            let t = state.shown_at.elapsed().as_secs_f32();
                            let off = (travel as f32 * (t / 1.1).fract()) as i32;
                            (x0 + off, x0 + off + block)
                        }
                        Bar::None => (x0, x0),
                    };
                    if fx1 - fx0 >= 2 {
                        let fill_rgn = CreateRoundRectRgn(fx0, y0, fx1 + 1, y1 + 1, BAR_H, BAR_H);
                        let fill = CreateSolidBrush(COLORREF(accent_color(state.kind)));
                        let _ = FillRgn(dc, fill_rgn, fill);
                        let _ = DeleteObject(fill.into());
                        let _ = DeleteObject(fill_rgn.into());
                    }
                }
            }
        });
        let _ = EndPaint(hwnd, &ps);
    }
}

fn animation_step(hwnd: HWND) {
    OVERLAY.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(state) = guard.as_mut() else {
            return;
        };
        if !state.visible {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_ANIM);
            }
            return;
        }
        if state.sticky {
            // Progress toast: fade in, then stay visible until replaced or cleared.
            if state.alpha < TARGET_ALPHA as u8 {
                let t = state.shown_at.elapsed().as_secs_f32();
                let factor = (t / FADE_IN_SECS).clamp(0.0, 1.0);
                let alpha = (TARGET_ALPHA * factor).round().clamp(0.0, 255.0) as u8;
                if alpha != state.alpha {
                    state.alpha = alpha;
                    unsafe {
                        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
                    }
                }
            }
            match state.bar {
                Bar::Indeterminate => unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                },
                _ if state.alpha >= TARGET_ALPHA as u8 => unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_ANIM);
                },
                _ => {}
            }
            return;
        }
        let t = state.shown_at.elapsed().as_secs_f32();
        let fade_out_start = FADE_IN_SECS + state.hold_secs;
        let total = fade_out_start + FADE_OUT_SECS;
        if t >= total {
            state.visible = false;
            state.alpha = 0;
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_ANIM);
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            return;
        }
        let factor = if t < FADE_IN_SECS {
            (t / FADE_IN_SECS).clamp(0.0, 1.0)
        } else if t < fade_out_start {
            // Switch to a single wake-up for the remaining hold period (0 CPU while static).
            state.in_hold = true;
            let hold_ms = ((fade_out_start - t) * 1000.0).ceil().max(16.0) as u32;
            unsafe {
                let _ = SetTimer(Some(hwnd), TIMER_ANIM, hold_ms, None);
            }
            1.0
        } else {
            if state.in_hold {
                state.in_hold = false;
                unsafe {
                    let _ = SetTimer(Some(hwnd), TIMER_ANIM, ANIM_INTERVAL_MS, None);
                }
            }
            (1.0 - (t - fade_out_start) / FADE_OUT_SECS).clamp(0.0, 1.0)
        };
        let alpha = (TARGET_ALPHA * factor).round().clamp(0.0, 255.0) as u8;
        if alpha != state.alpha {
            state.alpha = alpha;
            unsafe {
                let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, LWA_ALPHA);
            }
        }
    });
}

unsafe extern "system" fn overlay_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_PAINT => {
                paint_overlay(hwnd);
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == TIMER_ANIM => {
                animation_step(hwnd);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

// ---------------------------------------------------------------------------
// Synthesized soft notification chimes (no external WAV files)
// ---------------------------------------------------------------------------

fn play_sound_fn() -> Option<PlaySoundFn> {
    *PLAY_SOUND.get_or_init(|| unsafe {
        let winmm = LoadLibraryExW(w!("winmm.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let proc = GetProcAddress(winmm, s!("PlaySoundW"))?;
        Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, PlaySoundFn>(proc))
    })
}

fn play_chime(kind: NoticeKind) {
    let Some(play_sound) = play_sound_fn() else {
        return;
    };
    let wav: &'static [u8] = match kind {
        NoticeKind::Info => CHIME_INFO.get_or_init(|| build_chime(&[(587.3, 0.065), (880.0, 0.11)])),
        NoticeKind::Warning => {
            CHIME_WARN.get_or_init(|| build_chime(&[(523.3, 0.085), (415.3, 0.12)]))
        }
        NoticeKind::Error => CHIME_ERR.get_or_init(|| build_chime(&[(329.6, 0.095), (261.6, 0.14)])),
    };
    unsafe {
        let _ = play_sound(
            wav.as_ptr() as *const u16,
            std::ptr::null_mut(),
            SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
        );
    }
}

/// Builds a 44.1 kHz 16-bit mono PCM WAV buffer containing soft sine notes.
fn build_chime(notes: &[(f32, f32)]) -> Vec<u8> {
    const RATE: u32 = 44_100;
    const AMPLITUDE: f32 = 0.16;
    let gap_samples = (RATE as f32 * 0.015) as usize;
    let mut pcm: Vec<i16> = Vec::new();
    for (idx, &(freq, secs)) in notes.iter().enumerate() {
        let len = (RATE as f32 * secs) as usize;
        let attack = (len / 10).max(1);
        for i in 0..len {
            let t = i as f32 / RATE as f32;
            let env = if i < attack {
                i as f32 / attack as f32
            } else {
                let tail = (i - attack) as f32 / (len - attack).max(1) as f32;
                (1.0 - tail) * (1.0 - tail)
            };
            let s = (2.0 * std::f32::consts::PI * freq * t).sin() * env * AMPLITUDE;
            pcm.push((s.clamp(-1.0, 1.0) * 32767.0) as i16);
        }
        if idx + 1 < notes.len() {
            pcm.resize(pcm.len() + gap_samples, 0);
        }
    }
    let data_bytes = (pcm.len() * 2) as u32;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // audio format = PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // channels = 1
    wav.extend_from_slice(&RATE.to_le_bytes());
    wav.extend_from_slice(&(RATE * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for s in pcm {
        wav.extend_from_slice(&s.to_le_bytes());
    }
    wav
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_valid_pcm_wav_chime() {
        let wav = build_chime(&[(587.3, 0.06), (880.0, 0.09)]);
        assert!(wav.len() > 44);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(&wav[36..40], b"data");
        let riff_size = u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize;
        let data_size = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
        assert_eq!(riff_size + 8, wav.len());
        assert_eq!(data_size + 44, wav.len());
        assert!(data_size > 10_000);
    }
}
