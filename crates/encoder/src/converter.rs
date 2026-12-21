//! GPU color conversion for the encoder input.
//!
//! A D3D11 video processor converts the desktop-captured BGRA texture into
//! NV12 (BT.709, limited range) on the same D3D11 device the encoder uses.
//! The NV12 result stays in a GPU texture: it is never mapped or copied on
//! the CPU.

use crate::EncodeError;
use crate::mf::fmt_err;
use std::mem::ManuallyDrop;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;

/// Number of NV12 target textures used round-robin, so a texture still held
/// by the asynchronous hardware encoder is never overwritten.
const GPU_TARGETS: usize = 4;

fn conv_err(ctx: &str, e: windows::core::Error) -> EncodeError {
    EncodeError::Converter(format!("{ctx}: {}", fmt_err(&e)))
}

/// Converts BGRA desktop frames to NV12 textures (one per call, round-robin).
pub struct Nv12Converter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    proc_enum: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    targets: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)>,
    /// Cached input view for the last source texture pointer (strong ref prevents reuse).
    cached_input: Option<(ID3D11Texture2D, ID3D11VideoProcessorInputView)>,
    next: usize,
    input_size: (u32, u32),
    output_size: (u32, u32),
    rotation: D3D11_VIDEO_PROCESSOR_ROTATION,
}

impl Nv12Converter {
    /// Creates the video processor for `input_width` x `input_height` BGRA
    /// textures and `output_width` x `output_height` NV12 textures.
    /// `rotation_degrees` is 0, 90, 180 or 270.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        input_width: u32,
        input_height: u32,
        output_width: u32,
        output_height: u32,
        fps: u32,
        rotation_degrees: u32,
    ) -> Result<Self, EncodeError> {
        if input_width == 0 || input_height == 0 || output_width == 0 || output_height == 0 {
            return Err(EncodeError::Converter("zero frame dimension".into()));
        }
        unsafe {
            let video_device: ID3D11VideoDevice = device.cast().map_err(|e| conv_err("ID3D11VideoDevice", e))?;
            let video_context: ID3D11VideoContext = context.cast().map_err(|e| conv_err("ID3D11VideoContext", e))?;
            let rate = DXGI_RATIONAL {
                Numerator: fps.max(1),
                Denominator: 1,
            };
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: input_width,
                InputHeight: input_height,
                OutputFrameRate: rate,
                OutputWidth: output_width,
                OutputHeight: output_height,
                // Prefer the cheapest conversion path: this runs 30-60 times per second.
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let proc_enum = video_device
                .CreateVideoProcessorEnumerator(&desc)
                .map_err(|e| conv_err("CreateVideoProcessorEnumerator", e))?;
            let input_support = proc_enum
                .CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM)
                .map_err(|e| conv_err("CheckVideoProcessorFormat(BGRA)", e))?;
            if input_support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 == 0 {
                return Err(EncodeError::Converter(
                    "the GPU video processor cannot read BGRA textures".into(),
                ));
            }
            let output_support = proc_enum
                .CheckVideoProcessorFormat(DXGI_FORMAT_NV12)
                .map_err(|e| conv_err("CheckVideoProcessorFormat(NV12)", e))?;
            if output_support & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0 {
                return Err(EncodeError::Converter(
                    "the GPU video processor cannot write NV12 textures".into(),
                ));
            }
            let rotation = match rotation_degrees {
                90 => D3D11_VIDEO_PROCESSOR_ROTATION_90,
                180 => D3D11_VIDEO_PROCESSOR_ROTATION_180,
                270 => D3D11_VIDEO_PROCESSOR_ROTATION_270,
                _ => D3D11_VIDEO_PROCESSOR_ROTATION_IDENTITY,
            };
            if rotation_degrees == 180 || rotation_degrees == 90 || rotation_degrees == 270 {
                let mut caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
                proc_enum
                    .GetVideoProcessorCaps(&mut caps)
                    .map_err(|e| conv_err("GetVideoProcessorCaps", e))?;
                if caps.FeatureCaps & D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ROTATION.0 as u32 == 0 {
                    return Err(EncodeError::Converter(
                        "the GPU video processor cannot rotate the display output".into(),
                    ));
                }
            }
            let processor = video_device
                .CreateVideoProcessor(&proc_enum, 0)
                .map_err(|e| conv_err("CreateVideoProcessor", e))?;
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            // Keep the driver from applying denoise / sharpening / skin tone "enhancements".
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let src = RECT {
                left: 0,
                top: 0,
                right: input_width as i32,
                bottom: input_height as i32,
            };
            let dst = RECT {
                left: 0,
                top: 0,
                right: output_width as i32,
                bottom: output_height as i32,
            };
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst));
            if rotation_degrees == 90 || rotation_degrees == 180 || rotation_degrees == 270 {
                video_context.VideoProcessorSetStreamRotation(&processor, 0, true, rotation);
            }
            // Desktop is full-range sRGB; output BT.709 limited range.
            match video_context.cast::<ID3D11VideoContext1>() {
                Ok(c1) => {
                    c1.VideoProcessorSetStreamColorSpace1(
                        &processor,
                        0,
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                    );
                    c1.VideoProcessorSetOutputColorSpace1(
                        &processor,
                        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                    );
                }
                Err(_) => {
                    tracing::warn!(
                        "ID3D11VideoContext1 unavailable; using driver-default color space"
                    );
                }
            }

            let mut targets = Vec::with_capacity(GPU_TARGETS);
            for _ in 0..GPU_TARGETS {
                let tex = create_nv12_texture(device, output_width, output_height)?;
                let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                };
                let mut view: Option<ID3D11VideoProcessorOutputView> = None;
                video_device
                    .CreateVideoProcessorOutputView(&tex, &proc_enum, &view_desc, Some(&mut view))
                    .map_err(|e| conv_err("CreateVideoProcessorOutputView", e))?;
                let view = view.ok_or_else(|| EncodeError::Converter("output view is null".into()))?;
                targets.push((tex, view));
            }
            Ok(Self {
                video_device,
                video_context,
                proc_enum,
                processor,
                targets,
                cached_input: None,
                next: 0,
                input_size: (input_width, input_height),
                output_size: (output_width, output_height),
                rotation,
            })
        }
    }

    /// Input (desktop surface) dimensions expected by [`Self::convert`].
    pub fn input_size(&self) -> (u32, u32) {
        self.input_size
    }

    /// Output NV12 dimensions.
    pub fn output_size(&self) -> (u32, u32) {
        self.output_size
    }

    /// Rotation applied to the input frames (identity when 0 degrees).
    pub fn rotation(&self) -> D3D11_VIDEO_PROCESSOR_ROTATION {
        self.rotation
    }

    /// Converts one BGRA texture on the GPU and returns the next NV12 texture.
    pub fn convert(&mut self, bgra: &ID3D11Texture2D) -> Result<ID3D11Texture2D, EncodeError> {
        let (tex, out_view) = &self.targets[self.next];
        self.next = (self.next + 1) % self.targets.len();
        let needs_new_view = !matches!(
            &self.cached_input,
            Some((cached_tex, _)) if cached_tex.as_raw() == bgra.as_raw()
        );
        if needs_new_view {
            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
            unsafe {
                self.video_device
                    .CreateVideoProcessorInputView(
                        bgra,
                        &self.proc_enum,
                        &in_desc,
                        Some(&mut in_view),
                    )
                    .map_err(|e| conv_err("CreateVideoProcessorInputView", e))?;
            }
            let view = in_view
                .ok_or_else(|| EncodeError::Converter("input view is null".into()))?;
            self.cached_input = Some((bgra.clone(), view));
        }
        let (_, in_view) = self.cached_input.as_ref().expect("input view cached");
        unsafe {
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(in_view.clone())),
                ..Default::default()
            };
            let result = self.video_context.VideoProcessorBlt(
                &self.processor,
                out_view,
                0,
                std::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            result.map_err(|e| conv_err("VideoProcessorBlt", e))?;
        }
        Ok(tex.clone())
    }
}

fn create_nv12_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, EncodeError> {
    let mut desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        // Render target is required for the video processor output view; the
        // video-encoder bind flag is only a locality hint for the driver.
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    unsafe {
        let mut tex: Option<ID3D11Texture2D> = None;
        if device.CreateTexture2D(&desc, None, Some(&mut tex)).is_err() {
            desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
            device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .map_err(|e| conv_err("CreateTexture2D(NV12)", e))?;
        }
        tex.ok_or_else(|| EncodeError::Converter("CreateTexture2D(NV12) returned null".into()))
    }
}
