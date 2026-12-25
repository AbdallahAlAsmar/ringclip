//! In-game clip menu (Alt+Z): a topmost Win32 panel created on demand.
//!
//! Styled with the NOXES studio brand: Deep Ink canvas, Carbon surfaces,
//! Graphite hairlines, Vermilion signal accents, Barlow Condensed headings and
//! Inter interface text. Vermilion marks the primary action (Save clip) and
//! the active row; danger actions keep explicit wording ("Delete").
//!
//! The panel window, its fonts and the clip list exist only while the menu is
//! open. On close the window is destroyed, the GDI objects are deleted and
//! the working set is trimmed, so a closed menu costs no RAM and no CPU.
//!
//! The panel never takes focus (`WS_EX_NOACTIVATE`), so opening it over a
//! game keeps the game in the foreground and the replay buffer keeps running.
//! It closes on Esc, on Alt+Z again, or on a click outside the panel.

use crate::brand::{self, Face};
use crate::{MenuAction, UiShared, pcwstr, register_class, shared_from, wide};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SYSTEMTIME, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BitBlt, BeginPaint, COLOR_WINDOW, CreateCompatibleBitmap, CreateCompatibleDC, DT_CENTER,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DeleteObject,
    EndPaint, GetMonitorInfoW, HGDIOBJ, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromWindow, PAINTSTRUCT, SRCCOPY, SelectObject, HDC,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, GetForegroundWindow,
    GetWindowRect, GWLP_USERDATA, HWND_TOPMOST, IDC_ARROW, IsWindow, LoadCursorW, MA_NOACTIVATE,
    PostMessageW, SW_SHOWNOACTIVATE, SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SetCursor, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, WM_CLOSE,
    WM_DESTROY, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
    WM_PAINT, WM_RBUTTONDOWN, WM_SETCURSOR, WM_TIMER, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

const PANEL_CLASS: &str = "RingClipClipMenu";
const MAX_ROWS: usize = 8;
/// Timer that watches for clicks outside the panel (no mouse capture is used).
const TIMER_OUTSIDE: usize = 2;
const OUTSIDE_POLL_MS: u32 = 40;

// Geometry (pixels, at 96 DPI). 4 px base spacing.
const W: i32 = 448;
const PAD_X: i32 = 20;
const TOP_RULE: i32 = 2;
const EYEBROW_Y: i32 = 16;
const EYEBROW_H: i32 = 16;
const TITLE_Y: i32 = 32;
const TITLE_H: i32 = 38;
const TOOLBAR_Y: i32 = 84;
const BTN_H: i32 = 36;
const BTN_GAP: i32 = 8;
const ROWS_TOP: i32 = 136;
const ROW_H: i32 = 62;
const EMPTY_H: i32 = 82;
const FOOTER_H: i32 = 38;
const INDEX_W: i32 = 34;
const ROW_BTN_W: i32 = 58;
const ROW_BTN_H: i32 = 26;
const ROW_BTN_GAP: i32 = 6;
const RADIUS: i32 = 3;

static CLASS_ONCE: Once = Once::new();
static PANEL_HWND: AtomicIsize = AtomicIsize::new(0);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    Save,
    Record,
    Folder,
    Settings,
    Play(usize),
    RowFolder(usize),
    Delete(usize),
}

struct Row {
    path: PathBuf,
    title: String,
    meta: String,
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
                title: brand::font(Face::DisplayBold, 30),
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

struct Panel {
    hwnd: HWND,
    dir: PathBuf,
    rows: Vec<Row>,
    hover: Option<Hit>,
    fonts: PanelFonts,
    height: i32,
    hotkey: String,
}

thread_local! {
    static PANEL: RefCell<Option<Panel>> = const { RefCell::new(None) };
}

/// Opens the clip menu, or closes it when it is already open.
pub(crate) fn toggle(shared: &mut UiShared) {
    if is_open() {
        close();
    } else {
        open_panel(shared);
    }
}

/// True while the clip menu window exists.
pub(crate) fn is_open() -> bool {
    PANEL.with(|slot| slot.borrow().is_some())
}

/// Asks the UI thread to close the menu (thread-safe). Used for Esc, which the
/// non-activating panel does not receive itself.
pub(crate) fn request_close() {
    let raw = PANEL_HWND.load(Ordering::SeqCst);
    if raw != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(raw as *mut _)), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

/// Closes and destroys the menu window, if open. Must run on the UI thread.
pub(crate) fn close() {
    let raw = PANEL_HWND.swap(0, Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    unsafe {
        let hwnd = HWND(raw as *mut _);
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = DestroyWindow(hwnd);
        }
    }
}

fn open_panel(shared: &mut UiShared) {
    unsafe {
        let dir = shared.config.output_path();
        let rows = rows_from_dir(&dir, MAX_ROWS);
        let height = panel_height(rows.len());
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
        let (x, y) = panel_position(height);
        let hwnd = match CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            pcwstr(&class_name),
            w!("ringclip-clips"),
            WS_POPUP,
            x,
            y,
            W,
            height,
            None,
            None,
            Some(hinstance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(error = %e, "cannot create the clip menu window");
                return;
            }
        };
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, shared as *mut UiShared as isize);
        let fonts = PanelFonts::create();
        let hotkey = shared.config.hotkey.clone();
        PANEL.with(|slot| {
            *slot.borrow_mut() = Some(Panel {
                hwnd,
                dir,
                rows,
                hover: None,
                fonts,
                height,
                hotkey,
            });
        });
        PANEL_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            x,
            y,
            W,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        // No mouse capture: it made the cursor show busy and blocked
        // click-away over games. A small timer checks for outside clicks.
        SetTimer(Some(hwnd), TIMER_OUTSIDE, OUTSIDE_POLL_MS, None);
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
}

fn panel_height(rows: usize) -> i32 {
    let list_h = if rows == 0 {
        EMPTY_H
    } else {
        rows as i32 * ROW_H
    };
    ROWS_TOP + list_h + FOOTER_H
}

fn panel_position(height: i32) -> (i32, i32) {
    unsafe {
        let fg = GetForegroundWindow();
        let monitor = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let rc = info.rcMonitor;
            let x = (rc.right - W - 16).max(rc.left);
            let y = (rc.top + ((rc.bottom - rc.top) - height) / 2).max(rc.top + 8);
            (x, y)
        } else {
            (16, 16)
        }
    }
}

fn toolbar_width() -> i32 {
    (W - 2 * PAD_X - 3 * BTN_GAP) / 4
}

fn toolbar_rect(i: usize) -> RECT {
    let bw = toolbar_width();
    let x = PAD_X + i as i32 * (bw + BTN_GAP);
    RECT {
        left: x,
        top: TOOLBAR_Y,
        right: x + bw,
        bottom: TOOLBAR_Y + BTN_H,
    }
}

fn row_delete_rect(i: usize) -> RECT {
    let y0 = ROWS_TOP + i as i32 * ROW_H;
    RECT {
        left: W - PAD_X - ROW_BTN_W,
        top: y0 + 18,
        right: W - PAD_X,
        bottom: y0 + 18 + ROW_BTN_H,
    }
}

fn row_folder_rect(i: usize) -> RECT {
    let del = row_delete_rect(i);
    RECT {
        left: del.left - ROW_BTN_GAP - ROW_BTN_W,
        top: del.top,
        right: del.left - ROW_BTN_GAP,
        bottom: del.bottom,
    }
}

fn in_rect(r: RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn hit_test(x: i32, y: i32, rows: usize) -> Option<Hit> {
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
    for i in 0..rows {
        let y0 = ROWS_TOP + i as i32 * ROW_H;
        if y >= y0 && y < y0 + ROW_H {
            if in_rect(row_delete_rect(i), x, y) {
                return Some(Hit::Delete(i));
            }
            if in_rect(row_folder_rect(i), x, y) {
                return Some(Hit::RowFolder(i));
            }
            return Some(Hit::Play(i));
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
        Some(p) => x >= 0 && y >= 0 && x < W && y < p.height,
        None => false,
    })
}

unsafe fn update_hover(x: i32, y: i32) {
    let (changed, hwnd) = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let Some(p) = guard.as_mut() else {
            return (false, None);
        };
        let inside = x >= 0 && y >= 0 && x < W && y < p.height;
        let hit = if inside {
            hit_test(x, y, p.rows.len())
        } else {
            None
        };
        if p.hover == hit {
            (false, None)
        } else {
            p.hover = hit;
            (true, Some(p.hwnd))
        }
    });
    if changed {
        if let Some(hwnd) = hwnd {
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
    }
}

fn row_path(i: usize) -> Option<PathBuf> {
    PANEL.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|p| p.rows.get(i))
            .map(|r| r.path.clone())
    })
}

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
            Hit::Settings => {
                let shared = shared_from(hwnd);
                close();
                if let Some(shared) = shared {
                    crate::settings::open_settings_window(shared);
                }
            }
            Hit::Play(i) => {
                let path = row_path(i);
                close();
                if let Some(path) = path {
                    shell_open(&path);
                }
            }
            Hit::RowFolder(i) => {
                let path = row_path(i);
                if let Some(path) = path {
                    reveal_in_explorer(&path);
                }
                close();
            }
            Hit::Delete(i) => {
                if let Some(path) = row_path(i) {
                    if let Err(e) = std::fs::remove_file(&path) {
                        tracing::warn!(path = %path.display(), error = %e, "cannot delete clip");
                    }
                }
                rescan();
            }
        }
    }
}

/// Re-reads the clips folder after a delete and resizes the panel if needed.
fn rescan() {
    let info = PANEL.with(|slot| {
        let mut guard = slot.borrow_mut();
        let p = guard.as_mut()?;
        p.rows = rows_from_dir(&p.dir, MAX_ROWS);
        let height = panel_height(p.rows.len());
        let resized = height != p.height;
        p.height = height;
        p.hover = None;
        Some((p.hwnd, height, resized))
    });
    if let Some((hwnd, height, resized)) = info {
        unsafe {
            if resized {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    W,
                    height,
                    SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            let _ = InvalidateRect(Some(hwnd), None, true);
        }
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
    PANEL.with(|slot| {
        if let Some(p) = slot.borrow_mut().take() {
            unsafe {
                p.fonts.delete();
            }
        }
    });
    PANEL_HWND.store(0, Ordering::SeqCst);
    // Give the freed menu pages back to Windows right away.
    unsafe {
        let _ = K32EmptyWorkingSet(GetCurrentProcess());
    }
}

// ---------------------------------------------------------------------------
// Painting
// ---------------------------------------------------------------------------

/// Text flags: single line, vertical centring, no mnemonic prefix.
const LINE: u32 = DT_SINGLELINE.0 | DT_VCENTER.0 | DT_NOPREFIX.0;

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

#[derive(Clone, Copy)]
enum ButtonKind {
    Primary,
    Secondary,
    Danger,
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
            let w = W;
            let h = p.height;
            // Draw into an off-screen bitmap and copy it once to the screen,
            // so hover changes never flash or rebuild the whole panel.
            let screen = dc;
            let mem = CreateCompatibleDC(Some(screen));
            let bmp = CreateCompatibleBitmap(screen, w, h);
            let old_bmp = SelectObject(mem, HGDIOBJ(bmp.0));
            let dc = mem;
            // Deep Ink canvas with a 1 px Graphite Line frame.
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
            // Vermilion signal rule on the top edge.
            brand::fill_rect(
                dc,
                RECT {
                    left: 1,
                    top: 1,
                    right: w - 1,
                    bottom: TOP_RULE + 1,
                },
                brand::VERMILION,
            );

            // Header eyebrow: vermilion square + "NOXES / RINGCLIP".
            brand::fill_rect(
                dc,
                RECT {
                    left: PAD_X,
                    top: EYEBROW_Y + 5,
                    right: PAD_X + 6,
                    bottom: EYEBROW_Y + 11,
                },
                brand::VERMILION,
            );
            brand::draw_text(
                dc,
                "NOXES  /  RINGCLIP",
                RECT {
                    left: PAD_X + 14,
                    top: EYEBROW_Y,
                    right: w - PAD_X,
                    bottom: EYEBROW_Y + EYEBROW_H,
                },
                brand::hgdi(p.fonts.eyebrow),
                brand::MUTED,
                LINE | DT_LEFT.0,
                2,
            );
            let count = format!("{:02} CLIPS", p.rows.len());
            brand::draw_text(
                dc,
                &count,
                RECT {
                    left: w / 2,
                    top: EYEBROW_Y,
                    right: w - PAD_X,
                    bottom: EYEBROW_Y + EYEBROW_H,
                },
                brand::hgdi(p.fonts.eyebrow),
                brand::MUTED,
                LINE | DT_RIGHT.0,
                2,
            );

            // Editorial display heading in Barlow Condensed.
            brand::draw_text(
                dc,
                "RECENT CLIPS",
                RECT {
                    left: PAD_X,
                    top: TITLE_Y,
                    right: w - PAD_X,
                    bottom: TITLE_Y + TITLE_H,
                },
                brand::hgdi(p.fonts.title),
                brand::CHALK,
                LINE | DT_LEFT.0,
                1,
            );

            // Toolbar: one primary action, three secondary actions.
            const LABELS: [&str; 4] = ["Save clip", "Record", "Folder", "Settings"];
            for (i, label) in LABELS.iter().enumerate() {
                let hit = match i {
                    0 => Hit::Save,
                    1 => Hit::Record,
                    2 => Hit::Folder,
                    _ => Hit::Settings,
                };
                let kind = if i == 0 {
                    ButtonKind::Primary
                } else {
                    ButtonKind::Secondary
                };
                draw_button(
                    dc,
                    toolbar_rect(i),
                    label,
                    p.fonts.button,
                    p.hover == Some(hit),
                    kind,
                );
            }

            // Clip rows or the empty state.
            if p.rows.is_empty() {
                brand::draw_text(
                    dc,
                    "NO CLIPS YET",
                    RECT {
                        left: PAD_X,
                        top: ROWS_TOP + 14,
                        right: w - PAD_X,
                        bottom: ROWS_TOP + 42,
                    },
                    brand::hgdi(p.fonts.title),
                    brand::CHALK,
                    LINE | DT_CENTER.0,
                    1,
                );
                let hint = if p.hotkey.is_empty() {
                    "Save a replay to see it here.".to_string()
                } else {
                    format!("Press {} to save a replay.", p.hotkey)
                };
                brand::draw_text(
                    dc,
                    &hint,
                    RECT {
                        left: PAD_X,
                        top: ROWS_TOP + 44,
                        right: w - PAD_X,
                        bottom: ROWS_TOP + 62,
                    },
                    brand::hgdi(p.fonts.meta),
                    brand::MUTED,
                    LINE | DT_CENTER.0,
                    0,
                );
            } else {
                for (i, row) in p.rows.iter().enumerate() {
                    let y0 = ROWS_TOP + i as i32 * ROW_H;
                    let row_hover = matches!(
                        p.hover,
                        Some(Hit::Play(j) | Hit::RowFolder(j) | Hit::Delete(j)) if j == i
                    );
                    if row_hover {
                        brand::fill_rect(
                            dc,
                            RECT {
                                left: 1,
                                top: y0,
                                right: w - 1,
                                bottom: y0 + ROW_H,
                            },
                            brand::CARBON,
                        );
                        // Active marker: vermilion bar on the left edge.
                        brand::fill_rect(
                            dc,
                            RECT {
                                left: 1,
                                top: y0,
                                right: 4,
                                bottom: y0 + ROW_H,
                            },
                            brand::VERMILION,
                        );
                    }
                    let index = format!("{:02}", i + 1);
                    brand::draw_text(
                        dc,
                        &index,
                        RECT {
                            left: PAD_X,
                            top: y0 + 10,
                            right: PAD_X + INDEX_W - 2,
                            bottom: y0 + 31,
                        },
                        brand::hgdi(p.fonts.index),
                        if row_hover {
                            brand::VERMILION
                        } else {
                            brand::MUTED
                        },
                        (DT_LEFT | DT_SINGLELINE | DT_NOPREFIX).0,
                        1,
                    );
                    let title_right = row_folder_rect(i).left - 10;
                    brand::draw_text(
                        dc,
                        &row.title,
                        RECT {
                            left: PAD_X + INDEX_W,
                            top: y0 + 10,
                            right: title_right,
                            bottom: y0 + 29,
                        },
                        brand::hgdi(p.fonts.row_title),
                        brand::CHALK,
                        (DT_LEFT | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0,
                        0,
                    );
                    brand::draw_text(
                        dc,
                        &row.meta,
                        RECT {
                            left: PAD_X + INDEX_W,
                            top: y0 + 31,
                            right: title_right,
                            bottom: y0 + 47,
                        },
                        brand::hgdi(p.fonts.meta),
                        brand::MUTED,
                        (DT_LEFT | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0,
                        0,
                    );
                    draw_button(
                        dc,
                        row_folder_rect(i),
                        "Folder",
                        p.fonts.small_button,
                        p.hover == Some(Hit::RowFolder(i)),
                        ButtonKind::Secondary,
                    );
                    draw_button(
                        dc,
                        row_delete_rect(i),
                        "Delete",
                        p.fonts.small_button,
                        p.hover == Some(Hit::Delete(i)),
                        ButtonKind::Danger,
                    );
                    // Graphite divider between rows.
                    let sep_y = y0 + ROW_H - 1;
                    brand::fill_rect(
                        dc,
                        RECT {
                            left: PAD_X,
                            top: sep_y,
                            right: w - PAD_X,
                            bottom: sep_y + 1,
                        },
                        brand::GRAPHITE,
                    );
                }
            }

            // Footer with a top hairline and a tracked micro hint.
            let footer_top = h - FOOTER_H;
            brand::fill_rect(
                dc,
                RECT {
                    left: PAD_X,
                    top: footer_top,
                    right: w - PAD_X,
                    bottom: footer_top + 1,
                },
                brand::GRAPHITE,
            );
            brand::draw_text(
                dc,
                "Click a clip to play",
                RECT {
                    left: PAD_X,
                    top: footer_top + 1,
                    right: w / 2,
                    bottom: h - 1,
                },
                brand::hgdi(p.fonts.micro),
                brand::MUTED,
                LINE | DT_LEFT.0,
                0,
            );
            brand::draw_text(
                dc,
                "ESC  /  ALT+Z  CLOSE",
                RECT {
                    left: w / 2,
                    top: footer_top + 1,
                    right: w - PAD_X,
                    bottom: h - 1,
                },
                brand::hgdi(p.fonts.eyebrow),
                brand::MUTED,
                LINE | DT_RIGHT.0,
                1,
            );
            let _ = BitBlt(screen, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);
            SelectObject(mem, old_bmp);
            let _ = DeleteObject(HGDIOBJ(bmp.0));
            let _ = DeleteObject(HGDIOBJ(mem.0));
        });
        let _ = EndPaint(hwnd, &ps);
    }
}

/// Closes the panel when a mouse button goes down outside its window. Runs on
/// a small timer only while the panel is open (no mouse capture, no hooks).
unsafe fn close_on_outside_click(hwnd: HWND) {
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

unsafe extern "system" fn panel_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                paint_panel(hwnd);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_SETCURSOR => {
                // Always show the normal arrow over the menu.
                if let Ok(cursor) = LoadCursorW(None, IDC_ARROW) {
                    SetCursor(Some(cursor));
                }
                LRESULT(1)
            }
            WM_TIMER if wparam.0 == TIMER_OUTSIDE => {
                close_on_outside_click(hwnd);
                LRESULT(0)
            }
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_MOUSEMOVE => {
                let (x, y) = lparam_xy(lparam);
                update_hover(x, y);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let (x, y) = lparam_xy(lparam);
                if !panel_inside(x, y) {
                    close();
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let (x, y) = lparam_xy(lparam);
                if !panel_inside(x, y) {
                    close();
                    return LRESULT(0);
                }
                let rows = PANEL.with(|slot| {
                    slot.borrow()
                        .as_ref()
                        .map(|p| p.rows.len())
                        .unwrap_or(0)
                });
                if let Some(hit) = hit_test(x, y, rows) {
                    activate(hwnd, hit);
                }
                LRESULT(0)
            }
            WM_RBUTTONDOWN => {
                close();
                LRESULT(0)
            }
            WM_CLOSE => {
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

fn rows_from_dir(dir: &Path, max: usize) -> Vec<Row> {
    scan_clips(dir, max)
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
        })
        .collect()
}

/// Finds the newest `.mp4` clips in the clips folder and its game subfolders.
fn scan_clips(dir: &Path, max: usize) -> Vec<ClipEntry> {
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
    out.truncate(max);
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
    format!(
        "{month_name} {day}, {:02}:{:02}",
        rem / 3600,
        (rem % 3600) / 60
    )
}

/// Local time zone offset in seconds, rounded to 15 minutes.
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

/// Days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Gregorian (year, month, day) for days since 1970-01-01.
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
        for (y, m, d) in [
            (1970, 1, 1),
            (2000, 2, 29),
            (2026, 12, 25),
            (1999, 12, 31),
        ] {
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
        let clips = scan_clips(&dir, 8);
        assert_eq!(clips.len(), 2);
        let names: Vec<&str> = clips.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"ringclip_desktop"));
        assert!(names.contains(&"ringclip_game"));
        assert!(clips.iter().any(|c| c.game == "Valorant"));
        assert!(clips.iter().any(|c| c.game == "Desktop"));
        // Limit is respected.
        assert_eq!(scan_clips(&dir, 1).len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn labels_are_readable() {
        assert_eq!(size_label(1_048_576), "1.0 MB");
        assert_eq!(size_label(512 * 1024), "512 KB");
    }
}
