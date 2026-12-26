//! Hardware H.264 / HEVC encoder built on Media Foundation hardware encoder
//! MFTs (NVENC / AMF / Quick Sync proxy MFTs).
//!
//! Hardware MFTs are asynchronous: the encoder is driven by its
//! `METransformNeedInput` / `METransformHaveOutput` events, which are pumped
//! in a small polling loop to give the capture thread a blocking
//! "submit one texture, get the access units" call.

use crate::mf::{
    CODECAPI_AVENC_COMMON_MAX_BITRATE, codecapi_set_bool, codecapi_set_u32, ensure_mf,
    ensure_thread_mta, fmt_err, friendly_name, hardware_activates, make_output_sample,
    output_subtype, sample_bytes, variant_u32,
};
use crate::{EncodeError, VideoCodec};
use ringclip_core::PrecisionTimer;
use ringclip_core::nalu::{self, NalFormat};
use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::*;
use windows::core::Interface;

/// Time an asynchronous encoder may take to answer one input.
const ENCODER_TIMEOUT: Duration = Duration::from_millis(2000);

/// One compressed video access unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVideoFrame {
    /// H.264/HEVC access unit (Annex-B or length-prefixed).
    pub data: Vec<u8>,
    /// Presentation time in 100 ns units (relative to the session epoch).
    pub pts_100ns: i64,
    /// Frame duration in 100 ns units.
    pub duration_100ns: i64,
    /// True when decoding can start at this frame.
    pub keyframe: bool,
}

/// Hardware encoder settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoEncoderConfig {
    /// H.264 or HEVC.
    pub codec: VideoCodec,
    /// Coded width (must be even).
    pub width: u32,
    /// Coded height (must be even).
    pub height: u32,
    /// Target frame rate.
    pub fps: u32,
    /// Average bitrate in bits per second.
    pub bitrate_bps: u32,
    /// Interval between forced key frames in frames (starts a new GOP).
    pub gop_frames: u32,
}

impl VideoEncoderConfig {
    /// Nominal frame duration in 100 ns units.
    pub fn frame_duration_100ns(&self) -> i64 {
        (10_000_000i64 / self.fps.max(1) as i64).max(1)
    }
}

/// Friendly names of the hardware encoder MFTs available for `codec`.
pub fn probe_hardware_encoders(codec: VideoCodec) -> Vec<String> {
    if ensure_mf().is_err() {
        return Vec::new();
    }
    let activates = hardware_activates(codec);
    let names = activates.iter().map(friendly_name).collect();
    for activate in &activates {
        unsafe {
            let _ = activate.ShutdownObject();
        }
    }
    names
}

/// True when at least one hardware encoder MFT exists for `codec`.
/// This is a registry-level check; the decisive check is [`HardwareVideoEncoder::open`].
pub fn hardware_encoder_available(codec: VideoCodec) -> bool {
    !probe_hardware_encoders(codec).is_empty()
}

struct OutputStreamInfo {
    provides_samples: bool,
    size: u32,
    alignment: u32,
}

/// A hardware video encoder bound to a D3D11 device.
pub struct HardwareVideoEncoder {
    transform: IMFTransform,
    // The device manager must outlive the transform's use of the device.
    _manager: IMFDXGIDeviceManager,
    activate: IMFActivate,
    events: Option<IMFMediaEventGenerator>,
    codec_api: Option<ICodecAPI>,
    name: String,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: u32,
    frame_duration_100ns: i64,
    out: OutputStreamInfo,
    /// Reused caller-allocated output sample when `!out.provides_samples`.
    reusable_out_sample: Option<IMFSample>,
    /// Bounded cache mapping `ID3D11Texture2D` pointer -> `(IMFMediaBuffer, contiguous_len)`.
    nv12_buffers: Vec<(usize, IMFMediaBuffer, u32)>,
    /// Latest sequence header (SPS/PPS in Annex-B) reported by the output type.
    headers: Vec<u8>,
    need_input: u32,
    have_output: u32,
    pending_pts: VecDeque<i64>,
    last_submitted_pts: i64,
    force_key_pending: bool,
    frames_submitted: u64,
    frames_emitted: u64,
    stream_changes: u32,
    /// Low-CPU wait used while polling the asynchronous MFT event queue.
    timer: Option<PrecisionTimer>,
}

impl HardwareVideoEncoder {
    /// Opens the first hardware encoder MFT for `cfg.codec` that belongs to
    /// the same GPU adapter as `device` and accepts NV12 input on it.
    ///
    /// Returns [`EncodeError::NoHardwareEncoder`] when no hardware encoder
    /// exists for the codec, and [`EncodeError::Encoder`] when encoders exist
    /// but all of them refuse this device or configuration.
    pub fn open(
        device: &ID3D11Device,
        adapter_luid: u64,
        cfg: VideoEncoderConfig,
    ) -> Result<Self, EncodeError> {
        ensure_mf().map_err(EncodeError::MediaFoundation)?;
        ensure_thread_mta();
        if cfg.width == 0 || cfg.height == 0 || cfg.width % 2 != 0 || cfg.height % 2 != 0 {
            return Err(EncodeError::Unsupported(format!(
                "video size {}x{} must be non-zero and even",
                cfg.width, cfg.height
            )));
        }
        let activates = hardware_activates(cfg.codec);
        if activates.is_empty() {
            return Err(EncodeError::NoHardwareEncoder(format!(
                "no hardware {} encoder MFT found (NVENC / AMF / Quick Sync)",
                cfg.codec.label()
            )));
        }
        let mut errors: Vec<String> = Vec::new();
        for activate in activates {
            let name = friendly_name(&activate);
            unsafe {
                // Only use an encoder on the same adapter as the D3D11 device
                // that holds the textures (hybrid laptops have two GPUs).
                if let Ok(luid) = activate.GetUINT64(&MFT_ENUM_ADAPTER_LUID) {
                    if luid != adapter_luid {
                        errors.push(format!("{name}: on another GPU adapter"));
                        let _ = activate.ShutdownObject();
                        continue;
                    }
                }
            }
            match unsafe { Self::open_one(activate.clone(), device, cfg, name.clone()) } {
                Ok(enc) => {
                    tracing::info!(
                        encoder = %enc.name,
                        codec = ?cfg.codec,
                        width = cfg.width,
                        height = cfg.height,
                        fps = cfg.fps,
                        bitrate_bps = cfg.bitrate_bps,
                        "hardware video encoder ready"
                    );
                    return Ok(enc);
                }
                Err(e) => {
                    tracing::warn!(encoder = %name, error = %e, "hardware encoder refused the configuration");
                    unsafe {
                        let _ = activate.ShutdownObject();
                    }
                    errors.push(format!("{name}: {e}"));
                }
            }
        }
        Err(EncodeError::Encoder(errors.join("; ")))
    }

    unsafe fn open_one(
        activate: IMFActivate,
        device: &ID3D11Device,
        cfg: VideoEncoderConfig,
        name: String,
    ) -> Result<Self, EncodeError> {
        unsafe {
            let enc_err = |ctx: &str, e: windows::core::Error| {
                EncodeError::Encoder(format!("{ctx}: {}", fmt_err(&e)))
            };
            let transform: IMFTransform = activate
                .ActivateObject()
                .map_err(|e| enc_err("ActivateObject", e))?;
            let attrs = transform
                .GetAttributes()
                .map_err(|e| enc_err("GetAttributes", e))?;
            let is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
            if is_async {
                attrs
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                    .map_err(|e| enc_err("MF_TRANSFORM_ASYNC_UNLOCK", e))?;
            }
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            // Zero-copy requires an encoder that runs on a D3D11 device.
            if attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                return Err(EncodeError::Encoder(
                    "encoder MFT is not D3D11-aware (cannot take GPU textures)".into(),
                ));
            }
            let mut token = 0u32;
            let mut manager: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)
                .map_err(|e| enc_err("MFCreateDXGIDeviceManager", e))?;
            let manager = manager
                .ok_or_else(|| EncodeError::Encoder("DXGI device manager is null".into()))?;
            manager
                .ResetDevice(device, token)
                .map_err(|e| enc_err("IMFDXGIDeviceManager::ResetDevice", e))?;
            transform
                .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .map_err(|e| enc_err("MFT_MESSAGE_SET_D3D_MANAGER", e))?;

            let codec_api: Option<ICodecAPI> = transform.cast().ok();
            if let Some(api) = &codec_api {
                let _ = codecapi_set_bool(api, &CODECAPI_AVLowLatencyMode, true);
                // Low-delay VBR keeps the bitrate near the target while letting
                // static desktop frames cost almost nothing; fall back to CBR.
                if !codecapi_set_u32(
                    api,
                    &CODECAPI_AVEncCommonRateControlMode,
                    eAVEncCommonRateControlMode_LowDelayVBR.0 as u32,
                ) {
                    let _ = codecapi_set_u32(
                        api,
                        &CODECAPI_AVEncCommonRateControlMode,
                        eAVEncCommonRateControlMode_CBR.0 as u32,
                    );
                }
                let _ = codecapi_set_u32(api, &CODECAPI_AVEncCommonMeanBitRate, cfg.bitrate_bps);
                let max_bps = cfg.bitrate_bps.saturating_mul(3) / 2;
                let _ = codecapi_set_u32(api, &CODECAPI_AVENC_COMMON_MAX_BITRATE, max_bps);
                // No B-frames: decode order equals presentation order, which the
                // MP4 muxer relies on (no ctts box, simple timestamps).
                let _ = codecapi_set_u32(api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
                let _ = codecapi_set_u32(api, &CODECAPI_AVEncMPVGOPSize, cfg.gop_frames.max(1));
                if cfg.codec == VideoCodec::H264 {
                    let _ = codecapi_set_bool(api, &CODECAPI_AVEncH264CABACEnable, true);
                }
            } else {
                tracing::debug!("encoder MFT has no ICodecAPI; using driver defaults");
            }

            let size = ((cfg.width as u64) << 32) | cfg.height as u64;
            let rate = ((cfg.fps.max(1) as u64) << 32) | 1u64;

            // Output type first: H.264/HEVC hardware encoders expect that order.
            let out = MFCreateMediaType().map_err(|e| enc_err("MFCreateMediaType(out)", e))?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| enc_err("out major type", e))?;
            out.SetGUID(&MF_MT_SUBTYPE, &output_subtype(cfg.codec))
                .map_err(|e| enc_err("out subtype", e))?;
            out.SetUINT32(&MF_MT_AVG_BITRATE, cfg.bitrate_bps)
                .map_err(|e| enc_err("out bitrate", e))?;
            out.SetUINT64(&MF_MT_FRAME_SIZE, size)
                .map_err(|e| enc_err("out frame size", e))?;
            out.SetUINT64(&MF_MT_FRAME_RATE, rate)
                .map_err(|e| enc_err("out frame rate", e))?;
            out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, ((1u64) << 32) | 1)
                .map_err(|e| enc_err("out pixel aspect", e))?;
            out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| enc_err("out interlace", e))?;
            let _ = out.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
            let _ = out.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
            let _ = out.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
            let _ = out.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
            let profile = if cfg.codec == VideoCodec::H264 {
                eAVEncH264VProfile_High.0 as u32
            } else {
                eAVEncH265VProfile_Main_420_8.0 as u32
            };
            let _ = out.SetUINT32(&MF_MT_MPEG2_PROFILE, profile);
            transform
                .SetOutputType(0, &out, 0)
                .map_err(|e| enc_err("SetOutputType", e))?;

            let inp = MFCreateMediaType().map_err(|e| enc_err("MFCreateMediaType(in)", e))?;
            inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| enc_err("in major type", e))?;
            inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)
                .map_err(|e| enc_err("in subtype", e))?;
            inp.SetUINT64(&MF_MT_FRAME_SIZE, size)
                .map_err(|e| enc_err("in frame size", e))?;
            inp.SetUINT64(&MF_MT_FRAME_RATE, rate)
                .map_err(|e| enc_err("in frame rate", e))?;
            inp.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, ((1u64) << 32) | 1)
                .map_err(|e| enc_err("in pixel aspect", e))?;
            inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| enc_err("in interlace", e))?;
            inp.SetUINT32(&MF_MT_DEFAULT_STRIDE, cfg.width)
                .map_err(|e| enc_err("in stride", e))?;
            let _ = inp.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32);
            let _ = inp.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
            let _ = inp.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32);
            let _ = inp.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32);
            transform
                .SetInputType(0, &inp, 0)
                .map_err(|e| enc_err("SetInputType(NV12)", e))?;

            let headers = sequence_header(&transform);
            let info = transform
                .GetOutputStreamInfo(0)
                .map_err(|e| enc_err("GetOutputStreamInfo", e))?;
            let provides_samples = info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32
                != 0;
            let out_size = if info.cbSize > 0 {
                info.cbSize
            } else {
                (cfg.width * cfg.height * 3 / 2).max(1 << 20)
            };
            let events = if is_async {
                Some(
                    transform
                        .cast::<IMFMediaEventGenerator>()
                        .map_err(|e| enc_err("IMFMediaEventGenerator", e))?,
                )
            } else {
                None
            };
            transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)
                .map_err(|e| enc_err("COMMAND_FLUSH", e))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| enc_err("NOTIFY_BEGIN_STREAMING", e))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| enc_err("NOTIFY_START_OF_STREAM", e))?;
            Ok(Self {
                transform,
                _manager: manager,
                activate,
                events,
                codec_api,
                name,
                codec: cfg.codec,
                width: cfg.width,
                height: cfg.height,
                fps: cfg.fps.max(1),
                frame_duration_100ns: cfg.frame_duration_100ns(),
                out: OutputStreamInfo {
                    provides_samples,
                    size: out_size,
                    alignment: info.cbAlignment,
                },
                reusable_out_sample: None,
                nv12_buffers: Vec::with_capacity(8),
                headers,
                need_input: 0,
                have_output: 0,
                pending_pts: VecDeque::with_capacity(8),
                last_submitted_pts: 0,
                force_key_pending: false,
                frames_submitted: 0,
                frames_emitted: 0,
                timer: PrecisionTimer::new(),
                stream_changes: 0,
            })
        }
    }

    /// Friendly name of the encoder MFT in use.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Codec produced by this encoder.
    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    /// Coded dimensions.
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Frame rate.
    pub fn fps(&self) -> u32 {
        self.fps
    }

    /// Number of frames submitted so far.
    pub fn frames_submitted(&self) -> u64 {
        self.frames_submitted
    }

    /// Number of access units produced so far.
    pub fn frames_emitted(&self) -> u64 {
        self.frames_emitted
    }

    /// Requests a key frame for the next submitted texture.
    pub fn request_keyframe(&mut self) {
        self.force_key_pending = true;
    }

    /// Encodes one NV12 texture on the GPU and returns the access units the
    /// encoder produced for it (normally exactly one in low-latency mode).
    ///
    /// `force_key` requests an IDR/key frame; the first frame should always be
    /// a key frame. `pts_100ns` is relative to the session epoch.
    pub fn encode_nv12_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        pts_100ns: i64,
        force_key: bool,
    ) -> Result<Vec<EncodedVideoFrame>, EncodeError> {
        unsafe {
            let key = texture.as_raw() as usize;
            let buffer = if let Some((_, buf, len)) =
                self.nv12_buffers.iter().find(|(k, _, _)| *k == key)
            {
                if *len > 0 {
                    let _ = buf.SetCurrentLength(*len);
                }
                buf.clone()
            } else {
                let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)
                    .map_err(|e| {
                        EncodeError::Encoder(format!("MFCreateDXGISurfaceBuffer: {}", fmt_err(&e)))
                    })?;
                // Some encoders treat a surface buffer without a length as empty.
                let mut contiguous_len = 0u32;
                if let Ok(buffer2d) = buf.cast::<IMF2DBuffer>() {
                    if let Ok(len) = buffer2d.GetContiguousLength() {
                        let _ = buf.SetCurrentLength(len);
                        contiguous_len = len;
                    }
                }
                if self.nv12_buffers.len() >= 8 {
                    self.nv12_buffers.remove(0);
                }
                self.nv12_buffers.push((key, buf.clone(), contiguous_len));
                buf
            };
            let sample = MFCreateSample()
                .map_err(|e| EncodeError::Encoder(format!("MFCreateSample: {}", fmt_err(&e))))?;
            sample
                .AddBuffer(&buffer)
                .map_err(|e| EncodeError::Encoder(format!("AddBuffer: {}", fmt_err(&e))))?;
            sample
                .SetSampleTime(pts_100ns)
                .map_err(|e| EncodeError::Encoder(format!("SetSampleTime: {}", fmt_err(&e))))?;
            sample
                .SetSampleDuration(self.frame_duration_100ns)
                .map_err(|e| EncodeError::Encoder(format!("SetSampleDuration: {}", fmt_err(&e))))?;
            self.submit(sample, pts_100ns, force_key)
        }
    }

    fn submit(
        &mut self,
        sample: IMFSample,
        pts_100ns: i64,
        force_key: bool,
    ) -> Result<Vec<EncodedVideoFrame>, EncodeError> {
        let want_key = force_key || self.force_key_pending;
        if want_key {
            self.force_key_pending = false;
            if let Some(api) = &self.codec_api {
                unsafe {
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &variant_u32(1));
                }
            }
        }
        self.last_submitted_pts = pts_100ns;
        let deadline = Instant::now() + ENCODER_TIMEOUT;
        let mut frames: Vec<EncodedVideoFrame> = Vec::new();

        if self.events.is_some() {
            // Asynchronous hardware MFT: wait until it asks for input, while
            // collecting access units that finished since the previous frame.
            loop {
                self.poll_events()?;
                if self.have_output > 0 {
                    self.drain_outputs(&mut frames)?;
                }
                if self.need_input > 0 {
                    break;
                }
                if Instant::now() >= deadline {
                    return Err(EncodeError::Encoder(
                        "hardware encoder did not respond in time".into(),
                    ));
                }
                self.wait_event(deadline)?;
            }
        }
        unsafe {
            self.transform
                .ProcessInput(0, &sample, 0)
                .map_err(|e| EncodeError::Encoder(format!("ProcessInput: {}", fmt_err(&e))))?;
        }
        if self.events.is_some() {
            self.need_input = self.need_input.saturating_sub(1);
        }
        self.frames_submitted += 1;
        self.pending_pts.push_back(pts_100ns);

        // Harvest any outputs already ready without spin-waiting: frames still
        // in flight in the hardware pipeline are collected on the next submit.
        if self.events.is_some() {
            self.poll_events()?;
        }
        if self.have_output > 0 || self.events.is_none() {
            self.drain_outputs(&mut frames)?;
        }
        Ok(frames)
    }

    fn take_output_sample(&mut self) -> Result<IMFSample, EncodeError> {
        if let Some(sample) = self.reusable_out_sample.take() {
            unsafe {
                if sample.GetBufferCount().unwrap_or(0) == 1 {
                    if let Ok(buf) = sample.GetBufferByIndex(0) {
                        if buf.GetMaxLength().unwrap_or(0) >= self.out.size
                            && buf.SetCurrentLength(0).is_ok()
                        {
                            return Ok(sample);
                        }
                    }
                }
            }
        }
        unsafe {
            make_output_sample(self.out.size, self.out.alignment).map_err(|e| {
                EncodeError::Encoder(format!("output sample allocation: {}", fmt_err(&e)))
            })
        }
    }

    /// Drains all currently available output samples. Returns how many frames
    /// were produced.
    fn drain_outputs(
        &mut self,
        frames: &mut Vec<EncodedVideoFrame>,
    ) -> Result<usize, EncodeError> {
        let mut produced = 0usize;
        loop {
            if self.events.is_some() && self.have_output == 0 {
                break;
            }
            let provided = if self.out.provides_samples {
                None
            } else {
                Some(self.take_output_sample()?)
            };
            let mut data_buffer = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(provided),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let result = unsafe {
                self.transform.ProcessOutput(0, &mut data_buffer, &mut status)
            };
            let sample = unsafe { ManuallyDrop::take(&mut data_buffer[0].pSample) };
            drop(unsafe { ManuallyDrop::take(&mut data_buffer[0].pEvents) });
            match result {
                Ok(()) => {
                    if self.events.is_some() {
                        self.have_output = self.have_output.saturating_sub(1);
                    }
                    let Some(sample) = sample else {
                        continue;
                    };
                    let read_res = self.read_output(&sample);
                    if !self.out.provides_samples {
                        self.reusable_out_sample = Some(sample);
                    }
                    let frame = read_res?;
                    frames.push(frame);
                    produced += 1;
                    if self.events.is_none() {
                        // Sync MFT: keep calling until NEED_MORE_INPUT.
                        continue;
                    }
                    // Async MFT may have several outputs queued; only call
                    // ProcessOutput again when another HaveOutput event exists.
                    if self.have_output == 0 {
                        break;
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    if !self.out.provides_samples {
                        self.reusable_out_sample = sample;
                    }
                    // The MFT wants input before it can produce this output.
                    // Clear the queued-output count, otherwise the next submit
                    // waits for an input event that never comes and the
                    // encoder looks hung ("did not respond in time").
                    if self.events.is_some() {
                        self.have_output = 0;
                    }
                    break;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.reusable_out_sample = None;
                    self.stream_changes += 1;
                    if self.stream_changes > 8 {
                        return Err(EncodeError::Encoder(
                            "encoder keeps changing its output format".into(),
                        ));
                    }
                    // Renegotiate the output type, then retry.
                    unsafe {
                        let ty = self
                            .transform
                            .GetOutputAvailableType(0, 0)
                            .map_err(|e| {
                                EncodeError::Encoder(format!("GetOutputAvailableType: {}", fmt_err(&e)))
                            })?;
                        self.transform.SetOutputType(0, &ty, 0).map_err(|e| {
                            EncodeError::Encoder(format!("SetOutputType(renegotiate): {}", fmt_err(&e)))
                        })?;
                        if let Ok(info) = self.transform.GetOutputStreamInfo(0) {
                            let provides_samples = info.dwFlags
                                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0
                                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                                    as u32
                                != 0;
                            let size = if info.cbSize > 0 {
                                info.cbSize
                            } else {
                                (self.width * self.height * 3 / 2).max(1 << 20)
                            };
                            self.out = OutputStreamInfo {
                                provides_samples,
                                size,
                                alignment: info.cbAlignment,
                            };
                        }
                        self.headers = sequence_header(&self.transform);
                    }
                    continue;
                }
                Err(e) => {
                    return Err(EncodeError::Encoder(format!(
                        "ProcessOutput: {}",
                        fmt_err(&e)
                    )));
                }
            }
        }
        Ok(produced)
    }

    /// Applies one queued MFT event to the input/output counters.
    fn handle_event(&mut self, event: &IMFMediaEvent) -> Result<(), EncodeError> {
        let ty = unsafe { event.GetType() }
            .map_err(|e| EncodeError::Encoder(format!("IMFMediaEvent::GetType: {}", fmt_err(&e))))?
            as i32;
        if let Err(e) = unsafe { event.GetStatus() } {
            return Err(EncodeError::Encoder(format!(
                "encoder reported an error event: {}",
                fmt_err(&e)
            )));
        }
        if ty == METransformNeedInput.0 {
            self.need_input += 1;
        } else if ty == METransformHaveOutput.0 {
            self.have_output += 1;
        }
        Ok(())
    }

    /// Drains all events that are already queued in the MFT (never blocks).
    fn poll_events(&mut self) -> Result<(), EncodeError> {
        loop {
            let Some(events) = self.events.as_ref() else {
                return Ok(());
            };
            match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => self.handle_event(&event)?,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => {
                    return Err(EncodeError::Encoder(format!(
                        "IMFMediaEventGenerator::GetEvent: {}",
                        fmt_err(&e)
                    )));
                }
            }
        }
    }

    /// Waits for the next MFT event (or the deadline).
    fn wait_event(&mut self, deadline: Instant) -> Result<(), EncodeError> {
        loop {
            let Some(events) = self.events.as_ref() else {
                return Ok(());
            };
            match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    self.handle_event(&event)?;
                    return Ok(());
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    if Instant::now() >= deadline {
                        return Err(EncodeError::Encoder(
                            "hardware encoder did not respond in time".into(),
                        ));
                    }
                    match &self.timer {
                        Some(t) => t.sleep_100ns(10_000),
                        None => std::thread::sleep(Duration::from_millis(1)),
                    }
                }
                Err(e) => {
                    return Err(EncodeError::Encoder(format!(
                        "IMFMediaEventGenerator::GetEvent: {}",
                        fmt_err(&e)
                    )));
                }
            }
        }
    }

    fn read_output(&mut self, sample: &IMFSample) -> Result<EncodedVideoFrame, EncodeError> {
        let hevc = self.codec.is_hevc();
        let (mut data, key_attr) = unsafe {
            let mut data = sample_bytes(sample).map_err(|e| {
                EncodeError::Encoder(format!("read output buffer: {}", fmt_err(&e)))
            })?;
            let clean = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            (std::mem::take(&mut data), clean)
        };
        if data.is_empty() {
            return Err(EncodeError::Encoder("encoder produced an empty frame".into()));
        }
        let pts = unsafe { sample.GetSampleTime() }.unwrap_or_else(|_| {
            self.pending_pts
                .front()
                .copied()
                .unwrap_or(self.last_submitted_pts)
        });
        let keyframe = key_attr || nalu::is_keyframe(&data, hevc);
        if keyframe {
            // Make every key frame self-contained: some encoders omit SPS/PPS
            // on forced IDR frames and report them only on the output type.
            let has_ps = nalu::has_parameter_sets(&data, hevc);
            if !has_ps && !self.headers.is_empty() && nalu::detect_format(&data) == NalFormat::AnnexB {
                let mut merged = Vec::with_capacity(self.headers.len() + data.len());
                merged.extend_from_slice(&self.headers);
                merged.extend_from_slice(&data);
                data = merged;
            }
        }
        // A produced access unit consumes the oldest pending submitted PTS.
        let _ = self.pending_pts.pop_front();
        self.frames_emitted += 1;
        let duration_100ns = unsafe { sample.GetSampleDuration() }
            .ok()
            .filter(|d| *d > 0)
            .unwrap_or(self.frame_duration_100ns);
        Ok(EncodedVideoFrame {
            data,
            pts_100ns: pts,
            duration_100ns,
            keyframe,
        })
    }
}

fn sequence_header(transform: &IMFTransform) -> Vec<u8> {
    unsafe {
        let Ok(ty) = transform.GetOutputCurrentType(0) else {
            return Vec::new();
        };
        let Ok(n) = ty.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else {
            return Vec::new();
        };
        if n == 0 || n > 4096 {
            return Vec::new();
        }
        let mut buf = vec![0u8; n as usize];
        if ty.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None).is_ok() {
            buf
        } else {
            Vec::new()
        }
    }
}

impl Drop for HardwareVideoEncoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
            let _ = self.activate.ShutdownObject();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_duration_rounding() {
        let cfg = VideoEncoderConfig {
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_bps: 12_000_000,
            gop_frames: 120,
        };
        assert_eq!(cfg.frame_duration_100ns(), 166_666);
        let cfg30 = VideoEncoderConfig { fps: 30, ..cfg };
        assert_eq!(cfg30.frame_duration_100ns(), 333_333);
    }
}
