//! DXGI Desktop Duplication capture.
//!
//! [`DesktopCapture`] owns the D3D11 device that the hardware encoder and the
//! color converter also use, so a captured desktop frame is copied once on the
//! GPU into our own BGRA texture and never touches system memory.
//!
//! `DXGI_ERROR_ACCESS_LOST` (UAC secure desktop, display mode change, driver
//! reset) is handled by rebuilding the duplication; transient failures are
//! reported as [`CaptureError::AccessLost`] and never panic.

mod cursor;
mod wgc;

use std::fmt;
use std::time::Duration;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_ROTATE180,
    DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_ROTATE90, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

/// Rebuilds allowed in a row after `ACCESS_LOST` before the grab reports the
/// error so the caller can restart the capture session.
const ACCESS_LOST_LIMIT: u32 = 8;

/// Errors from desktop capture.
#[derive(Debug, Clone)]
pub enum CaptureError {
    /// No attached desktop output could be duplicated (no desktop session,
    /// secure desktop active, or no hardware adapter with an output).
    Unavailable(String),
    /// `DXGI_ERROR_ACCESS_LOST`: the duplication was lost and rebuilding it
    /// failed for now. The caller may retry after a short delay.
    AccessLost(String),
    /// Any other D3D11/DXGI failure.
    Graphics(String),
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CaptureError::Unavailable(m) => write!(f, "desktop capture unavailable: {m}"),
            CaptureError::AccessLost(m) => write!(f, "desktop duplication lost: {m}"),
            CaptureError::Graphics(m) => write!(f, "graphics error: {m}"),
        }
    }
}

impl std::error::Error for CaptureError {}

fn hr_text(e: &windows::core::Error) -> String {
    format!("{e} (0x{:08X})", e.code().0 as u32)
}

fn graphics_err(ctx: &str, e: windows::core::Error) -> CaptureError {
    CaptureError::Graphics(format!("{ctx}: {}", hr_text(&e)))
}

/// Result of one non-blocking grab attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Grab {
    /// A new desktop frame was copied into [`DesktopCapture::latest_frame`].
    NewFrame,
    /// The desktop did not change since the last frame (or the duplication
    /// was just rebuilt after `ACCESS_LOST`). Encode the previous frame again
    /// to keep constant frame rate.
    NoChange,
}

struct OutputChoice {
    adapter_name: String,
    adapter_luid: u64,
    output: IDXGIOutput1,
    output_name: String,
}

struct HwAdapter {
    adapter: IDXGIAdapter1,
    name: String,
    luid: u64,
}

enum Backend {
    Dxgi(IDXGIOutputDuplication),
    Wgc(wgc::WgcBackend),
}

/// Desktop capture on the primary attached output: tries DXGI Desktop
/// Duplication first and falls back to `Windows.Graphics.Capture` (WGC) on
/// hybrid / Optimus laptops where `DuplicateOutput` returns
/// `DXGI_ERROR_UNSUPPORTED (0x887A0004)`.
pub struct DesktopCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    backend: Backend,
    adapter_luid: u64,
    adapter_name: String,
    output_name: String,
    surface_width: u32,
    surface_height: u32,
    rotation_degrees: u32,
    frame: Option<ID3D11Texture2D>,
    /// GPU cursor overlay (DXGI backend only; WGC captures the cursor itself).
    cursor: Option<cursor::CursorComposer>,
    pointer_visible: bool,
    pointer_x: i32,
    pointer_y: i32,
    pointer_shape_buf: Vec<u8>,
    received_frames: u64,
    recoveries: u32,
    /// Consecutive `ACCESS_LOST` results since the last new frame.
    access_lost_streak: u32,
}

impl DesktopCapture {
    /// Opens desktop capture. Tries DXGI Desktop Duplication on every hardware
    /// adapter and attached output first, then falls back to WGC.
    pub fn new() -> Result<Self, CaptureError> {
        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().map_err(|e| graphics_err("CreateDXGIFactory1", e))?;
            let mut attempts: Vec<String> = Vec::new();
            let mut hw_adapters: Vec<HwAdapter> = Vec::new();
            let mut unsupported_luids: Vec<u64> = Vec::new();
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
                        attempts.push(format!("adapter {index} description: {}", hr_text(&e)));
                        continue;
                    }
                };
                let adapter_name = String::from_utf16_lossy(&desc.Description)
                    .trim_end_matches('\0')
                    .to_string();
                // Skip software adapters (Microsoft Basic Render Driver).
                if desc.Flags & 2 != 0 {
                    attempts.push(format!("{adapter_name}: software adapter skipped"));
                    continue;
                }
                let luid = adapter_luid(&desc);
                hw_adapters.push(HwAdapter {
                    adapter: adapter.clone(),
                    name: adapter_name.clone(),
                    luid,
                });
                let (device, context) = match create_device(&adapter) {
                    Ok(d) => d,
                    Err(e) => {
                        attempts.push(format!("{adapter_name}: {e}"));
                        continue;
                    }
                };
                if let Ok(mt) = device.cast::<ID3D11Multithread>() {
                    let _ = mt.SetMultithreadProtected(true);
                }
                let mut output_index = 0u32;
                let mut found_output = false;
                loop {
                    let output = match adapter.EnumOutputs(output_index) {
                        Ok(o) => o,
                        Err(_) => break,
                    };
                    output_index += 1;
                    found_output = true;
                    let odesc = match output.GetDesc() {
                        Ok(d) => d,
                        Err(e) => {
                            attempts.push(format!("{adapter_name} output: {}", hr_text(&e)));
                            continue;
                        }
                    };
                    let output_name = wide_name(&odesc.DeviceName);
                    if !odesc.AttachedToDesktop.as_bool() {
                        attempts.push(format!(
                            "{adapter_name}: output {output_name} is not attached to the desktop"
                        ));
                        continue;
                    }
                    let output1: IDXGIOutput1 = match output.cast() {
                        Ok(o) => o,
                        Err(e) => {
                            attempts.push(format!("{adapter_name}: IDXGIOutput1: {}", hr_text(&e)));
                            continue;
                        }
                    };
                    let choice = OutputChoice {
                        adapter_name: adapter_name.clone(),
                        adapter_luid: luid,
                        output: output1,
                        output_name: output_name.clone(),
                    };
                    match Self::from_choice(device.clone(), context.clone(), choice) {
                        Ok(cap) => {
                            tracing::info!(
                                backend = "dxgi",
                                adapter = %cap.adapter_name,
                                output = %cap.output_name,
                                width = cap.surface_width,
                                height = cap.surface_height,
                                rotation = cap.rotation_degrees,
                                "desktop duplication ready"
                            );
                            return Ok(cap);
                        }
                        Err(e) => {
                            let msg = format!("{adapter_name} output {output_name}: {e}");
                            if msg.contains("0x887A0004") && !unsupported_luids.contains(&luid) {
                                unsupported_luids.push(luid);
                            }
                            tracing::debug!(error = %msg, "output cannot be duplicated");
                            attempts.push(msg);
                        }
                    }
                }
                if !found_output {
                    attempts.push(format!("{adapter_name}: no attached outputs"));
                }
            }
            let dxgi_detail = if attempts.is_empty() {
                "no hardware adapter with an attached desktop output".to_string()
            } else {
                attempts.join("; ")
            };
            // Hybrid / Optimus laptops return DXGI_ERROR_UNSUPPORTED (0x887A0004)
            // when the display is wired to the iGPU and capture runs on the dGPU.
            // Fall back to Windows.Graphics.Capture, trying non-unsupported adapters first.
            if !hw_adapters.is_empty() {
                tracing::warn!(
                    reason = %dxgi_detail,
                    "DXGI Desktop Duplication unavailable; trying Windows.Graphics.Capture fallback"
                );
                let mut ordered: Vec<&HwAdapter> = hw_adapters
                    .iter()
                    .filter(|a| !unsupported_luids.contains(&a.luid))
                    .collect();
                ordered.extend(
                    hw_adapters
                        .iter()
                        .filter(|a| unsupported_luids.contains(&a.luid)),
                );
                let mut wgc_attempts: Vec<String> = Vec::new();
                for hw in ordered {
                    let (device, context) = match create_device(&hw.adapter) {
                        Ok(d) => d,
                        Err(e) => {
                            wgc_attempts.push(format!("{}: {e}", hw.name));
                            continue;
                        }
                    };
                    match wgc::WgcBackend::open_primary(&device) {
                        Ok((backend, output_name, width, height)) => {
                            let frame = match make_frame_texture(&device, width, height, false) {
                                Ok(t) => t,
                                Err(e) => {
                                    wgc_attempts.push(format!("{}: {e}", hw.name));
                                    continue;
                                }
                            };
                            tracing::info!(
                                backend = "wgc",
                                adapter = %hw.name,
                                output = %output_name,
                                width,
                                height,
                                "Windows.Graphics.Capture ready"
                            );
                            return Ok(Self {
                                device,
                                context,
                                backend: Backend::Wgc(backend),
                                adapter_luid: hw.luid,
                                adapter_name: hw.name.clone(),
                                output_name,
                                surface_width: width,
                                surface_height: height,
                                rotation_degrees: 0,
                                frame: Some(frame),
                                cursor: None,
                                pointer_visible: false,
                                pointer_x: 0,
                                pointer_y: 0,
                                pointer_shape_buf: Vec::new(),
                                received_frames: 0,
                                recoveries: 0,
                                access_lost_streak: 0,
                            });
                        }
                        Err(e) => {
                            wgc_attempts.push(format!("{}: {e}", hw.name));
                        }
                    }
                }
                let hint = if !unsupported_luids.is_empty() {
                    " (on hybrid laptops, set ringclip.exe to Power saving / integrated GPU in Windows Display > Graphics settings)"
                } else {
                    ""
                };
                return Err(CaptureError::Unavailable(format!(
                    "{dxgi_detail}; WGC fallback: {}{hint}",
                    wgc_attempts.join("; ")
                )));
            }
            Err(CaptureError::Unavailable(dxgi_detail))
        }
    }

    fn from_choice(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        choice: OutputChoice,
    ) -> Result<Self, CaptureError> {
        let desc = unsafe { choice.output.GetDesc() }.map_err(|e| graphics_err("IDXGIOutput::GetDesc", e))?;
        let rect = desc.DesktopCoordinates;
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        if width == 0 || height == 0 {
            return Err(CaptureError::Unavailable("desktop output has zero size".into()));
        }
        let rotation_degrees = rotation_degrees(desc.Rotation);
        let frame = make_frame_texture(&device, width, height, true)?;
        // Build the duplication now.
        let duplication = unsafe { choice.output.DuplicateOutput(&device) }.map_err(|e| {
            let msg = hr_text(&e);
            if e.code() == DXGI_ERROR_ACCESS_LOST {
                CaptureError::AccessLost(msg)
            } else {
                CaptureError::Unavailable(format!("DuplicateOutput: {msg}"))
            }
        })?;
        // The cursor overlay is optional: capture still works without it.
        let cursor = match cursor::CursorComposer::new(&device, &context) {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!(error = %e, "cursor overlay unavailable; frames will not show the cursor");
                None
            }
        };
        Ok(Self {
            device,
            context,
            backend: Backend::Dxgi(duplication),
            adapter_luid: choice.adapter_luid,
            adapter_name: choice.adapter_name,
            output_name: choice.output_name,
            surface_width: width,
            surface_height: height,
            rotation_degrees,
            frame: Some(frame),
            cursor,
            pointer_visible: false,
            pointer_x: 0,
            pointer_y: 0,
            pointer_shape_buf: Vec::new(),
            received_frames: 0,
            recoveries: 0,
            access_lost_streak: 0,
        })
    }

    /// The D3D11 device shared with the encoder and converter.
    pub fn device(&self) -> ID3D11Device {
        self.device.clone()
    }

    /// Immediate context of the shared D3D11 device.
    pub fn context(&self) -> ID3D11DeviceContext {
        self.context.clone()
    }

    /// LUID of the adapter that owns the captured output.
    pub fn adapter_luid(&self) -> u64 {
        self.adapter_luid
    }

    /// Adapter name (for logs and diagnostics).
    pub fn adapter_name(&self) -> &str {
        &self.adapter_name
    }

    /// Output device name such as `\\.\DISPLAY1`.
    pub fn output_name(&self) -> &str {
        &self.output_name
    }

    /// Size of the captured desktop surface (before rotation).
    pub fn surface_size(&self) -> (u32, u32) {
        (self.surface_width, self.surface_height)
    }

    /// Display rotation in degrees: 0, 90, 180 or 270.
    pub fn rotation_degrees(&self) -> u32 {
        self.rotation_degrees
    }

    /// Presentation size after rotation, rounded down to even dimensions so
    /// H.264/HEVC encoders always get a valid size.
    pub fn video_size(&self) -> (u32, u32) {
        let (w, h) = if self.rotation_degrees % 180 == 90 {
            (self.surface_height, self.surface_width)
        } else {
            (self.surface_width, self.surface_height)
        };
        ((w & !1).max(2), (h & !1).max(2))
    }

    /// The newest desktop frame (BGRA, owned by this capture). Valid after the
    /// first `Grab::NewFrame`.
    pub fn latest_frame(&self) -> Option<&ID3D11Texture2D> {
        self.frame.as_ref()
    }

    /// Total frames copied since construction.
    pub fn received_frames(&self) -> u64 {
        self.received_frames
    }

    /// Number of times the duplication had to be rebuilt (ACCESS_LOST).
    pub fn recoveries(&self) -> u32 {
        self.recoveries
    }

    /// Non-blocking grab: copies a newly presented desktop frame into the
    /// latest-frame texture.
    ///
    /// On `DXGI_ERROR_ACCESS_LOST` the duplication is rebuilt; when rebuilding
    /// succeeds the call returns `Ok(Grab::NoChange)` (the next frames will
    /// arrive with the new desktop layout). When rebuilding fails,
    /// `Err(CaptureError::AccessLost)` is returned and the caller may retry.
    pub fn grab(&mut self) -> Result<Grab, CaptureError> {
        if let Backend::Wgc(wgc) = &mut self.backend {
            let g = wgc.grab(
                &self.device,
                &self.context,
                &mut self.frame,
                &mut self.surface_width,
                &mut self.surface_height,
            )?;
            if g == Grab::NewFrame {
                self.received_frames += 1;
            }
            return Ok(g);
        }
        let Backend::Dxgi(duplication) = &self.backend else {
            unreachable!()
        };
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            let acquired = duplication.AcquireNextFrame(0, &mut info, &mut resource);
            match acquired {
                Ok(()) => {
                    // The duplicated desktop image never contains the cursor.
                    // Track its shape and position, then draw it when visible.
                    let mut shape_changed = false;
                    if info.PointerShapeBufferSize > 0 {
                        if let Some(composer) = self.cursor.as_mut() {
                            match fetch_pointer_shape(
                                duplication,
                                info.PointerShapeBufferSize,
                                &mut self.pointer_shape_buf,
                            ) {
                                Ok(shape) => {
                                    composer.set_shape(&shape, &self.pointer_shape_buf);
                                    shape_changed = true;
                                }
                                Err(e) => {
                                    tracing::debug!(error = %e, "GetFramePointerShape failed")
                                }
                            }
                        }
                    }
                    let prev_visible = self.pointer_visible;
                    let prev_x = self.pointer_x;
                    let prev_y = self.pointer_y;
                    if info.LastMouseUpdateTime != 0 || info.PointerShapeBufferSize > 0 {
                        self.pointer_visible = info.PointerPosition.Visible.as_bool();
                        self.pointer_x = info.PointerPosition.Position.x;
                        self.pointer_y = info.PointerPosition.Position.y;
                    }
                    let pointer_changed = shape_changed
                        || self.pointer_visible != prev_visible
                        || (self.pointer_visible
                            && (self.pointer_x != prev_x || self.pointer_y != prev_y));
                    // Pointer-only DXGI update with no new desktop pixels and
                    // no visible cursor change: release and skip GPU copy.
                    if info.LastPresentTime == 0 && info.AccumulatedFrames == 0 && !pointer_changed {
                        drop(resource);
                        let _ = duplication.ReleaseFrame();
                        self.access_lost_streak = 0;
                        return Ok(Grab::NoChange);
                    }
                    let copy_result =
                        copy_resource(&self.context, self.frame.as_ref(), resource.as_ref());
                    drop(resource);
                    let _ = duplication.ReleaseFrame();
                    copy_result?;
                    if self.pointer_visible {
                        if let (Some(composer), Some(frame)) =
                            (self.cursor.as_mut(), self.frame.as_ref())
                        {
                            composer.draw(
                                frame,
                                self.surface_width,
                                self.surface_height,
                                self.pointer_x,
                                self.pointer_y,
                            );
                        }
                    }
                    self.received_frames += 1;
                    self.access_lost_streak = 0;
                    Ok(Grab::NewFrame)
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => Ok(Grab::NoChange),
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    self.access_lost_streak = self.access_lost_streak.saturating_add(1);
                    if self.access_lost_streak <= 3 || self.access_lost_streak % 30 == 0 {
                        tracing::info!(
                            streak = self.access_lost_streak,
                            "DXGI duplication access lost; reinitializing"
                        );
                    }
                    // A display that cannot be duplicated right now (for
                    // example an exclusive fullscreen game) makes every grab
                    // fail again right after a rebuild. Stop after a few tries
                    // so the engine can restart the capture with a delay
                    // instead of spinning the CPU on stale frames.
                    if self.access_lost_streak > ACCESS_LOST_LIMIT {
                        self.access_lost_streak = 0;
                        return Err(CaptureError::AccessLost(format!(
                            "AcquireNextFrame kept returning ACCESS_LOST ({})",
                            hr_text(&e)
                        )));
                    }
                    if self.access_lost_streak > 1 {
                        std::thread::sleep(Duration::from_millis(30));
                    }
                    match self.rebuild_duplication() {
                        Ok(()) => Ok(Grab::NoChange),
                        Err(err) => Err(CaptureError::AccessLost(format!(
                            "ACCESS_LOST ({}) and reinit failed: {err}",
                            hr_text(&e)
                        ))),
                    }
                }
                Err(e) => Err(CaptureError::Graphics(format!(
                    "AcquireNextFrame: {}",
                    hr_text(&e)
                ))),
            }
        }
    }

    /// Rebuilds the duplication for the same output, retrying for up to two
    /// seconds (for example while the secure desktop is active).
    pub fn rebuild_duplication(&mut self) -> Result<(), CaptureError> {
        if let Backend::Wgc(wgc) = &mut self.backend {
            return wgc.rebuild(self.surface_width, self.surface_height);
        }
        let mut last = String::new();
        for attempt in 0..20 {
            match unsafe { self.try_rebuild() } {
                Ok(()) => {
                    self.recoveries = self.recoveries.saturating_add(1);
                    tracing::info!(
                        attempts = attempt + 1,
                        width = self.surface_width,
                        height = self.surface_height,
                        "DXGI duplication rebuilt"
                    );
                    return Ok(());
                }
                Err(e) => {
                    last = e.to_string();
                    if attempt < 19 {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        }
        Err(CaptureError::AccessLost(last))
    }

    unsafe fn try_rebuild(&mut self) -> Result<(), CaptureError> {
        unsafe {
            let dxgi_device: IDXGIDevice = self
                .device
                .cast()
                .map_err(|e| graphics_err("ID3D11Device -> IDXGIDevice", e))?;
            let adapter: IDXGIAdapter = dxgi_device
                .GetAdapter()
                .map_err(|e| graphics_err("IDXGIDevice::GetAdapter", e))?;
            let mut index = 0u32;
            loop {
                let output = match adapter.EnumOutputs(index) {
                    Ok(o) => o,
                    Err(_) => {
                        return Err(CaptureError::AccessLost(format!(
                            "output {} not found",
                            self.output_name
                        )));
                    }
                };
                index += 1;
                let desc = output
                    .GetDesc()
                    .map_err(|e| graphics_err("IDXGIOutput::GetDesc", e))?;
                if wide_name(&desc.DeviceName) != self.output_name {
                    continue;
                }
                let rect = desc.DesktopCoordinates;
                let width = (rect.right - rect.left).max(0) as u32;
                let height = (rect.bottom - rect.top).max(0) as u32;
                if width == 0 || height == 0 {
                    return Err(CaptureError::AccessLost("output has zero size".into()));
                }
                let output1: IDXGIOutput1 = output
                    .cast()
                    .map_err(|e| graphics_err("IDXGIOutput1", e))?;
                let duplication = output1
                    .DuplicateOutput(&self.device)
                    .map_err(|e| CaptureError::AccessLost(format!("DuplicateOutput: {}", hr_text(&e))))?;
                // Success: swap in the new duplication and refresh the layout.
                let rotation = rotation_degrees(desc.Rotation);
                if (width, height) != (self.surface_width, self.surface_height) {
                    self.frame = Some(make_frame_texture(&self.device, width, height, true)?);
                }
                self.backend = Backend::Dxgi(duplication);
                self.surface_width = width;
                self.surface_height = height;
                self.rotation_degrees = rotation;
                // The new duplication reports the pointer again with its first frame.
                self.pointer_visible = false;
                return Ok(());
            }
        }
    }
}

fn copy_resource(
    context: &ID3D11DeviceContext,
    frame: Option<&ID3D11Texture2D>,
    resource: Option<&IDXGIResource>,
) -> Result<(), CaptureError> {
    let resource = resource
        .ok_or_else(|| CaptureError::Graphics("AcquireNextFrame returned no surface".into()))?;
    let texture: ID3D11Texture2D = resource
        .cast()
        .map_err(|e| graphics_err("IDXGIResource -> ID3D11Texture2D", e))?;
    let Some(frame) = frame else {
        return Err(CaptureError::Graphics("frame texture missing".into()));
    };
    unsafe {
        // GPU -> GPU copy; the duplication surface is released right after.
        context.CopyResource(frame, &texture);
    }
    Ok(())
}

fn fetch_pointer_shape(
    duplication: &IDXGIOutputDuplication,
    buffer_size: u32,
    data: &mut Vec<u8>,
) -> Result<DXGI_OUTDUPL_POINTER_SHAPE_INFO, CaptureError> {
    unsafe {
        let mut required = 0u32;
        let mut info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
        let size = buffer_size as usize;
        if size == 0 {
            return Err(CaptureError::Graphics("empty pointer shape".into()));
        }
        if data.len() < size {
            data.resize(size, 0);
        }
        duplication
            .GetFramePointerShape(
                buffer_size,
                data.as_mut_ptr() as *mut core::ffi::c_void,
                &mut required,
                &mut info,
            )
            .map_err(|e| CaptureError::Graphics(format!("GetFramePointerShape: {}", hr_text(&e))))?;
        data.truncate((required as usize).min(data.len()));
        Ok(info)
    }
}

fn adapter_luid(desc: &DXGI_ADAPTER_DESC1) -> u64 {
    ((desc.AdapterLuid.HighPart as u32 as u64) << 32) | desc.AdapterLuid.LowPart as u64
}

fn rotation_degrees(rotation: DXGI_MODE_ROTATION) -> u32 {
    if rotation == DXGI_MODE_ROTATION_ROTATE90 {
        90
    } else if rotation == DXGI_MODE_ROTATION_ROTATE180 {
        180
    } else if rotation == DXGI_MODE_ROTATION_ROTATE270 {
        270
    } else {
        0
    }
}

fn wide_name(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

fn create_device(
    adapter: &IDXGIAdapter1,
) -> Result<(ID3D11Device, ID3D11DeviceContext), CaptureError> {
    let levels = [D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1];
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE(std::ptr::null_mut()),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| graphics_err("D3D11CreateDevice", e))?;
    }
    let device = device.ok_or_else(|| CaptureError::Graphics("D3D11 device is null".into()))?;
    let context =
        context.ok_or_else(|| CaptureError::Graphics("D3D11 context is null".into()))?;
    Ok((device, context))
}

fn make_frame_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    render_target: bool,
) -> Result<ID3D11Texture2D, CaptureError> {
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
        // Render target only when the GPU cursor overlay is drawn onto this texture.
        BindFlags: if render_target {
            D3D11_BIND_RENDER_TARGET.0 as u32
        } else {
            0
        },
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    unsafe {
        let mut texture: Option<ID3D11Texture2D> = None;
        device
            .CreateTexture2D(&desc, None, Some(&mut texture))
            .map_err(|e| graphics_err("CreateTexture2D(frame copy)", e))?;
        texture.ok_or_else(|| CaptureError::Graphics("frame copy texture is null".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wgc_fallback_opens_and_captures_on_this_machine() {
        let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
            return;
        };
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(0) }) else {
            return;
        };
        if let Ok(desc) = unsafe { adapter.GetDesc1() } {
            if desc.Flags & 2 != 0 {
                // Headless CI runner (software Basic Render Driver only).
                return;
            }
        }
        let Ok((device, context)) = create_device(&adapter) else {
            return;
        };
        let (mut backend, name, mut w, mut h) = match wgc::WgcBackend::open_primary(&device) {
            Ok(ok) => ok,
            Err(e) => {
                println!("WGC unavailable in this environment: {e}");
                return;
            }
        };
        println!("WGC monitor: {name} {w}x{h}");
        assert!(w > 0 && h > 0);
        let mut tex = Some(make_frame_texture(&device, w, h, false).expect("frame texture"));
        let mut got = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if backend
                .grab(&device, &context, &mut tex, &mut w, &mut h)
                .expect("grab")
                == Grab::NewFrame
            {
                got = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        println!("WGC got frame: {got} ({w}x{h})");
    }
}
