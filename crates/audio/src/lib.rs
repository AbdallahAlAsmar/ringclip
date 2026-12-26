//! WASAPI audio capture.
//!
//! * [`AudioSource::Loopback`]: system / game audio from the default render
//!   endpoint in loopback mode.
//! * [`AudioSource::Microphone`]: the default capture endpoint, or a chosen
//!   capture endpoint (see [`list_microphones`]).
//!
//! Capture runs in the endpoint's shared-mode mix format (32-bit float or
//! 16-bit PCM); more than two channels are folded down to the first two
//! (front left / front right). Every packet keeps the driver's QPC position,
//! so the encoder and muxer can align audio with video from the same clock.

pub mod mixer;

pub use mixer::{MIX_CHANNELS, MIX_FORMAT, MIX_RATE, MixSource, PcmMixer, to_stereo_f32_48k};

use ringclip_core::{PcmFormat, PcmKind, QpcClock};
use std::fmt;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, DEVICE_STATE_ACTIVE, IActivateAudioInterfaceCompletionHandler,
    IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCapture, eCommunications, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::MediaFoundation::{MFAudioFormat_Float, MFAudioFormat_PCM};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0, PropVariantClear,
    PropVariantToStringAlloc,
};
use windows::Win32::System::Com::{
    BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    STGM_READ,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{GUID, HRESULT, IUnknown, Interface, PCWSTR};

/// `CLSID_MMDeviceEnumerator` (mmdeviceapi.h).
const CLSID_MM_DEVICE_ENUMERATOR: GUID =
    GUID::from_u128(0xbcde0395_e52f_467c_8e3d_c4579291692e);
/// `PKEY_Device_FriendlyName` (function discovery): device name shown in Windows.
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

/// `WAVE_FORMAT_PCM`.
const WAVE_FORMAT_PCM: u32 = 1;
/// `WAVE_FORMAT_IEEE_FLOAT`.
const WAVE_FORMAT_IEEE_FLOAT: u32 = 3;
/// Requested WASAPI shared-mode buffer: 200 ms.
const BUFFER_DURATION_100NS: i64 = 2_000_000;
/// Format requested for per-process loopback capture. WASAPI converts the
/// process audio to this format, so the encoder and muxer can use it directly.
const PROCESS_LOOPBACK_RATE: u32 = 48_000;
const PROCESS_LOOPBACK_CHANNELS: u16 = 2;

/// Audio capture error.
#[derive(Debug, Clone)]
pub struct AudioError(pub String);

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AudioError {}

fn wasapi_err(ctx: &str, e: windows::core::Error) -> AudioError {
    AudioError(format!("{ctx}: {e} (0x{:08X})", e.code().0 as u32))
}

/// Which endpoint to capture from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSource {
    /// System / game audio (WASAPI loopback on the default render endpoint).
    Loopback,
    /// Per-process loopback: only audio from this process id and its child
    /// processes. Needs Windows 10 version 2004 (build 19041) or newer.
    ProcessInclude(u32),
    /// Per-process loopback: all system audio except this process id and its
    /// child processes. Needs Windows 10 version 2004 (build 19041) or newer.
    ProcessExclude(u32),
    /// Microphone (capture endpoint).
    Microphone,
}

/// Lists the active microphone endpoints as `(device id, friendly name)`.
///
/// Returns an empty list when the audio system is unavailable.
pub fn list_microphones() -> Vec<(String, String)> {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.is_err() && hr != windows::Win32::Foundation::RPC_E_CHANGED_MODE {
            return Vec::new();
        }
        let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(
            &CLSID_MM_DEVICE_ENUMERATOR,
            None,
            CLSCTX_ALL,
        ) else {
            return Vec::new();
        };
        let Ok(collection) = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else {
            return Vec::new();
        };
        let count = collection.GetCount().unwrap_or(0);
        let mut out = Vec::new();
        for i in 0..count {
            let Ok(device) = collection.Item(i) else {
                continue;
            };
            let Ok(id_ptr) = device.GetId() else {
                continue;
            };
            let id = if id_ptr.is_null() {
                String::new()
            } else {
                let s = id_ptr.to_string().unwrap_or_default();
                CoTaskMemFree(Some(id_ptr.0 as *const _));
                s
            };
            if id.is_empty() {
                continue;
            }
            let name = device_friendly_name(&device).unwrap_or_else(|| format!("Microphone {}", i + 1));
            out.push((id, name));
        }
        out
    }
}

unsafe fn device_friendly_name(device: &IMMDevice) -> Option<String> {
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        let mut value: PROPVARIANT = store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME).ok()?;
        let text = match PropVariantToStringAlloc(&value) {
            Ok(ptr) if !ptr.is_null() => {
                let s = ptr.to_string().ok();
                CoTaskMemFree(Some(ptr.0 as *const _));
                s
            }
            _ => None,
        };
        let _ = PropVariantClear(&mut value);
        text.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }
}

fn default_endpoint(
    enumerator: &IMMDeviceEnumerator,
    source: AudioSource,
) -> Result<IMMDevice, AudioError> {
    unsafe {
        let endpoint = match source {
            AudioSource::Loopback => enumerator.GetDefaultAudioEndpoint(eRender, eConsole),
            AudioSource::Microphone => enumerator
                .GetDefaultAudioEndpoint(eCapture, eConsole)
                .or_else(|_| enumerator.GetDefaultAudioEndpoint(eCapture, eCommunications)),
            AudioSource::ProcessInclude(_) | AudioSource::ProcessExclude(_) => {
                return Err(AudioError(
                    "process loopback uses a separate activation path".into(),
                ));
            }
        };
        endpoint.map_err(|e| wasapi_err("GetDefaultAudioEndpoint", e))
    }
}

/// One captured PCM packet in the capture's [`PcmFormat`].
#[derive(Debug, Clone)]
pub struct PcmChunk {
    /// Driver QPC position of the first frame, in performance-counter ticks.
    pub qpc_ticks: i64,
    /// Number of interleaved frames in `data` (or represented by silence when `silent` is true).
    pub frames: u32,
    /// True when WASAPI marked this packet as `AUDCLNT_BUFFERFLAGS_SILENT` (data is empty).
    pub silent: bool,
    /// Interleaved PCM bytes (empty when `silent` is true).
    pub data: Vec<u8>,
}

/// An initialized (not yet started) WASAPI capture client.
///
/// Create, start, drain and drop it on the same thread.
pub struct AudioCapture {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    format: PcmFormat,
    mix_channels: u16,
    device_id: String,
    clock: QpcClock,
}

/// 48 kHz, stereo, 32-bit float format passed to the process loopback client.
const PROCESS_LOOPBACK_WFX: WAVEFORMATEX = WAVEFORMATEX {
    wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
    nChannels: PROCESS_LOOPBACK_CHANNELS,
    nSamplesPerSec: PROCESS_LOOPBACK_RATE,
    nAvgBytesPerSec: PROCESS_LOOPBACK_RATE * 8,
    nBlockAlign: PROCESS_LOOPBACK_CHANNELS * 4,
    wBitsPerSample: 32,
    cbSize: 0,
};

/// State shared between the caller and the COM completion callback.
struct ActivationState {
    done: Mutex<bool>,
    cvar: Condvar,
}

/// `IID_IAgileObject`: the activation requires an agile completion handler.
const IID_AGILE_OBJECT: GUID = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);

/// Vtable of a minimal `IActivateAudioInterfaceCompletionHandler` object.
#[repr(C)]
struct HandlerVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    activate_completed: unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
}

/// COM object passed to `ActivateAudioInterfaceAsync`. Windows calls
/// `ActivateCompleted` on a COM thread when activation finishes.
#[repr(C)]
struct HandlerObject {
    vtbl: *const HandlerVtbl,
    refcount: AtomicU32,
    state: Arc<ActivationState>,
}

unsafe extern "system" fn handler_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    unsafe {
        if riid.is_null() || out.is_null() {
            return HRESULT(0x80004003u32 as i32); // E_POINTER
        }
        let iid = *riid;
        let obj = this as *mut HandlerObject;
        if iid == IActivateAudioInterfaceCompletionHandler::IID
            || iid == IUnknown::IID
            || iid == IID_AGILE_OBJECT
        {
            (*obj).refcount.fetch_add(1, Ordering::SeqCst);
            *out = this;
            HRESULT(0)
        } else {
            *out = std::ptr::null_mut();
            HRESULT(0x80004002u32 as i32) // E_NOINTERFACE
        }
    }
}

unsafe extern "system" fn handler_add_ref(this: *mut c_void) -> u32 {
    unsafe { (*(this as *mut HandlerObject)).refcount.fetch_add(1, Ordering::SeqCst) + 1 }
}

unsafe extern "system" fn handler_release(this: *mut c_void) -> u32 {
    unsafe {
        let obj = this as *mut HandlerObject;
        let previous = (*obj).refcount.fetch_sub(1, Ordering::SeqCst);
        if previous == 1 {
            drop(Box::from_raw(obj));
            0
        } else {
            previous - 1
        }
    }
}

unsafe extern "system" fn handler_activate_completed(
    this: *mut c_void,
    _operation: *mut c_void,
) -> HRESULT {
    unsafe {
        let obj = &*(this as *mut HandlerObject);
        if let Ok(mut done) = obj.state.done.lock() {
            *done = true;
        }
        obj.state.cvar.notify_all();
        HRESULT(0)
    }
}

static HANDLER_VTBL: HandlerVtbl = HandlerVtbl {
    query_interface: handler_query_interface,
    add_ref: handler_add_ref,
    release: handler_release,
    activate_completed: handler_activate_completed,
};

fn new_completion_handler(state: &Arc<ActivationState>) -> IActivateAudioInterfaceCompletionHandler {
    let object = Box::new(HandlerObject {
        vtbl: &HANDLER_VTBL,
        refcount: AtomicU32::new(1),
        state: state.clone(),
    });
    let raw = Box::into_raw(object) as *mut c_void;
    unsafe { IActivateAudioInterfaceCompletionHandler::from_raw(raw) }
}

/// Activates the per-process loopback virtual device for `pid` and waits
/// (at most 5 seconds) for Windows to hand back an [`IAudioClient`].
unsafe fn activate_process_loopback(pid: u32, include_tree: bool) -> Result<IAudioClient, AudioError> {
    unsafe {
        let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: if include_tree {
                        PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                    } else {
                        PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                    },
                },
            },
        };
        // The activation parameters travel as a VT_BLOB PROPVARIANT. It is
        // never dropped: its blob points at `params` on this stack frame.
        let prop = ManuallyDrop::new(PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_BLOB,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: PROPVARIANT_0_0_0 {
                        blob: BLOB {
                            cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                            pBlobData: (&raw mut params).cast(),
                        },
                    },
                }),
            },
        });
        let state = Arc::new(ActivationState {
            done: Mutex::new(false),
            cvar: Condvar::new(),
        });
        let callback = new_completion_handler(&state);
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*prop),
            &callback,
        )
        .map_err(|e| wasapi_err("ActivateAudioInterfaceAsync(process loopback)", e))?;

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut done = state
            .done
            .lock()
            .map_err(|_| AudioError("process loopback activation lock failed".into()))?;
        while !*done {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(AudioError("process loopback activation timed out".into()));
            }
            let (guard, _) = state
                .cvar
                .wait_timeout(done, left)
                .map_err(|_| AudioError("process loopback activation wait failed".into()))?;
            done = guard;
        }
        drop(done);

        let mut result = HRESULT::default();
        let mut activated: Option<IUnknown> = None;
        operation
            .GetActivateResult(&mut result, &mut activated)
            .map_err(|e| wasapi_err("GetActivateResult(process loopback)", e))?;
        result
            .ok()
            .map_err(|e| wasapi_err("process loopback activation", e))?;
        let unknown = activated
            .ok_or_else(|| AudioError("process loopback activation returned no audio client".into()))?;
        unknown
            .cast::<IAudioClient>()
            .map_err(|e| wasapi_err("process loopback IAudioClient cast", e))
    }
}

impl AudioCapture {
    /// Opens the default endpoint for `source` in shared mode.
    pub fn open(source: AudioSource) -> Result<Self, AudioError> {
        Self::open_device(source, None)
    }

    /// Opens `source` in shared mode. For a microphone, `device_id` selects a
    /// capture endpoint from [`list_microphones`]; `None` or an unknown id
    /// uses the default microphone.
    pub fn open_device(source: AudioSource, device_id: Option<&str>) -> Result<Self, AudioError> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr.is_err() && hr != windows::Win32::Foundation::RPC_E_CHANGED_MODE {
                return Err(AudioError(format!(
                    "CoInitializeEx failed: 0x{:08X}",
                    hr.0 as u32
                )));
            }
            match source {
                AudioSource::ProcessInclude(pid) => return Self::open_process_loopback(pid, true),
                AudioSource::ProcessExclude(pid) => return Self::open_process_loopback(pid, false),
                AudioSource::Loopback | AudioSource::Microphone => {}
            }
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&CLSID_MM_DEVICE_ENUMERATOR, None, CLSCTX_ALL)
                    .map_err(|e| wasapi_err("CoCreateInstance(MMDeviceEnumerator)", e))?;
            let wanted = device_id.map(str::trim).filter(|s| !s.is_empty());
            let device = match wanted {
                Some(id) if source == AudioSource::Microphone => {
                    let id_wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
                    match enumerator.GetDevice(PCWSTR(id_wide.as_ptr())) {
                        Ok(device) => device,
                        Err(e) => {
                            tracing::warn!(%id, error = %e, "selected microphone not found; using the default microphone");
                            default_endpoint(&enumerator, source)?
                        }
                    }
                }
                _ => default_endpoint(&enumerator, source)?,
            };
            let device_id = match device.GetId() {
                Ok(p) => {
                    let s = p.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(p.0 as *const _));
                    s
                }
                Err(_) => String::new(),
            };
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| wasapi_err("IMMDevice::Activate(IAudioClient)", e))?;
            let mix_ptr = client
                .GetMixFormat()
                .map_err(|e| wasapi_err("IAudioClient::GetMixFormat", e))?;
            if mix_ptr.is_null() {
                return Err(AudioError("GetMixFormat returned null".into()));
            }
            let wfx: WAVEFORMATEX = std::ptr::read_unaligned(mix_ptr);
            let tag = wfx.wFormatTag as u32;
            let mut kind: Option<PcmKind> = match tag {
                WAVE_FORMAT_IEEE_FLOAT => Some(PcmKind::F32),
                WAVE_FORMAT_PCM => Some(PcmKind::I16),
                _ => None,
            };
            if tag == WAVE_FORMAT_EXTENSIBLE {
                let ext: WAVEFORMATEXTENSIBLE =
                    std::ptr::read_unaligned(mix_ptr as *const WAVEFORMATEXTENSIBLE);
                let sub = ext.SubFormat;
                kind = if sub == MFAudioFormat_Float {
                    Some(PcmKind::F32)
                } else if sub == MFAudioFormat_PCM {
                    Some(PcmKind::I16)
                } else {
                    None
                };
            }
            let bits = wfx.wBitsPerSample;
            let parsed = match (kind, bits) {
                (Some(PcmKind::F32), 32) => PcmKind::F32,
                (Some(PcmKind::I16), 16) => PcmKind::I16,
                _ => {
                    CoTaskMemFree(Some(mix_ptr as *const _));
                    return Err(AudioError(format!(
                        "unsupported WASAPI mix format (tag={tag}, bits={bits})"
                    )));
                }
            };
            let mix_channels = wfx.nChannels;
            let mix_rate = wfx.nSamplesPerSec;
            let mix_block_align = wfx.nBlockAlign;
            if mix_channels == 0 || mix_rate == 0 {
                CoTaskMemFree(Some(mix_ptr as *const _));
                return Err(AudioError("WASAPI mix format has zero channels or rate".into()));
            }
            if mix_block_align as usize != mix_channels as usize * parsed.bytes_per_sample() {
                CoTaskMemFree(Some(mix_ptr as *const _));
                return Err(AudioError(format!(
                    "unexpected WASAPI block alignment {mix_block_align} for {mix_channels} channels"
                )));
            }
            let flags = match source {
                AudioSource::Loopback => AUDCLNT_STREAMFLAGS_LOOPBACK,
                AudioSource::Microphone => 0,
                AudioSource::ProcessInclude(_) | AudioSource::ProcessExclude(_) => {
                    return Err(AudioError(
                        "process loopback uses a separate activation path".into(),
                    ));
                }
            };
            let init = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                BUFFER_DURATION_100NS,
                0,
                mix_ptr,
                None,
            );
            CoTaskMemFree(Some(mix_ptr as *const _));
            init.map_err(|e| wasapi_err("IAudioClient::Initialize", e))?;
            let capture: IAudioCaptureClient = client
                .GetService()
                .map_err(|e| wasapi_err("IAudioClient::GetService(IAudioCaptureClient)", e))?;
            let format = PcmFormat {
                sample_rate: mix_rate,
                channels: mix_channels.min(2),
                kind: parsed,
            };
            tracing::debug!(
                ?source,
                sample_rate = format.sample_rate,
                mix_channels,
                out_channels = format.channels,
                kind = ?format.kind,
                "WASAPI endpoint opened"
            );
            Ok(Self {
                client,
                capture,
                format,
                mix_channels,
                device_id,
                clock: QpcClock::new(),
            })
        }
    }

    /// Opens per-process loopback capture for `pid` and its child processes
    /// (or for every other process when `include_tree` is false).
    fn open_process_loopback(pid: u32, include_tree: bool) -> Result<Self, AudioError> {
        unsafe {
            let client = activate_process_loopback(pid, include_tree)?;
            let wfx = PROCESS_LOOPBACK_WFX;
            let format = PcmFormat {
                sample_rate: PROCESS_LOOPBACK_RATE,
                channels: PROCESS_LOOPBACK_CHANNELS,
                kind: PcmKind::F32,
            };
            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    BUFFER_DURATION_100NS,
                    0,
                    &wfx,
                    None,
                )
                .map_err(|e| wasapi_err("IAudioClient::Initialize(process loopback)", e))?;
            let capture: IAudioCaptureClient = client
                .GetService()
                .map_err(|e| wasapi_err("IAudioClient::GetService(IAudioCaptureClient)", e))?;
            let mode = if include_tree { "include" } else { "exclude" };
            tracing::debug!(
                pid,
                mode,
                sample_rate = format.sample_rate,
                channels = format.channels,
                "WASAPI process loopback opened"
            );
            Ok(Self {
                client,
                capture,
                format,
                mix_channels: PROCESS_LOOPBACK_CHANNELS,
                device_id: format!("process-loopback-{mode}:{pid}"),
                clock: QpcClock::new(),
            })
        }
    }

    /// PCM format of the packets returned by [`Self::drain`].
    pub fn format(&self) -> PcmFormat {
        self.format
    }

    /// Endpoint id string (for diagnostics).
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// Starts capturing.
    pub fn start(&self) -> Result<(), AudioError> {
        unsafe { self.client.Start().map_err(|e| wasapi_err("IAudioClient::Start", e)) }
    }

    /// Stops capturing.
    pub fn stop(&self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }

    /// Moves all complete packets currently available into `out`.
    pub fn drain(&mut self, out: &mut Vec<PcmChunk>) -> Result<(), AudioError> {
        unsafe {
            loop {
                let available = self
                    .capture
                    .GetNextPacketSize()
                    .map_err(|e| wasapi_err("IAudioCaptureClient::GetNextPacketSize", e))?;
                if available == 0 {
                    break;
                }
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                let mut device_pos = 0u64;
                let mut qpc_pos = 0u64;
                self.capture
                    .GetBuffer(
                        &mut data,
                        &mut frames,
                        &mut flags,
                        Some(&mut device_pos),
                        Some(&mut qpc_pos),
                    )
                    .map_err(|e| wasapi_err("IAudioCaptureClient::GetBuffer", e))?;
                if frames > 0 {
                    let silent = (flags as i32) & AUDCLNT_BUFFERFLAGS_SILENT.0 != 0 || data.is_null();
                    let buf = if silent {
                        Vec::new()
                    } else {
                        let out_bpf = self.format.bytes_per_frame();
                        let src_stride = self.mix_channels as usize * self.format.bytes_per_sample();
                        let out_len = out_bpf * frames as usize;
                        let mut buf = Vec::with_capacity(out_len);
                        if src_stride == out_bpf {
                            std::ptr::copy_nonoverlapping(data, buf.as_mut_ptr(), out_len);
                        } else {
                            // Interleaved frames start with channel 0; copying the
                            // leading `out_channels` samples downmixes 5.1/7.1 to stereo.
                            for f in 0..frames as usize {
                                std::ptr::copy_nonoverlapping(
                                    data.add(f * src_stride),
                                    buf.as_mut_ptr().add(f * out_bpf),
                                    out_bpf,
                                );
                            }
                        }
                        buf.set_len(out_len);
                        buf
                    };
                    // Per Microsoft docs, `IAudioCaptureClient::GetBuffer`'s
                    // `pu64QPCPosition` is already converted to 100 ns units,
                    // while `QpcClock::now()` returns raw counter ticks.
                    let qpc_ticks = if qpc_pos == 0 {
                        self.clock.now()
                    } else {
                        self.clock.ticks_for_100ns(qpc_pos as i64)
                    };
                    out.push(PcmChunk {
                        qpc_ticks,
                        frames,
                        silent,
                        data: buf,
                    });
                }
                self.capture
                    .ReleaseBuffer(frames)
                    .map_err(|e| wasapi_err("IAudioCaptureClient::ReleaseBuffer", e))?;
            }
        }
        Ok(())
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn microphone_list_runs_without_panic() {
        let devices = super::list_microphones();
        println!("microphones: {devices:?}");
    }

    #[test]
    fn process_loopback_opens_and_drains() {
        for source in [
            super::AudioSource::ProcessExclude(std::process::id()),
            super::AudioSource::ProcessInclude(std::process::id()),
        ] {
            let mut cap = super::AudioCapture::open_device(source, None)
                .expect("process loopback activation should work on this Windows build");
            let f = cap.format();
            println!("process loopback format: {f:?}, device: {}", cap.device_id());
            assert_eq!(f.sample_rate, 48_000);
            assert_eq!(f.channels, 2);
            cap.start().expect("start");
            let mut chunks = Vec::new();
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(300);
            while std::time::Instant::now() < deadline {
                cap.drain(&mut chunks).expect("drain");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            cap.stop();
            println!("process loopback chunks drained: {}", chunks.len());
        }
    }
}
