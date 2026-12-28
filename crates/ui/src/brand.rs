//! NOXES studio brand tokens for every ringclip surface.
//!
//! Source: `NOXES-AI-Design-Guidelines.md` and the approved "Worlds in Motion"
//! exports. Paper `#E2DCCE`, Deep Ink `#111315` and Vermilion `#E83708` are the
//! approved foundations; Carbon, Graphite Line, Chalk and Ash are the approved
//! functional neutrals. Vermilion is a signal: primary actions, active markers
//! and meaningful emphasis only.
//!
//! The approved typefaces are Barlow Condensed (editorial display) and Inter
//! (product UI). Both are open-source (SIL OFL) and are embedded in the binary
//! so the app looks the same on machines where they are not installed.

use std::sync::OnceLock;
use windows::Win32::Foundation::{COLORREF, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    AddFontMemResourceEx, CLEARTYPE_QUALITY, CreateFontIndirectW, CreateRoundRectRgn,
    CreateSolidBrush, DEFAULT_CHARSET, DRAW_TEXT_FORMAT, DT_LEFT, DT_RIGHT, DeleteObject, DrawTextW,
    FillRect, FillRgn,
    GetTextExtentPoint32W, LOGFONTW, SelectObject, SetBkMode, SetTextCharacterExtra, SetTextColor,
    HDC, HGDIOBJ, TRANSPARENT,
};

// ---------------------------------------------------------------------------
// Color tokens (Win32 COLORREF is 0x00BBGGRR)
// ---------------------------------------------------------------------------

/// Dark canvas, headings, primary text.
pub(crate) const DEEP_INK: u32 = 0x0015_1311; // #111315
/// Raised surface on Deep Ink.
pub(crate) const CARBON: u32 = 0x0026_2320; // #202326
/// Hover surface on dark UI (Carbon, one step lighter).
pub(crate) const CARBON_HOVER: u32 = 0x0031_2E2B; // #2B2E31
/// Borders and dividers on dark surfaces.
pub(crate) const GRAPHITE: u32 = 0x0048_4541; // #414548
/// Subtle internal hairline for list row separators and soft rules.
pub(crate) const DIVIDER: u32 = 0x002B_2825; // #25282B
/// Light canvas and editorial panels.
#[allow(dead_code)]
pub(crate) const PAPER: u32 = 0x00CE_DCE2; // #E2DCCE
/// Bright panel and text on dark surfaces.
pub(crate) const CHALK: u32 = 0x00E9_F1F4; // #F4F1E9
/// Secondary text on Paper.
#[allow(dead_code)]
pub(crate) const ASH: u32 = 0x005F_6668; // #68665F
/// Secondary text on Deep Ink (proposed extension: Ash is too dark on dark).
pub(crate) const MUTED: u32 = 0x009A_978F; // #8F979A
/// Brand signal: primary actions, active markers, emphasis.
pub(crate) const VERMILION: u32 = 0x0008_37E8; // #E83708
/// Hover/pressed state of a Vermilion action.
pub(crate) const VERMILION_DEEP: u32 = 0x0006_2EC4; // #C42E06
/// Disabled text and marks on dark UI.
pub(crate) const DISABLED: u32 = 0x006E_6C66; // #666C6E

// ---------------------------------------------------------------------------
// Typography
// ---------------------------------------------------------------------------

/// Font family role. Display faces are Barlow Condensed; product faces Inter.
#[derive(Clone, Copy)]
pub(crate) enum Face {
    Regular,
    Medium,
    SemiBold,
    DisplayBold,
}

const FONT_DATA: [&[u8]; 4] = [
    include_bytes!("../assets/fonts/Inter-Regular.ttf"),
    include_bytes!("../assets/fonts/Inter-Medium.ttf"),
    include_bytes!("../assets/fonts/Inter-SemiBold.ttf"),
    include_bytes!("../assets/fonts/BarlowCondensed-Bold.ttf"),
];

/// True when the embedded Inter and Barlow Condensed faces are available to GDI.
fn fonts_loaded() -> bool {
    static READY: OnceLock<bool> = OnceLock::new();
    *READY.get_or_init(|| unsafe {
        let mut any = false;
        for data in FONT_DATA {
            let count = 0u32;
            let handle = AddFontMemResourceEx(
                data.as_ptr() as *const std::ffi::c_void,
                data.len() as u32,
                None,
                &raw const count,
            );
            if !handle.0.is_null() && count > 0 {
                any = true;
            }
        }
        if !any {
            tracing::warn!("embedded brand fonts could not be loaded; using system fallbacks");
        }
        any
    })
}

/// Creates a brand font of the given pixel height. The caller owns the HFONT
/// and must delete it with `DeleteObject`.
pub(crate) unsafe fn font(face: Face, px: i32) -> isize {
    // GDI resolves "Inter Medium" and "Inter SemiBold" as their own families
    // (Regular weight), so each weight maps to its own face name.
    let (name, weight) = if fonts_loaded() {
        match face {
            Face::Regular => ("Inter", 400),
            Face::Medium => ("Inter Medium", 400),
            Face::SemiBold => ("Inter SemiBold", 400),
            Face::DisplayBold => ("Barlow Condensed", 700),
        }
    } else {
        match face {
            Face::Regular => ("Segoe UI", 400),
            Face::Medium => ("Segoe UI", 500),
            Face::SemiBold => ("Segoe UI Semibold", 600),
            Face::DisplayBold => ("Bahnschrift", 700),
        }
    };
    let mut lf = LOGFONTW {
        lfHeight: -px.abs(),
        lfWeight: weight,
        lfCharSet: DEFAULT_CHARSET,
        lfQuality: CLEARTYPE_QUALITY,
        ..Default::default()
    };
    for (slot, unit) in lf.lfFaceName.iter_mut().zip(name.encode_utf16()) {
        *slot = unit;
    }
    unsafe { CreateFontIndirectW(&lf).0 as isize }
}

/// Wraps a raw font handle as an HGDIOBJ.
pub(crate) fn hgdi(raw: isize) -> HGDIOBJ {
    HGDIOBJ(raw as *mut _)
}

// ---------------------------------------------------------------------------
// Drawing helpers shared by the panel, toast and settings window
// ---------------------------------------------------------------------------

/// Fills a rectangle with a solid color.
pub(crate) unsafe fn fill_rect(dc: HDC, rect: RECT, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(COLORREF(color));
        FillRect(dc, &rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

/// Fills a rounded rectangle with a solid color. `radius` is in pixels.
pub(crate) unsafe fn fill_round(dc: HDC, rect: RECT, color: u32, radius: i32) {
    if radius <= 0 {
        unsafe { fill_rect(dc, rect, color) };
        return;
    }
    unsafe {
        let rgn = CreateRoundRectRgn(
            rect.left,
            rect.top,
            rect.right + 1,
            rect.bottom + 1,
            radius * 2,
            radius * 2,
        );
        let brush = CreateSolidBrush(COLORREF(color));
        let _ = FillRgn(dc, rgn, brush);
        let _ = DeleteObject(brush.into());
        let _ = DeleteObject(rgn.into());
    }
}

/// Draws a pixel-aligned border inside `rect`.
pub(crate) unsafe fn frame(dc: HDC, rect: RECT, color: u32, thickness: i32) {
    unsafe {
        fill_rect(
            dc,
            RECT {
                left: rect.left,
                top: rect.top,
                right: rect.right,
                bottom: rect.top + thickness,
            },
            color,
        );
        fill_rect(
            dc,
            RECT {
                left: rect.left,
                top: rect.bottom - thickness,
                right: rect.right,
                bottom: rect.bottom,
            },
            color,
        );
        fill_rect(
            dc,
            RECT {
                left: rect.left,
                top: rect.top + thickness,
                right: rect.left + thickness,
                bottom: rect.bottom - thickness,
            },
            color,
        );
        fill_rect(
            dc,
            RECT {
                left: rect.right - thickness,
                top: rect.top + thickness,
                right: rect.right,
                bottom: rect.bottom - thickness,
            },
            color,
        );
    }
}

/// Draws a surface with an optional 1 px border. Corners are softly squared
/// (2-8 px) to match the NOXES geometry rules.
pub(crate) unsafe fn plate(
    dc: HDC,
    rect: RECT,
    bg: u32,
    border: Option<u32>,
    radius: i32,
) {
    match border {
        Some(line) => {
            unsafe {
                fill_round(dc, rect, line, radius);
                let inner = RECT {
                    left: rect.left + 1,
                    top: rect.top + 1,
                    right: rect.right - 1,
                    bottom: rect.bottom - 1,
                };
                fill_round(dc, inner, bg, (radius - 1).max(0));
            }
        }
        None => unsafe { fill_round(dc, rect, bg, radius) },
    }
}

/// Draws one line (or wrapped block) of text. `tracking` adds letter spacing in
/// pixels and is used for uppercase eyebrows and labels.
pub(crate) unsafe fn draw_text(
    dc: HDC,
    text: &str,
    mut rect: RECT,
    font: HGDIOBJ,
    color: u32,
    flags: u32,
    tracking: i32,
) {
    unsafe {
        let old = SelectObject(dc, font);
        let _ = SetBkMode(dc, TRANSPARENT);
        let _ = SetTextColor(dc, COLORREF(color));
        let prev = SetTextCharacterExtra(dc, tracking);
        let mut units: Vec<u16> = text.encode_utf16().collect();
        if !units.is_empty() {
            // DrawTextW measures right-aligned text without the extra letter
            // spacing, so tracked text overflows and clips at the right edge.
            // Measure with spacing applied and place the text ourselves.
            if tracking != 0 && (flags & DT_RIGHT.0) != 0 {
                let mut size = SIZE::default();
                if GetTextExtentPoint32W(dc, &units, &mut size).as_bool() {
                    rect.left = rect.right - size.cx;
                }
                let left_flags = (flags & !DT_RIGHT.0) | DT_LEFT.0;
                DrawTextW(dc, &mut units, &mut rect, DRAW_TEXT_FORMAT(left_flags));
            } else {
                DrawTextW(dc, &mut units, &mut rect, DRAW_TEXT_FORMAT(flags));
            }
        }
        if prev >= 0 {
            let _ = SetTextCharacterExtra(dc, prev);
        }
        SelectObject(dc, old);
    }
}

/// Width and height in pixels of `text` in the given font.
pub(crate) unsafe fn text_extent(dc: HDC, text: &str, font: HGDIOBJ) -> (i32, i32) {
    unsafe {
        let units: Vec<u16> = text.encode_utf16().collect();
        if units.is_empty() {
            return (0, 0);
        }
        let old = SelectObject(dc, font);
        let mut size = SIZE::default();
        let ok = GetTextExtentPoint32W(dc, &units, &mut size).as_bool();
        SelectObject(dc, old);
        if ok { (size.cx, size.cy) } else { (0, 0) }
    }
}
