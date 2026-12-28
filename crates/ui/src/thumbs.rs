//! Cached Windows shell thumbnails for MP4 clips in the `Alt+Z` clip list.
//!
//! Uses `SHCreateItemFromParsingName` + `IShellItemImageFactory` so Windows
//! generates and caches the video frame preview using its built-in codecs with
//! zero extra dependencies.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, DeleteDC, DeleteObject, GetObjectW, HBITMAP, HDC, SelectObject,
    SetStretchBltMode, StretchBlt, BITMAP, HALFTONE, SRCCOPY,
};
use windows::Win32::UI::Shell::{IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_BIGGERSIZEOK, SIIGBF_THUMBNAILONLY};
use windows::core::PCWSTR;

const MAX_CACHE: usize = 48;

struct ThumbEntry {
    modified: Option<SystemTime>,
    hbmp: isize,
    w: i32,
    h: i32,
}

static CACHE: Mutex<Option<HashMap<PathBuf, ThumbEntry>>> = Mutex::new(None);

/// Draws the clip's cached thumbnail into `dst` (aspect-fill crop) and returns
/// `true` if a thumbnail bitmap was available.
pub(crate) unsafe fn draw_thumb(dc: HDC, path: &Path, dst_x: i32, dst_y: i32, dst_w: i32, dst_h: i32) -> bool {
    if dst_w <= 0 || dst_h <= 0 {
        return false;
    }
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    let entry = {
        let Ok(mut guard) = CACHE.lock() else {
            return false;
        };
        let map = guard.get_or_insert_with(HashMap::new);
        if let Some(existing) = map.get(path) {
            if existing.modified == modified {
                (existing.hbmp, existing.w, existing.h)
            } else {
                let old = map.remove(path);
                if let Some(o) = old {
                    if o.hbmp != 0 {
                        unsafe {
                            let _ = DeleteObject(HBITMAP(o.hbmp as *mut _).into());
                        }
                    }
                }
                let created = unsafe { fetch_shell_thumb(path, 128, 72) };
                if map.len() >= MAX_CACHE {
                    if let Some(k) = map.keys().next().cloned() {
                        if let Some(ev) = map.remove(&k) {
                            if ev.hbmp != 0 {
                                unsafe {
                                    let _ = DeleteObject(HBITMAP(ev.hbmp as *mut _).into());
                                }
                            }
                        }
                    }
                }
                let val = (created.0, created.1, created.2);
                map.insert(
                    path.to_path_buf(),
                    ThumbEntry {
                        modified,
                        hbmp: created.0,
                        w: created.1,
                        h: created.2,
                    },
                );
                val
            }
        } else {
            let created = unsafe { fetch_shell_thumb(path, 128, 72) };
            if map.len() >= MAX_CACHE {
                if let Some(k) = map.keys().next().cloned() {
                    if let Some(ev) = map.remove(&k) {
                        if ev.hbmp != 0 {
                            unsafe {
                                let _ = DeleteObject(HBITMAP(ev.hbmp as *mut _).into());
                            }
                        }
                    }
                }
            }
            let val = (created.0, created.1, created.2);
            map.insert(
                path.to_path_buf(),
                ThumbEntry {
                    modified,
                    hbmp: created.0,
                    w: created.1,
                    h: created.2,
                },
            );
            val
        }
    };
    let (raw, sw, sh) = entry;
    if raw == 0 || sw <= 0 || sh <= 0 {
        return false;
    }
    unsafe {
        let mem = CreateCompatibleDC(Some(dc));
        if mem.0.is_null() {
            return false;
        }
        let hbmp = HBITMAP(raw as *mut _);
        let old = SelectObject(mem, hbmp.into());
        if sw == dst_w && sh == dst_h {
            let _ = BitBlt(dc, dst_x, dst_y, dst_w, dst_h, Some(mem), 0, 0, SRCCOPY);
        } else {
            let _ = SetStretchBltMode(dc, HALFTONE);
            let _ = StretchBlt(
                dc, dst_x, dst_y, dst_w, dst_h, Some(mem), 0, 0, sw, sh, SRCCOPY,
            );
        }
        SelectObject(mem, old);
        let _ = DeleteDC(mem);
    }
    true
}

/// Drops a single cached entry after delete or rename.
pub(crate) fn evict(path: &Path) {
    if let Ok(mut guard) = CACHE.lock() {
        if let Some(map) = guard.as_mut() {
            if let Some(ev) = map.remove(path) {
                if ev.hbmp != 0 {
                    unsafe {
                        let _ = DeleteObject(HBITMAP(ev.hbmp as *mut _).into());
                    }
                }
            }
        }
    }
}

unsafe fn fetch_shell_thumb(path: &Path, req_w: i32, req_h: i32) -> (isize, i32, i32) {
    let wide: Vec<u16> = path
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let factory: Result<IShellItemImageFactory, _> =
        unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) };
    let Ok(factory) = factory else {
        return (0, 0, 0);
    };
    let size = SIZE {
        cx: req_w,
        cy: req_h,
    };
    let flags = SIIGBF_THUMBNAILONLY | SIIGBF_BIGGERSIZEOK;
    let Ok(hbmp) = (unsafe { factory.GetImage(size, flags) }) else {
        return (0, 0, 0);
    };
    if hbmp.0.is_null() {
        return (0, 0, 0);
    }
    let mut bm = BITMAP::default();
    let got = unsafe {
        GetObjectW(
            hbmp.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&raw mut bm).cast()),
        )
    };
    if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
        unsafe {
            let _ = DeleteObject(hbmp.into());
        }
        return (0, 0, 0);
    }
    (hbmp.0 as isize, bm.bmWidth, bm.bmHeight)
}
