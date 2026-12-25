//! Application icon: the approved NOXES studio desktop icon, embedded as
//! pre-scaled 32x32 pixels (see `icon_data.rs`).
//!
//! No image files or resources are needed at runtime. The bitmap is copied
//! into a device-independent bitmap and handed to `CreateIconIndirect`. The
//! icon is created on first use and lives for the lifetime of the process
//! (about 4 KiB).

use crate::icon_data::PIXELS;
use std::sync::OnceLock;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, GetDC, ReleaseDC,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};
use windows::core::BOOL;

const SIZE: usize = crate::icon_data::SIZE;

static ICON: OnceLock<isize> = OnceLock::new();

/// Returns the ringclip icon (NOXES studio mark), creating it on first use.
pub fn app_icon() -> HICON {
    HICON(*ICON.get_or_init(|| create_icon().map(|h| h.0 as isize).unwrap_or(0)) as *mut _)
}

fn create_icon() -> Option<HICON> {
    unsafe {
        let dc = GetDC(None);
        if dc.0.is_null() {
            return None;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: SIZE as i32,
                biHeight: -(SIZE as i32), // top-down rows
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let color =
            CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None::<HANDLE>, 0).ok();
        ReleaseDC(None, dc);
        let color = color?;
        if !bits.is_null() {
            std::ptr::copy_nonoverlapping(PIXELS.as_ptr(), bits as *mut u32, PIXELS.len());
        }
        // Empty AND mask: visibility comes from the alpha channel.
        let mask = CreateBitmap(SIZE as i32, SIZE as i32, 1, 1, None);
        let info = ICONINFO {
            fIcon: BOOL(1),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        };
        let icon = CreateIconIndirect(&info).ok();
        let _ = DeleteObject(mask.into());
        let _ = DeleteObject(color.into());
        icon
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_uses_studio_mark() {
        // Corners are transparent (rounded square), the centre is opaque and
        // vermilion (low blue channel, high red channel; BGRA order).
        assert_eq!(PIXELS[0] >> 24, 0);
        assert_eq!(PIXELS[SIZE * SIZE - 1] >> 24, 0);
        let centre = PIXELS[(SIZE / 2) * SIZE + SIZE / 2];
        assert_eq!(centre >> 24, 255);
        assert!((centre & 0xFF) < 0x60);
        assert!(((centre >> 16) & 0xFF) > 0xB0);
    }
}
