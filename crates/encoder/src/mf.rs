//! Media Foundation bootstrap and helpers shared by the video and audio encoders.

use ringclip_core::VideoCodec;
use std::sync::OnceLock;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::{GUID, PWSTR, w};

/// Starts Media Foundation once per process and joins the MTA. Calling this
/// from any thread is safe; COM initialization is repeated per calling thread
/// by the encoder constructors (it is idempotent inside the MTA).
pub fn ensure_mf() -> Result<(), String> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    let result = INIT.get_or_init(|| unsafe {
        // mfplat.dll is delay-loaded by the bindings; probe it first so a
        // Windows "N" install without the Media Feature Pack fails cleanly.
        if LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).is_err() {
            return Err("mfplat.dll is missing (Media Foundation is not installed)".into());
        }
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.is_err() && hr != RPC_E_CHANGED_MODE {
            return Err(format!("CoInitializeEx failed: 0x{:08X}", hr.0 as u32));
        }
        MFStartup(MF_VERSION, MFSTARTUP_LITE)
            .map_err(|e| format!("MFStartup failed: {}", fmt_err(&e)))?;
        Ok(())
    });
    match result {
        Ok(()) => Ok(()),
        Err(e) => Err(e.clone()),
    }
}

/// Joins the MTA on the calling thread (for encoders created on a worker thread).
pub fn ensure_thread_mta() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

/// Formats a Windows error with its HRESULT code.
pub fn fmt_err(e: &windows::core::Error) -> String {
    format!("{e} (0x{:08X})", e.code().0 as u32)
}

/// Media Foundation output subtype for a video codec.
pub fn output_subtype(codec: VideoCodec) -> GUID {
    if codec.is_hevc() {
        MFVideoFormat_HEVC
    } else {
        MFVideoFormat_H264
    }
}

/// Lists hardware video encoder MFTs that accept NV12 and produce `codec`.
/// Only MFTs registered as hardware are returned, so software encoders can
/// never appear in this list.
pub fn hardware_activates(codec: VideoCodec) -> Vec<IMFActivate> {
    unsafe {
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: output_subtype(codec),
        };
        let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        if let Err(e) = MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input),
            Some(&output),
            &mut list,
            &mut count,
        ) {
            tracing::debug!(?codec, error = %fmt_err(&e), "MFTEnumEx(video encoder) failed");
            return Vec::new();
        }
        if list.is_null() {
            return Vec::new();
        }
        let acts: Vec<IMFActivate> = std::slice::from_raw_parts_mut(list, count as usize)
            .iter_mut()
            .filter_map(Option::take)
            .collect();
        CoTaskMemFree(Some(list as *const _));
        acts
    }
}

/// Friendly name of an activate object (for logs and diagnostics).
pub fn friendly_name(activate: &IMFActivate) -> String {
    unsafe {
        let mut p = PWSTR::null();
        let mut len = 0u32;
        if activate
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut p, &mut len)
            .is_ok()
            && !p.is_null()
        {
            let s = p.to_string().unwrap_or_default();
            CoTaskMemFree(Some(p.0 as *const _));
            if !s.is_empty() {
                return s;
            }
        }
    }
    "Media Foundation hardware encoder".into()
}

/// Builds a `VT_UI4` VARIANT for `ICodecAPI::SetValue`.
pub fn variant_u32(value: u32) -> windows::Win32::System::Variant::VARIANT {
    use windows::Win32::System::Variant::*;
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: value },
            }),
        },
    }
}

/// Builds a `VT_BOOL` VARIANT for `ICodecAPI::SetValue`.
pub fn variant_bool(value: bool) -> windows::Win32::System::Variant::VARIANT {
    use windows::Win32::Foundation::VARIANT_BOOL;
    use windows::Win32::System::Variant::*;
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    boolVal: VARIANT_BOOL(if value { -1 } else { 0 }),
                },
            }),
        },
    }
}

/// Sets a UI4 codec property; returns false when the encoder rejects it.
pub fn codecapi_set_u32(api: &ICodecAPI, key: &GUID, value: u32) -> bool {
    unsafe { api.SetValue(key, &variant_u32(value)).is_ok() }
}

/// Sets a BOOL codec property; returns false when the encoder rejects it.
pub fn codecapi_set_bool(api: &ICodecAPI, key: &GUID, value: bool) -> bool {
    unsafe { api.SetValue(key, &variant_bool(value)).is_ok() }
}

/// Allocates an output sample when the MFT does not provide its own.
pub unsafe fn make_output_sample(size: u32, alignment: u32) -> windows::core::Result<IMFSample> {
    unsafe {
        let len = size.max(1024);
        let buffer = if alignment > 1 {
            MFCreateAlignedMemoryBuffer(len, alignment.next_power_of_two() - 1)?
        } else {
            MFCreateMemoryBuffer(len)?
        };
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        Ok(sample)
    }
}

/// Copies the bytes of a sample's contiguous buffer into a new `Vec`.
pub unsafe fn sample_bytes(sample: &IMFSample) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let buffer = if sample.GetBufferCount().unwrap_or(0) == 1 {
            sample.GetBufferByIndex(0)?
        } else {
            sample.ConvertToContiguousBuffer()?
        };
        let mut ptr: *mut u8 = std::ptr::null_mut();
        let mut len = 0u32;
        buffer.Lock(&mut ptr, None, Some(&mut len))?;
        let bytes = if ptr.is_null() || len == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(ptr, len as usize).to_vec()
        };
        buffer.Unlock()?;
        Ok(bytes)
    }
}

/// Codec API key `CODECAPI_AVEncCommonMaxBitRate`: not present in the windows
/// crate bindings, defined here from codecapi.h.
pub const CODECAPI_AVENC_COMMON_MAX_BITRATE: GUID =
    GUID::from_u128(0x9651eae4_39b9_4ebf_85ef_d7f444ec7465);
