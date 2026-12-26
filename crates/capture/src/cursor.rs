//! Draws the Windows mouse cursor onto duplicated desktop frames.
//!
//! DXGI Desktop Duplication never includes the pointer in the desktop image.
//! The duplication reports the pointer shape and position separately, so this
//! module converts the shape to a small BGRA texture (once per shape change)
//! and draws it over the frame on the GPU with a tiny fragment shader.
//! The pointer is drawn only while the duplication reports it as visible:
//! games that show their own cursor keep it in the desktop image, and games
//! that hide the system cursor (or clip it) do not get a cursor drawn.

use crate::{CaptureError, hr_text};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR,
    DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR, DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME,
};
use windows::core::{Interface, PCSTR, s};

const SHADERS: &[u8] = br#"
cbuffer CursorRect : register(b0) { float4 rect; };
struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
VSOut VSMain(uint id : SV_VertexID) {
    float2 c = float2((id == 2 || id == 3) ? 1.0 : 0.0,
                      (id == 1 || id == 3) ? 1.0 : 0.0);
    VSOut o;
    o.pos = float4(lerp(rect.x, rect.z, c.x), lerp(rect.y, rect.w, c.y), 0.0, 1.0);
    o.uv = c;
    return o;
}
Texture2D cursorTex : register(t0);
SamplerState cursorSamp : register(s0);
float4 PSMain(VSOut i) : SV_Target {
    return cursorTex.Sample(cursorSamp, i.uv);
}
"#;

pub(crate) struct CursorComposer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    sampler: ID3D11SamplerState,
    cb: ID3D11Buffer,
    cursor_srv: Option<ID3D11ShaderResourceView>,
    cursor_w: u32,
    cursor_h: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    /// Cached render-target view for the frame texture (rebuilt on resize).
    rtv_target: Option<(ID3D11Texture2D, ID3D11RenderTargetView)>,
}

impl CursorComposer {
    pub(crate) fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<Self, CaptureError> {
        unsafe {
            let vs_blob = compile(s!("VSMain"), s!("vs_4_0"))?;
            let ps_blob = compile(s!("PSMain"), s!("ps_4_0"))?;
            let mut vs: Option<ID3D11VertexShader> = None;
            device
                .CreateVertexShader(blob_bytes(&vs_blob), None, Some(&mut vs))
                .map_err(|e| shader_err("CreateVertexShader", e))?;
            let mut ps: Option<ID3D11PixelShader> = None;
            device
                .CreatePixelShader(blob_bytes(&ps_blob), None, Some(&mut ps))
                .map_err(|e| shader_err("CreatePixelShader", e))?;
            let vs = vs.ok_or_else(|| CaptureError::Graphics("cursor vertex shader is null".into()))?;
            let ps = ps.ok_or_else(|| CaptureError::Graphics("cursor pixel shader is null".into()))?;

            // Premultiplied alpha: the cursor bitmap already has premultiplied
            // color, so source is added as-is over the inverse-alpha desktop.
            let rt = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend_desc = D3D11_BLEND_DESC::default();
            blend_desc.RenderTarget[0] = rt;
            let mut blend: Option<ID3D11BlendState> = None;
            device
                .CreateBlendState(&blend_desc, Some(&mut blend))
                .map_err(|e| shader_err("CreateBlendState", e))?;
            let blend = blend.ok_or_else(|| CaptureError::Graphics("cursor blend state is null".into()))?;

            let raster_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                FrontCounterClockwise: false.into(),
                DepthBias: 0,
                DepthBiasClamp: 0.0,
                SlopeScaledDepthBias: 0.0,
                DepthClipEnable: true.into(),
                ScissorEnable: false.into(),
                MultisampleEnable: false.into(),
                AntialiasedLineEnable: false.into(),
            };
            let mut raster: Option<ID3D11RasterizerState> = None;
            device
                .CreateRasterizerState(&raster_desc, Some(&mut raster))
                .map_err(|e| shader_err("CreateRasterizerState", e))?;
            let raster = raster.ok_or_else(|| CaptureError::Graphics("cursor raster state is null".into()))?;

            let sampler_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: 0.0,
            };
            let mut sampler: Option<ID3D11SamplerState> = None;
            device
                .CreateSamplerState(&sampler_desc, Some(&mut sampler))
                .map_err(|e| shader_err("CreateSamplerState", e))?;
            let sampler = sampler.ok_or_else(|| CaptureError::Graphics("cursor sampler state is null".into()))?;

            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut cb: Option<ID3D11Buffer> = None;
            device
                .CreateBuffer(&cb_desc, None, Some(&mut cb))
                .map_err(|e| shader_err("CreateBuffer(cursor rect)", e))?;
            let cb = cb.ok_or_else(|| CaptureError::Graphics("cursor constant buffer is null".into()))?;

            Ok(Self {
                device: device.clone(),
                context: context.clone(),
                vs,
                ps,
                blend,
                raster,
                sampler,
                cb,
                cursor_srv: None,
                cursor_w: 0,
                cursor_h: 0,
                hotspot_x: 0,
                hotspot_y: 0,
                rtv_target: None,
            })
        }
    }

    /// Replaces the cursor bitmap. `data` is the buffer returned by
    /// `IDXGIOutputDuplication::GetFramePointerShape`.
    pub(crate) fn set_shape(&mut self, info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, data: &[u8]) {
        let shape_type = info.Type;
        if shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MONOCHROME.0 as u32 {
            self.set_monochrome_shape(info, data);
            return;
        }
        let masked = shape_type == DXGI_OUTDUPL_POINTER_SHAPE_TYPE_MASKED_COLOR.0 as u32;
        if shape_type != DXGI_OUTDUPL_POINTER_SHAPE_TYPE_COLOR.0 as u32 && !masked {
            return;
        }
        let w = info.Width;
        let h = info.Height;
        let pitch = info.Pitch as usize;
        let row = w as usize * 4;
        if w == 0 || h == 0 || pitch < row {
            return;
        }
        let mut pixels = vec![0u8; row * h as usize];
        for y in 0..h as usize {
            let src = y * pitch;
            let Some(s) = data.get(src..src + row) else {
                return;
            };
            let dst = y * row;
            pixels[dst..dst + row].copy_from_slice(s);
        }
        if masked {
            // Masked-color pointers use alpha 0 for "invert desktop"; draw
            // those pixels opaque black instead (rare legacy cursors).
            for px in pixels.chunks_exact_mut(4) {
                if px[3] == 0 {
                    px[..3].fill(0);
                    px[3] = 255;
                } else {
                    px[3] = 255;
                }
            }
        }
        if self.upload_cursor(w, h, &pixels) {
            self.hotspot_x = info.HotSpot.x;
            self.hotspot_y = info.HotSpot.y;
        }
    }

    fn set_monochrome_shape(&mut self, info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO, data: &[u8]) {
        let w = info.Width;
        let h = info.Height / 2;
        let pitch = info.Pitch as usize;
        let mask_len = pitch.saturating_mul(h as usize);
        if w == 0 || h == 0 || pitch == 0 || data.len() < mask_len.saturating_mul(2) {
            return;
        }
        let row = w as usize * 4;
        let mut pixels = vec![0u8; row * h as usize];
        for y in 0..h as usize {
            let and_row = y * pitch;
            let xor_row = mask_len + y * pitch;
            for x in 0..w as usize {
                let and_bit = mono_bit(data, and_row, x);
                let xor_bit = mono_bit(data, xor_row, x);
                let dst = y * row + x * 4;
                match (and_bit, xor_bit) {
                    // AND=1, XOR=0: keep the desktop pixel (transparent).
                    (true, false) => {}
                    // AND=0, XOR=0: opaque black.
                    (false, false) => pixels[dst + 3] = 255,
                    // AND=0, XOR=1: opaque white.
                    (false, true) | (true, true) => {
                        pixels[dst] = 255;
                        pixels[dst + 1] = 255;
                        pixels[dst + 2] = 255;
                        pixels[dst + 3] = 255;
                    }
                }
            }
        }
        if self.upload_cursor(w, h, &pixels) {
            self.hotspot_x = info.HotSpot.x;
            self.hotspot_y = info.HotSpot.y;
        }
    }

    fn upload_cursor(&mut self, w: u32, h: u32, pixels: &[u8]) -> bool {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr() as *const core::ffi::c_void,
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        unsafe {
            let mut tex: Option<ID3D11Texture2D> = None;
            if let Err(e) = self.device.CreateTexture2D(&desc, Some(&init), Some(&mut tex)) {
                tracing::debug!(error = %hr_text(&e), "cursor texture creation failed");
                return false;
            }
            let Some(tex) = tex else {
                return false;
            };
            let mut srv: Option<ID3D11ShaderResourceView> = None;
            if let Err(e) = self.device.CreateShaderResourceView(&tex, None, Some(&mut srv)) {
                tracing::debug!(error = %hr_text(&e), "cursor texture view failed");
                return false;
            }
            let Some(srv) = srv else {
                return false;
            };
            self.cursor_srv = Some(srv);
            self.cursor_w = w;
            self.cursor_h = h;
            true
        }
    }

    /// Draws the cursor at desktop position (`x`, `y`) onto the frame texture.
    /// The caller passes only frames freshly copied from the desktop surface,
    /// so the cursor never smears or stays behind when it moves or hides.
    pub(crate) fn draw(
        &mut self,
        frame: &ID3D11Texture2D,
        frame_w: u32,
        frame_h: u32,
        x: i32,
        y: i32,
    ) {
        let Some(srv) = self.cursor_srv.clone() else {
            return;
        };
        if frame_w == 0 || frame_h == 0 || self.cursor_w == 0 || self.cursor_h == 0 {
            return;
        }
        unsafe {
            let needs_rtv = !matches!(
                &self.rtv_target,
                Some((cached, _)) if cached.as_raw() == frame.as_raw()
            );
            if needs_rtv {
                let mut rtv: Option<ID3D11RenderTargetView> = None;
                if let Err(e) = self.device.CreateRenderTargetView(frame, None, Some(&mut rtv)) {
                    tracing::debug!(error = %hr_text(&e), "cursor render target view failed");
                    return;
                }
                let Some(rtv) = rtv else {
                    return;
                };
                self.rtv_target = Some((frame.clone(), rtv));
            }
            let Some((_, rtv)) = self.rtv_target.as_ref() else {
                return;
            };
            let left = (x - self.hotspot_x) as f32;
            let top = (y - self.hotspot_y) as f32;
            let right = left + self.cursor_w as f32;
            let bottom = top + self.cursor_h as f32;
            let fw = frame_w as f32;
            let fh = frame_h as f32;
            let rect: [f32; 4] = [
                left / fw * 2.0 - 1.0,
                1.0 - top / fh * 2.0,
                right / fw * 2.0 - 1.0,
                1.0 - bottom / fh * 2.0,
            ];
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            if let Err(e) = self.context.Map(
                &self.cb,
                0,
                D3D11_MAP_WRITE_DISCARD,
                0,
                Some(&mut mapped),
            ) {
                tracing::debug!(error = %hr_text(&e), "cursor rect upload failed");
                return;
            }
            std::ptr::copy_nonoverlapping(
                rect.as_ptr() as *const u8,
                mapped.pData as *mut u8,
                std::mem::size_of::<[f32; 4]>(),
            );
            self.context.Unmap(&self.cb, 0);

            let viewport = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: fw,
                Height: fh,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.context.RSSetViewports(Some(&[viewport]));
            self.context
                .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.context.OMSetBlendState(&self.blend, None, 0xFFFF_FFFF);
            self.context.RSSetState(&self.raster);
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            self.context.IASetInputLayout(None);
            self.context.VSSetShader(&self.vs, None);
            self.context.PSSetShader(&self.ps, None);
            self.context
                .VSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            self.context
                .PSSetShaderResources(0, Some(&[Some(srv)]));
            self.context
                .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.context.Draw(4, 0);
            // Unbind so the converter can read the frame texture next.
            self.context.OMSetRenderTargets(None, None);
            self.context.PSSetShaderResources(0, Some(&[None]));
        }
    }
}

fn mono_bit(data: &[u8], row_off: usize, x: usize) -> bool {
    let byte = row_off + x / 8;
    data.get(byte)
        .map(|b| (b >> (7 - (x % 8))) & 1 != 0)
        .unwrap_or(false)
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    unsafe {
        let ptr = blob.GetBufferPointer() as *const u8;
        std::slice::from_raw_parts(ptr, blob.GetBufferSize())
    }
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob, CaptureError> {
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;
        let res = D3DCompile(
            SHADERS.as_ptr() as *const core::ffi::c_void,
            SHADERS.len(),
            PCSTR::null(),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut blob,
            Some(&mut errors),
        );
        match res {
            Ok(()) => blob.ok_or_else(|| {
                CaptureError::Graphics("cursor shader compiler returned no bytecode".into())
            }),
            Err(e) => {
                let detail = errors
                    .as_ref()
                    .map(|b| String::from_utf8_lossy(blob_bytes(b)).into_owned())
                    .unwrap_or_default();
                Err(CaptureError::Graphics(format!(
                    "cursor shader compile: {} {detail}",
                    hr_text(&e)
                )))
            }
        }
    }
}

fn shader_err(ctx: &str, e: windows::core::Error) -> CaptureError {
    CaptureError::Graphics(format!("{ctx}: {}", hr_text(&e)))
}
