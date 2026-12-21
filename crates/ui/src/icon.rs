//! Application icon, drawn once at startup into a 32x32 ARGB bitmap.
//!
//! No image files or resources are needed: the pixels are computed in a small
//! pure function, then handed to `CreateIconIndirect`. The icon is created on
//! first use and lives for the lifetime of the process (about 4 KiB).

use std::sync::OnceLock;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, GetDC, ReleaseDC,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};
use windows::core::BOOL;

const SIZE: usize = 32;

static ICON: OnceLock<isize> = OnceLock::new();

/// Returns the ringclip icon, creating it on first use.
pub fn app_icon() -> HICON {
    HICON(*ICON.get_or_init(|| create_icon().map(|h| h.0 as isize).unwrap_or(0)) as *mut _)
}

/// Distance-like test for a rounded square centered in the 32x32 canvas.
fn inside_rounded(x: f32, y: f32, half: f32, radius: f32) -> bool {
    let qx = (x - 16.0).abs() - (half - radius);
    let qy = (y - 16.0).abs() - (half - radius);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let inside = qx.max(qy).min(0.0);
    outside + inside - radius <= 0.0
}

/// Color of one supersample point as premultiplied RGB in 0..255.
fn sample(x: f32, y: f32) -> [f32; 3] {
    if !inside_rounded(x, y, 16.0, 7.0) {
        return [0.0; 3];
    }
    // Dark slate background with a slight top-to-bottom gradient.
    let t = (y / 32.0).clamp(0.0, 1.0);
    let mut c = [
        44.0 + (26.0 - 44.0) * t, // R
        58.0 + (36.0 - 58.0) * t, // G
        82.0 + (54.0 - 82.0) * t, // B
    ];
    let d = ((x - 16.0).powi(2) + (y - 16.0).powi(2)).sqrt();
    // White ring.
    if (6.6..=10.6).contains(&d) {
        c = [245.0, 247.0, 250.0];
    }
    // Red record dot in the middle.
    if d <= 3.1 {
        c = [239.0, 68.0, 68.0];
    }
    c
}

/// Fills `out` with premultiplied BGRA pixels (4x4 supersampling).
fn render(out: &mut [u32; SIZE * SIZE]) {
    const SUB: usize = 4;
    let inv = 1.0 / (SUB * SUB) as f32;
    for py in 0..SIZE {
        for px in 0..SIZE {
            let mut r = 0.0f32;
            let mut g = 0.0f32;
            let mut b = 0.0f32;
            let mut a = 0.0f32;
            for sy in 0..SUB {
                for sx in 0..SUB {
                    let x = px as f32 + (sx as f32 + 0.5) / SUB as f32;
                    let y = py as f32 + (sy as f32 + 0.5) / SUB as f32;
                    if !inside_rounded(x, y, 16.0, 7.0) {
                        continue;
                    }
                    let c = sample(x, y);
                    r += c[0];
                    g += c[1];
                    b += c[2];
                    a += 1.0;
                }
            }
            r *= inv;
            g *= inv;
            b *= inv;
            let alpha = ((a * inv) * 255.0 + 0.5) as u32;
            let rb = (r + 0.5).min(255.0) as u32;
            let gb = (g + 0.5).min(255.0) as u32;
            let bb = (b + 0.5).min(255.0) as u32;
            out[py * SIZE + px] = (alpha << 24) | (rb << 16) | (gb << 8) | bb;
        }
    }
}

fn create_icon() -> Option<HICON> {
    let mut pixels = [0u32; SIZE * SIZE];
    render(&mut pixels);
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
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u32, pixels.len());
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
    fn icon_pixels_are_drawn() {
        let mut px = [0u32; SIZE * SIZE];
        render(&mut px);
        // Center is the opaque red dot, the corners stay transparent.
        assert_eq!(px[16 * SIZE + 16] >> 24, 255);
        assert!(px[16 * SIZE + 16] & 0xFF < 100); // blue channel low = red pixel
        assert_eq!(px[0] >> 24, 0);
        assert_eq!(px[SIZE * SIZE - 1] >> 24, 0);
        // Optional dump for a visual check (32-bit BMP, top-down).
        if let Some(path) = std::env::var_os("RINGCLIP_DUMP_ICON") {
            let mut bmp = Vec::with_capacity(54 + pixels_len(&px) * 4);
            bmp.extend_from_slice(b"BM");
            bmp.extend_from_slice(&((54 + px.len() * 4) as u32).to_le_bytes());
            bmp.extend_from_slice(&[0u8; 4]);
            bmp.extend_from_slice(&54u32.to_le_bytes());
            bmp.extend_from_slice(&40u32.to_le_bytes());
            bmp.extend_from_slice(&(SIZE as i32).to_le_bytes());
            bmp.extend_from_slice(&(-(SIZE as i32)).to_le_bytes());
            bmp.extend_from_slice(&1u16.to_le_bytes());
            bmp.extend_from_slice(&32u16.to_le_bytes());
            bmp.extend_from_slice(&[0u8; 24]);
            for p in &px {
                bmp.extend_from_slice(&p.to_le_bytes());
            }
            let _ = std::fs::write(path, bmp);
        }
    }

    fn pixels_len(px: &[u32; SIZE * SIZE]) -> usize {
        px.len()
    }
}
