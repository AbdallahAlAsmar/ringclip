//! Cross-adapter frame handoff for hybrid GPU systems.
//!
//! Some desktops drive the display from one GPU (for example an AMD card)
//! while the only hardware video encoder lives on another GPU (for example
//! Intel Quick Sync on the integrated graphics). The captured BGRA frame is
//! copied on the GPU into a shared texture and opened on the encoder's D3D11
//! device, so no frame data goes through system memory.

use crate::EncodeError;
use crate::mf::{ensure_mf, ensure_thread_mta, fmt_err};
use crate::video::{HardwareVideoEncoder, VideoEncoderConfig};
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::*;
use windows::core::{Interface, PCWSTR};

fn b_err(ctx: &str, e: windows::core::Error) -> EncodeError {
    EncodeError::Encoder(format!("{ctx}: {}", fmt_err(&e)))
}

/// Maximum time to wait for the other GPU to hand over the shared frame.
const ACQUIRE_TIMEOUT_MS: u32 = 3000;

/// Two D3D11 devices on different GPU adapters connected by one shared BGRA
/// texture and a keyed mutex for synchronization.
pub struct CrossAdapterBridge {
    capture_context: ID3D11DeviceContext,
    capture_mutex: IDXGIKeyedMutex,
    capture_texture: ID3D11Texture2D,
    encode_device: ID3D11Device,
    encode_context: ID3D11DeviceContext,
    encode_mutex: IDXGIKeyedMutex,
    encode_texture: ID3D11Texture2D,
}

impl CrossAdapterBridge {
    /// Creates the shared texture on `capture_device` and opens it on
    /// `encode_device`. Both textures have `width` x `height` BGRA pixels.
    pub fn new(
        capture_device: &ID3D11Device,
        capture_context: &ID3D11DeviceContext,
        encode_device: &ID3D11Device,
        encode_context: &ID3D11DeviceContext,
        width: u32,
        height: u32,
    ) -> Result<Self, EncodeError> {
        unsafe {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: 0,
                CPUAccessFlags: 0,
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0
                    | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0)
                    as u32,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            capture_device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .map_err(|e| b_err("CreateTexture2D(shared frame)", e))?;
            let capture_texture =
                tex.ok_or_else(|| EncodeError::Encoder("shared frame texture is null".into()))?;
            let resource: IDXGIResource1 = capture_texture
                .cast()
                .map_err(|e| b_err("IDXGIResource1(shared frame)", e))?;
            let handle = resource
                .CreateSharedHandle(
                    None,
                    (DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE).0 as u32,
                    PCWSTR::null(),
                )
                .map_err(|e| b_err("CreateSharedHandle(shared frame)", e))?;
            let device1: ID3D11Device1 = encode_device
                .cast()
                .map_err(|e| b_err("ID3D11Device1(encoder)", e))?;
            let opened: windows::core::Result<ID3D11Texture2D> =
                device1.OpenSharedResource1(handle);
            let _ = CloseHandle(handle);
            let encode_texture =
                opened.map_err(|e| b_err("OpenSharedResource1(shared frame)", e))?;
            let capture_mutex: IDXGIKeyedMutex = capture_texture
                .cast()
                .map_err(|e| b_err("IDXGIKeyedMutex(capture frame)", e))?;
            let encode_mutex: IDXGIKeyedMutex = encode_texture
                .cast()
                .map_err(|e| b_err("IDXGIKeyedMutex(encoder frame)", e))?;
            Ok(Self {
                capture_context: capture_context.clone(),
                capture_mutex,
                capture_texture,
                encode_device: encode_device.clone(),
                encode_context: encode_context.clone(),
                encode_mutex,
                encode_texture,
            })
        }
    }

    /// The D3D11 device that owns the encoder-side texture.
    pub fn encode_device(&self) -> ID3D11Device {
        self.encode_device.clone()
    }

    /// Immediate context of the encoder-side device.
    pub fn encode_context(&self) -> ID3D11DeviceContext {
        self.encode_context.clone()
    }

    /// The BGRA frame as seen by the encoder-side device. Only valid between
    /// [`Self::acquire_encode`] and [`Self::release_encode`].
    pub fn encode_texture(&self) -> &ID3D11Texture2D {
        &self.encode_texture
    }

    /// Copies `frame` (on the capture adapter) into the shared texture. The
    /// copy stays on the capture GPU; the encoder GPU waits on the keyed mutex.
    pub fn publish(&self, frame: &ID3D11Texture2D) -> Result<(), EncodeError> {
        unsafe {
            self.capture_mutex
                .AcquireSync(0, ACQUIRE_TIMEOUT_MS)
                .map_err(|e| b_err("shared frame acquire (capture GPU)", e))?;
            self.capture_context.CopyResource(&self.capture_texture, frame);
            self.capture_mutex
                .ReleaseSync(0)
                .map_err(|e| b_err("shared frame release (capture GPU)", e))?;
            // Submit the copy and the release now; the encoder GPU is about to
            // wait for this release on the same thread.
            self.capture_context.Flush();
        }
        Ok(())
    }

    /// Waits until the newest frame is visible on the encoder-side device.
    pub fn acquire_encode(&self) -> Result<(), EncodeError> {
        unsafe {
            self.encode_mutex
                .AcquireSync(0, ACQUIRE_TIMEOUT_MS)
                .map_err(|e| b_err("shared frame acquire (encoder GPU)", e))
        }
    }

    /// Lets the capture GPU write the next frame into the shared texture.
    pub fn release_encode(&self) {
        unsafe {
            let _ = self.encode_mutex.ReleaseSync(0);
            // Submit the converter blit and the release so the next capture
            // frame does not wait for queued commands that are not sent yet.
            self.encode_context.Flush();
        }
    }
}

/// A hardware encoder that runs on a second GPU adapter together with the
/// bridge that moves captured frames to it.
pub struct SecondaryEncoder {
    /// The opened encoder on the second adapter.
    pub encoder: HardwareVideoEncoder,
    /// GPU-to-GPU frame handoff between capture and encoder adapters.
    pub bridge: CrossAdapterBridge,
    /// Name of the adapter that runs the encoder.
    pub adapter_name: String,
}

fn adapter_luid(desc: &DXGI_ADAPTER_DESC1) -> u64 {
    ((desc.AdapterLuid.HighPart as u32 as u64) << 32) | desc.AdapterLuid.LowPart as u64
}

fn create_device(
    adapter: &IDXGIAdapter1,
) -> Result<(ID3D11Device, ID3D11DeviceContext), EncodeError> {
    let levels = [D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1];
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            windows::Win32::Foundation::HMODULE(std::ptr::null_mut()),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| b_err("D3D11CreateDevice(second adapter)", e))?;
    }
    let device =
        device.ok_or_else(|| EncodeError::Encoder("second adapter D3D11 device is null".into()))?;
    let context = context
        .ok_or_else(|| EncodeError::Encoder("second adapter D3D11 context is null".into()))?;
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    Ok((device, context))
}

/// Opens a hardware encoder on a GPU adapter other than the capture adapter.
///
/// Each hardware adapter gets its own D3D11 device; the encoder MFT of that
/// adapter is opened on it. `allow_capture_adapter` also tries the capture
/// adapter with a second device (used by the self-test hook).
pub fn open_secondary_encoder(
    capture_device: &ID3D11Device,
    capture_context: &ID3D11DeviceContext,
    capture_luid: u64,
    surface_width: u32,
    surface_height: u32,
    cfg: VideoEncoderConfig,
    allow_capture_adapter: bool,
) -> Result<SecondaryEncoder, EncodeError> {
    ensure_mf().map_err(EncodeError::MediaFoundation)?;
    ensure_thread_mta();
    unsafe {
        let factory: IDXGIFactory1 =
            CreateDXGIFactory1().map_err(|e| b_err("CreateDXGIFactory1", e))?;
        let mut errors: Vec<String> = Vec::new();
        let mut index = 0u32;
        loop {
            let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(index) {
                Ok(a) => a,
                Err(_) => break,
            };
            index += 1;
            let desc = match adapter.GetDesc1() {
                Ok(d) => d,
                Err(e) => {
                    errors.push(format!("adapter {index}: {}", fmt_err(&e)));
                    continue;
                }
            };
            let name = String::from_utf16_lossy(&desc.Description)
                .trim_end_matches('\0')
                .to_string();
            // Skip software adapters (Microsoft Basic Render Driver).
            if desc.Flags & 2 != 0 {
                continue;
            }
            let luid = adapter_luid(&desc);
            if luid == capture_luid && !allow_capture_adapter {
                continue;
            }
            let (device, context) = match create_device(&adapter) {
                Ok(d) => d,
                Err(e) => {
                    errors.push(format!("{name}: {e}"));
                    continue;
                }
            };
            match HardwareVideoEncoder::open(&device, luid, cfg) {
                Ok(encoder) => {
                    let bridge = CrossAdapterBridge::new(
                        capture_device,
                        capture_context,
                        &device,
                        &context,
                        surface_width,
                        surface_height,
                    )?;
                    tracing::info!(
                        adapter = %name,
                        encoder = %encoder.name(),
                        "hardware encoder on a second GPU adapter"
                    );
                    return Ok(SecondaryEncoder {
                        encoder,
                        bridge,
                        adapter_name: name,
                    });
                }
                Err(e) => {
                    tracing::warn!(
                        adapter = %name,
                        error = %e,
                        "hardware encoder refused the adapter"
                    );
                    errors.push(format!("{name}: {e}"));
                }
            }
        }
        if errors.is_empty() {
            return Err(EncodeError::Encoder(
                "no other GPU adapter has a hardware encoder".into(),
            ));
        }
        Err(EncodeError::Encoder(errors.join("; ")))
    }
}

/// One line per hardware GPU adapter: the encoder that opens on a D3D11
/// device of that adapter, or the reason it fails (diagnostics).
pub fn probe_encoders_per_adapter(codec: crate::VideoCodec) -> Vec<String> {
    let mut lines = Vec::new();
    if let Err(e) = ensure_mf() {
        lines.push(format!("Media Foundation unavailable: {e}"));
        return lines;
    }
    ensure_thread_mta();
    let cfg = VideoEncoderConfig {
        codec,
        width: 1280,
        height: 720,
        fps: 60,
        bitrate_bps: 8_000_000,
        gop_frames: 120,
    };
    unsafe {
        let factory: IDXGIFactory1 = match CreateDXGIFactory1() {
            Ok(f) => f,
            Err(e) => {
                lines.push(format!("CreateDXGIFactory1 failed: {}", fmt_err(&e)));
                return lines;
            }
        };
        let mut index = 0u32;
        let mut found = false;
        loop {
            let adapter: IDXGIAdapter1 = match factory.EnumAdapters1(index) {
                Ok(a) => a,
                Err(_) => break,
            };
            index += 1;
            let desc = match adapter.GetDesc1() {
                Ok(d) => d,
                Err(e) => {
                    lines.push(format!("adapter {index}: {}", fmt_err(&e)));
                    continue;
                }
            };
            let name = String::from_utf16_lossy(&desc.Description)
                .trim_end_matches('\0')
                .to_string();
            if desc.Flags & 2 != 0 {
                lines.push(format!("{name}: software adapter skipped"));
                continue;
            }
            found = true;
            let luid = adapter_luid(&desc);
            match create_device(&adapter) {
                Ok((device, _context)) => {
                    match HardwareVideoEncoder::open(&device, luid, cfg) {
                        Ok(enc) => lines.push(format!(
                            "{name} (LUID {luid:#x}): OK: {}",
                            enc.name()
                        )),
                        Err(e) => lines.push(format!("{name} (LUID {luid:#x}): FAILED: {e}")),
                    }
                }
                Err(e) => lines.push(format!("{name} (LUID {luid:#x}): FAILED: {e}")),
            }
        }
        if !found {
            lines.push("no hardware GPU adapter found".into());
        }
    }
    lines
}
