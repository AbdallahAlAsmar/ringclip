//! AAC audio encoder (Media Foundation in-box AAC encoder MFT).
//!
//! Used for the system/game loopback track and the optional microphone track.
//! The encoder is a synchronous MFT; PCM input is fed with QPC-derived
//! timestamps (relative to the capture session epoch) and encoded frames are
//! stamped on a continuous 1024-sample grid. When capture has a gap (for
//! example a silent loopback endpoint), the grid jumps forward by the gap so
//! the audio timeline stays in step with real time and video.
use crate::mf::{ensure_mf, ensure_thread_mta, fmt_err, make_output_sample, sample_bytes};
use crate::{EncodeError, PcmFormat, PcmKind};
use ringclip_core::EncodedSample;
use std::mem::ManuallyDrop;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::Interface;

/// AAC-LC frame length in samples.
const AAC_FRAME_SAMPLES: u64 = 1024;
/// Larger gaps than this are treated as a capture gap and move the output
/// PTS grid forward by the gap length.
const GAP_THRESHOLD_100NS: i64 = 32_000; // ~1.5 AAC frames

fn input_subtype(kind: PcmKind) -> windows::core::GUID {
    match kind {
        PcmKind::F32 => MFAudioFormat_Float,
        PcmKind::I16 => MFAudioFormat_PCM,
    }
}

fn audio_err(ctx: &str, e: windows::core::Error) -> EncodeError {
    EncodeError::Audio(format!("{ctx}: {}", fmt_err(&e)))
}

/// Synchronous AAC encoder with a continuous output timeline.
pub struct AacEncoder {
    transform: IMFTransform,
    activate: IMFActivate,
    format: PcmFormat,
    /// PCM layout the MFT accepted as input (may differ from `format.kind`
    /// when the encoder only takes integer PCM).
    input_kind: PcmKind,
    asc: Vec<u8>,
    provides_samples: bool,
    out_size: u32,
    out_alignment: u32,
    /// Reused caller-allocated output sample when `!provides_samples`.
    reusable_out_sample: Option<IMFSample>,
    /// Reused input `(sample, buffer, capacity)` to avoid per-packet MF allocations.
    reusable_in: Option<(IMFSample, IMFMediaBuffer, u32)>,
    base_pts: i64,
    next_input_pts: Option<i64>,
    /// Total forward jump of the output PTS grid caused by capture gaps.
    pts_shift: i64,
    out_index: u64,
    frames_fed: u64,
    frames_out: u64,
}

impl AacEncoder {
    /// Opens the in-box AAC encoder MFT for `format` (1 or 2 channels).
    pub fn new(format: PcmFormat) -> Result<Self, EncodeError> {
        if !(1..=2).contains(&format.channels) {
            return Err(EncodeError::Audio(format!(
                "unsupported channel count {} (1 or 2 supported)",
                format.channels
            )));
        }
        if format.sample_rate == 0 {
            return Err(EncodeError::Audio("sample rate must be non-zero".into()));
        }
        ensure_mf().map_err(EncodeError::MediaFoundation)?;
        ensure_thread_mta();

        unsafe {
            // The in-box Microsoft AAC encoder registers only integer PCM as
            // its input type, although it also accepts float32 when asked via
            // SetInputType. Enumerate by the registered PCM type; open_one
            // then negotiates the actual input subtype.
            let input = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Audio,
                guidSubtype: MFAudioFormat_PCM,
            };
            let output = MFT_REGISTER_TYPE_INFO {
                guidMajorType: MFMediaType_Audio,
                guidSubtype: MFAudioFormat_AAC,
            };
            let flags = MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
            let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut count = 0u32;
            MFTEnumEx(
                MFT_CATEGORY_AUDIO_ENCODER,
                flags,
                Some(&input),
                Some(&output),
                &mut list,
                &mut count,
            )
            .map_err(|e| audio_err("MFTEnumEx(AAC)", e))?;
            let activates: Vec<IMFActivate> = if list.is_null() {
                Vec::new()
            } else {
                let v = std::slice::from_raw_parts_mut(list, count as usize)
                    .iter_mut()
                    .filter_map(Option::take)
                    .collect();
                CoTaskMemFree(Some(list as *const _));
                v
            };
            if activates.is_empty() {
                return Err(EncodeError::Audio(
                    "no AAC encoder MFT found (Media Foundation AAC encoder missing)".into(),
                ));
            }
            let mut last_err = String::new();
            for activate in activates {
                match Self::open_one(activate.clone(), format) {
                    Ok(enc) => return Ok(enc),
                    Err(e) => {
                        tracing::warn!(error = %e, "AAC encoder MFT rejected the format");
                        last_err = e.to_string();
                        let _ = activate.ShutdownObject();
                    }
                }
            }
            Err(EncodeError::Audio(format!(
                "cannot open AAC encoder: {last_err}"
            )))
        }
    }

    unsafe fn open_one(activate: IMFActivate, format: PcmFormat) -> Result<Self, EncodeError> {
        unsafe {
            let transform: IMFTransform = activate
                .ActivateObject()
                .map_err(|e| audio_err("ActivateObject(AAC)", e))?;
            if let Ok(attrs) = transform.GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    return Err(EncodeError::Audio(
                        "AAC encoder MFT is asynchronous; not supported".into(),
                    ));
                }
            }
            let make_in = |kind: PcmKind| -> Result<IMFMediaType, EncodeError> {
                let t = MFCreateMediaType().map_err(|e| audio_err("MFCreateMediaType(aac in)", e))?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                    .map_err(|e| audio_err("aac in major", e))?;
                t.SetGUID(&MF_MT_SUBTYPE, &input_subtype(kind))
                    .map_err(|e| audio_err("aac in subtype", e))?;
                t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, format.channels as u32)
                    .map_err(|e| audio_err("aac in channels", e))?;
                t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, format.sample_rate)
                    .map_err(|e| audio_err("aac in rate", e))?;
                let bytes_per_frame = kind.bytes_per_sample() * format.channels as usize;
                t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, kind.bits_per_sample())
                    .map_err(|e| audio_err("aac in bits", e))?;
                t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, bytes_per_frame as u32)
                    .map_err(|e| audio_err("aac in block align", e))?;
                t.SetUINT32(
                    &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                    format.sample_rate.saturating_mul(bytes_per_frame as u32),
                )
                .map_err(|e| audio_err("aac in avg bytes", e))?;
                Ok(t)
            };
            let make_out = || -> Result<IMFMediaType, EncodeError> {
                let t = MFCreateMediaType().map_err(|e| audio_err("MFCreateMediaType(aac out)", e))?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                    .map_err(|e| audio_err("aac out major", e))?;
                t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
                    .map_err(|e| audio_err("aac out subtype", e))?;
                t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, format.channels as u32)
                    .map_err(|e| audio_err("aac out channels", e))?;
                t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, format.sample_rate)
                    .map_err(|e| audio_err("aac out rate", e))?;
                t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                    .map_err(|e| audio_err("aac out bits", e))?;
                t.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)
                    .map_err(|e| audio_err("aac out payload type", e))?;
                let avg_bytes = if format.channels == 2 { 24_000 } else { 12_000 };
                t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, avg_bytes)
                    .map_err(|e| audio_err("aac out avg bytes", e))?;
                Ok(t)
            };
            // Negotiate the input subtype: try the capture format first, then
            // the other PCM kind (float32 <-> int16 is converted in feed_raw).
            let candidates = match format.kind {
                PcmKind::F32 => [PcmKind::F32, PcmKind::I16],
                PcmKind::I16 => [PcmKind::I16, PcmKind::F32],
            };
            let mut input_kind: Option<PcmKind> = None;
            let mut last_err: Option<windows::core::Error> = None;
            for kind in candidates {
                let _ = transform.SetInputType(0, None::<&IMFMediaType>, 0);
                let _ = transform.SetOutputType(0, None::<&IMFMediaType>, 0);
                let out_ty = make_out()?;
                let in_ty = make_in(kind)?;
                // Try the usual encoder order (output, then input); some MFTs
                // want the input type first.
                let first = transform
                    .SetOutputType(0, &out_ty, 0)
                    .and_then(|_| transform.SetInputType(0, &in_ty, 0));
                if first.is_ok() {
                    input_kind = Some(kind);
                    break;
                }
                last_err = first.err();
                let _ = transform.SetInputType(0, None::<&IMFMediaType>, 0);
                let _ = transform.SetOutputType(0, None::<&IMFMediaType>, 0);
                let second = transform
                    .SetInputType(0, &in_ty, 0)
                    .and_then(|_| transform.SetOutputType(0, &out_ty, 0));
                if second.is_ok() {
                    input_kind = Some(kind);
                    break;
                }
                last_err = second.err();
            }
            let input_kind = match (input_kind, last_err) {
                (Some(k), _) => k,
                (None, Some(e)) => {
                    return Err(audio_err("AAC SetInputType/SetOutputType", e));
                }
                (None, None) => {
                    return Err(EncodeError::Audio(
                        "AAC encoder rejected every input format".into(),
                    ));
                }
            };

            // AudioSpecificConfig: MF_MT_USER_DATA starts with HEAACWAVEINFO
            // (12 bytes) followed by the AudioSpecificConfig for AAC output.
            let mut asc = Vec::new();
            if let Ok(ty) = transform.GetOutputCurrentType(0) {
                if let Ok(n) = ty.GetBlobSize(&MF_MT_USER_DATA) {
                    if n > 12 && n <= 128 {
                        let mut blob = vec![0u8; n as usize];
                        if ty.GetBlob(&MF_MT_USER_DATA, &mut blob, None).is_ok() {
                            let candidate = &blob[12..];
                            if candidate.len() >= 2 {
                                asc = candidate.to_vec();
                            }
                        }
                    }
                }
            }

            let info = transform
                .GetOutputStreamInfo(0)
                .map_err(|e| audio_err("AAC GetOutputStreamInfo", e))?;
            let provides_samples =
                info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
            let out_size = if info.cbSize > 0 { info.cbSize } else { 16 * 1024 };
            let _ = transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| audio_err("AAC BEGIN_STREAMING", e))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| audio_err("AAC START_OF_STREAM", e))?;
            Ok(Self {
                transform,
                activate,
                format,
                input_kind,
                asc,
                provides_samples,
                out_size,
                out_alignment: info.cbAlignment,
                reusable_out_sample: None,
                reusable_in: None,
                base_pts: 0,
                next_input_pts: None,
                pts_shift: 0,
                out_index: 0,
                frames_fed: 0,
                frames_out: 0,
            })
        }
    }

    /// PCM format accepted by [`Self::encode`].
    pub fn format(&self) -> PcmFormat {
        self.format
    }

    /// AudioSpecificConfig reported by the encoder (may be empty; the muxer
    /// then synthesizes an AAC-LC config from the sample rate and channels).
    pub fn asc(&self) -> &[u8] {
        &self.asc
    }

    /// Total AAC frames produced so far.
    pub fn frames_out(&self) -> u64 {
        self.frames_out
    }

    /// Feeds interleaved PCM and returns the AAC frames completed by it.
    ///
    /// `pcm` holds `frames` interleaved frames in [`Self::format`] and the
    /// first frame was captured at `pts_100ns` (relative to the session epoch).
    /// Timestamps must not move backwards; late chunks are clamped to the
    /// current timeline position.
    pub fn encode(
        &mut self,
        pcm: &[u8],
        frames: u32,
        pts_100ns: i64,
    ) -> Result<Vec<EncodedSample>, EncodeError> {
        let expected = self.format.bytes_for_frames(frames);
        if pcm.len() < expected {
            return Err(EncodeError::Audio(format!(
                "PCM buffer is too small: {} bytes < {expected}",
                pcm.len()
            )));
        }
        let mut outputs = Vec::new();
        if self.next_input_pts.is_none() {
            self.base_pts = pts_100ns.max(0);
            self.next_input_pts = Some(pts_100ns.max(0));
        }
        let mut next = self.next_input_pts.unwrap_or(0);
        let pts = pts_100ns.max(0);

        // Capture gap (for example a loopback endpoint that stops delivering
        // packets while the system is silent): move the output PTS grid
        // forward by the whole gap. The AAC stream itself stays continuous.
        if pts > next + GAP_THRESHOLD_100NS {
            self.pts_shift = self.pts_shift.saturating_add(pts - next);
            next = pts;
        }
        let start = pts.max(next);
        if frames > 0 {
            self.feed_raw(&pcm[..expected], frames, start, &mut outputs)?;
            next = start + self.format.frames_to_100ns(frames as u64);
        }
        self.next_input_pts = Some(next);
        Ok(outputs)
    }

    fn feed_raw(
        &mut self,
        pcm: &[u8],
        frames: u32,
        pts_100ns: i64,
        outputs: &mut Vec<EncodedSample>,
    ) -> Result<(), EncodeError> {
        // Compute required output byte length without allocating an intermediate Vec.
        let out_len = match (self.format.kind, self.input_kind) {
            (PcmKind::F32, PcmKind::I16) => (pcm.len() / 4) * 2,
            (PcmKind::I16, PcmKind::F32) => (pcm.len() / 2) * 4,
            _ => pcm.len(),
        };
        unsafe {
            let need_cap = out_len.max(1) as u32;
            let (sample, buffer) = match self.reusable_in.take() {
                Some((s, b, cap)) if cap >= need_cap => (s, b),
                _ => {
                    let cap = need_cap.max(8192);
                    let b = MFCreateMemoryBuffer(cap)
                        .map_err(|e| audio_err("MFCreateMemoryBuffer(aac)", e))?;
                    let s = MFCreateSample().map_err(|e| audio_err("MFCreateSample(aac)", e))?;
                    s.AddBuffer(&b).map_err(|e| audio_err("AddBuffer(aac)", e))?;
                    (s, b)
                }
            };
            let mut ptr: *mut u8 = std::ptr::null_mut();
            buffer
                .Lock(&mut ptr, None, None)
                .map_err(|e| audio_err("Lock(aac in)", e))?;
            if out_len > 0 && !ptr.is_null() {
                let dst = std::slice::from_raw_parts_mut(ptr, out_len);
                write_pcm_converted(pcm, self.format.kind, self.input_kind, dst);
            }
            buffer.Unlock().map_err(|e| audio_err("Unlock(aac in)", e))?;
            buffer
                .SetCurrentLength(out_len as u32)
                .map_err(|e| audio_err("SetCurrentLength(aac in)", e))?;
            sample
                .SetSampleTime(pts_100ns)
                .map_err(|e| audio_err("SetSampleTime(aac)", e))?;
            sample
                .SetSampleDuration(self.format.frames_to_100ns(frames as u64).max(1))
                .map_err(|e| audio_err("SetSampleDuration(aac)", e))?;
            let res = self.transform.ProcessInput(0, &sample, 0);
            let cap = buffer.GetMaxLength().unwrap_or(need_cap);
            self.reusable_in = Some((sample, buffer, cap));
            res.map_err(|e| audio_err("AAC ProcessInput", e))?;
        }
        self.frames_fed += frames as u64;
        self.drain(outputs)
    }

    fn take_output_sample(&mut self) -> Result<IMFSample, EncodeError> {
        if let Some(sample) = self.reusable_out_sample.take() {
            unsafe {
                if sample.GetBufferCount().unwrap_or(0) == 1 {
                    if let Ok(buf) = sample.GetBufferByIndex(0) {
                        if buf.GetMaxLength().unwrap_or(0) >= self.out_size
                            && buf.SetCurrentLength(0).is_ok()
                        {
                            return Ok(sample);
                        }
                    }
                }
            }
        }
        unsafe {
            make_output_sample(self.out_size, self.out_alignment)
                .map_err(|e| audio_err("AAC output sample", e))
        }
    }

    fn drain(&mut self, outputs: &mut Vec<EncodedSample>) -> Result<(), EncodeError> {
        loop {
            let provided = if self.provides_samples {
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
                    let Some(sample) = sample else {
                        continue;
                    };
                    let read_res = unsafe { sample_bytes(&sample) }
                        .map_err(|e| audio_err("AAC read output", e));
                    if !self.provides_samples {
                        self.reusable_out_sample = Some(sample);
                    }
                    let data = read_res?;
                    if data.is_empty() {
                        continue;
                    }
                    let k = self.out_index;
                    let pts = self.base_pts
                        + self.pts_shift
                        + self.format.frames_to_100ns(k * AAC_FRAME_SAMPLES);
                    let dur = self.format.frames_to_100ns((k + 1) * AAC_FRAME_SAMPLES)
                        - self.format.frames_to_100ns(k * AAC_FRAME_SAMPLES);
                    self.out_index += 1;
                    self.frames_out += 1;
                    outputs.push(EncodedSample::new(data, pts, dur, true));
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    if !self.provides_samples {
                        self.reusable_out_sample = sample;
                    }
                    break;
                }
                Err(e) => return Err(audio_err("AAC ProcessOutput", e)),
            }
        }
        Ok(())
    }
}

/// Writes interleaved PCM directly into `dst`, converting between float32 and
/// signed 16-bit when `from != to`.
fn write_pcm_converted(pcm: &[u8], from: PcmKind, to: PcmKind, dst: &mut [u8]) {
    match (from, to) {
        (PcmKind::F32, PcmKind::I16) => {
            for (chunk, out) in pcm.chunks_exact(4).zip(dst.chunks_exact_mut(2)) {
                let v = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                let s = (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                out.copy_from_slice(&s.to_le_bytes());
            }
        }
        (PcmKind::I16, PcmKind::F32) => {
            const INV_I16: f32 = 1.0 / 32768.0;
            for (chunk, out) in pcm.chunks_exact(2).zip(dst.chunks_exact_mut(4)) {
                let s = i16::from_le_bytes([chunk[0], chunk[1]]) as f32 * INV_I16;
                out.copy_from_slice(&s.to_le_bytes());
            }
        }
        _ => dst.copy_from_slice(&pcm[..dst.len()]),
    }
}

impl Drop for AacEncoder {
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
    fn rejects_unsupported_formats_before_touching_media_foundation() {
        let bad = PcmFormat {
            sample_rate: 48_000,
            channels: 6,
            kind: PcmKind::F32,
        };
        assert!(matches!(AacEncoder::new(bad), Err(EncodeError::Audio(_))));
        let zero = PcmFormat {
            sample_rate: 0,
            channels: 2,
            kind: PcmKind::I16,
        };
        assert!(matches!(AacEncoder::new(zero), Err(EncodeError::Audio(_))));
    }

    #[test]
    fn input_subtypes_follow_pcm_kind() {
        assert_eq!(input_subtype(PcmKind::F32), MFAudioFormat_Float);
        assert_eq!(input_subtype(PcmKind::I16), MFAudioFormat_PCM);
    }
}
