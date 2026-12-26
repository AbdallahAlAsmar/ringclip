//! `Windows.Graphics.Capture` (WGC) fallback for hybrid / Optimus laptops.
//!
//! On laptops where the display is wired to an integrated GPU (for example
//! Intel UHD/Iris) and the app runs on a discrete GPU (for example NVIDIA
//! GeForce MX330), `IDXGIOutput1::DuplicateOutput` returns
//! `DXGI_ERROR_UNSUPPORTED (0x887A0004)`. WGC goes through the Windows
//! compositor instead and delivers GPU `ID3D11Texture2D` frames directly
//! without CPU readback.

use crate::{CaptureError, Grab, hr_text, make_frame_texture};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTOPRIMARY, MONITORINFOEXW, MonitorFromPoint,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::core::{Interface, factory};

pub(crate) struct WgcBackend {
    winrt_device: IDirect3DDevice,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    _item: GraphicsCaptureItem,
}

impl WgcBackend {
    pub(crate) fn open_primary(device: &ID3D11Device) -> Result<(Self, String, u32, u32), CaptureError> {
        unsafe {
            // WinRT must be initialized on this thread before using WGC factories.
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
        let supported = GraphicsCaptureSession::IsSupported().unwrap_or(false);
        if !supported {
            return Err(CaptureError::Unavailable(
                "Windows.Graphics.Capture is not supported on this Windows version".into(),
            ));
        }
        let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
        if monitor.0.is_null() {
            return Err(CaptureError::Unavailable("no primary monitor found".into()));
        }
        let output_name = monitor_name(monitor).unwrap_or_else(|| "Primary monitor".into());
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let dxgi_device: IDXGIDevice = device
            .cast()
            .map_err(|e| CaptureError::Graphics(format!("ID3D11Device -> IDXGIDevice: {}", hr_text(&e))))?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device) }.map_err(|e| {
            CaptureError::Unavailable(format!("CreateDirect3D11DeviceFromDXGIDevice: {}", hr_text(&e)))
        })?;
        let winrt_device: IDirect3DDevice = inspectable
            .cast()
            .map_err(|e| CaptureError::Unavailable(format!("IDirect3DDevice cast: {}", hr_text(&e))))?;
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(|e| {
            CaptureError::Unavailable(format!("IGraphicsCaptureItemInterop factory: {}", hr_text(&e)))
        })?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(monitor) }.map_err(|e| {
            CaptureError::Unavailable(format!("CreateForMonitor: {}", hr_text(&e)))
        })?;
        let size = item
            .Size()
            .map_err(|e| CaptureError::Unavailable(format!("GraphicsCaptureItem::Size: {}", hr_text(&e))))?;
        let width = size.Width.max(0) as u32;
        let height = size.Height.max(0) as u32;
        if width == 0 || height == 0 {
            return Err(CaptureError::Unavailable("monitor capture item has zero size".into()));
        }
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            size,
        )
        .map_err(|e| {
            CaptureError::Unavailable(format!("Direct3D11CaptureFramePool::CreateFreeThreaded: {}", hr_text(&e)))
        })?;
        let session = frame_pool.CreateCaptureSession(&item).map_err(|e| {
            let _ = frame_pool.Close();
            CaptureError::Unavailable(format!("CreateCaptureSession: {}", hr_text(&e)))
        })?;
        // Best-effort borderless capture on Windows 11 21H2+ and cursor capture.
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(true);
        if let Err(e) = session.StartCapture() {
            let _ = session.Close();
            let _ = frame_pool.Close();
            return Err(CaptureError::Unavailable(format!("StartCapture: {}", hr_text(&e))));
        }
        Ok((
            Self {
                winrt_device,
                frame_pool,
                session,
                _item: item,
            },
            output_name,
            width,
            height,
        ))
    }

    pub(crate) fn grab(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        frame_tex: &mut Option<ID3D11Texture2D>,
        surface_width: &mut u32,
        surface_height: &mut u32,
    ) -> Result<Grab, CaptureError> {
        // Drain any queued frames first and keep only the newest one so we
        // never run Surface()/GetInterface()/CopyResource() on discarded frames.
        let mut latest = None;
        loop {
            let frame = match self.frame_pool.TryGetNextFrame() {
                Ok(f) => f,
                Err(e) if e.code().is_ok() => break,
                Err(e) => {
                    tracing::debug!(error = %hr_text(&e), "WGC TryGetNextFrame returned error");
                    break;
                }
            };
            if let Some(prev) = latest.replace(frame) {
                let _ = prev.Close();
            }
        }
        let Some(frame) = latest else {
            return Ok(Grab::NoChange);
        };
        let mut got_new = false;
        let copy_res = (|| -> Result<(), CaptureError> {
            let surface = frame.Surface().map_err(|e| {
                CaptureError::Graphics(format!("WGC frame.Surface: {}", hr_text(&e)))
            })?;
            let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(|e| {
                CaptureError::Graphics(format!("WGC IDirect3DDxgiInterfaceAccess: {}", hr_text(&e)))
            })?;
            let src: ID3D11Texture2D = unsafe { access.GetInterface() }.map_err(|e| {
                CaptureError::Graphics(format!("WGC GetInterface<ID3D11Texture2D>: {}", hr_text(&e)))
            })?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe {
                src.GetDesc(&mut desc);
            }
            if desc.Width == 0 || desc.Height == 0 {
                return Ok(());
            }
            if desc.Width != *surface_width || desc.Height != *surface_height || frame_tex.is_none()
            {
                *frame_tex = Some(make_frame_texture(device, desc.Width, desc.Height, false)?);
                *surface_width = desc.Width;
                *surface_height = desc.Height;
                let _ = self.frame_pool.Recreate(
                    &self.winrt_device,
                    DirectXPixelFormat::B8G8R8A8UIntNormalized,
                    2,
                    SizeInt32 {
                        Width: desc.Width as i32,
                        Height: desc.Height as i32,
                    },
                );
            }
            if let Some(dst) = frame_tex.as_ref() {
                unsafe {
                    context.CopyResource(dst, &src);
                }
                got_new = true;
            }
            Ok(())
        })();
        let _ = frame.Close();
        copy_res?;
        Ok(if got_new { Grab::NewFrame } else { Grab::NoChange })
    }

    pub(crate) fn rebuild(&mut self, width: u32, height: u32) -> Result<(), CaptureError> {
        let _ = self.frame_pool.Recreate(
            &self.winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            SizeInt32 {
                Width: width.max(1) as i32,
                Height: height.max(1) as i32,
            },
        );
        Ok(())
    }
}

impl Drop for WgcBackend {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

fn monitor_name(monitor: HMONITOR) -> Option<String> {
    unsafe {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(monitor, (&raw mut info).cast()).as_bool() {
            return None;
        }
        let len = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        let text = String::from_utf16_lossy(&info.szDevice[..len]);
        if text.is_empty() { None } else { Some(text) }
    }
}
