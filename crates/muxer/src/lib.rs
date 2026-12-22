//! In-process ISO Base Media (`.mp4`) muxer.
//!
//! Writes `ftyp`, `moov` and `mdat` atoms directly with no external process.
//! Supported tracks:
//! * one video track: H.264 (`avc1` + `avcC`) or HEVC (`hvc1` + `hvcC`),
//! * zero or more AAC audio tracks (`mp4a` + `esds`), each written as its own
//!   MP4 track (system audio and microphone stay separate).
//!
//! Input samples are compressed access units in 100 ns units. Both Annex-B
//! and 4-byte length-prefixed access units are accepted; the mdat always
//! stores 4-byte length-prefixed NAL units. Samples must be in decode order
//! with non-decreasing presentation times (the encoder is configured with
//! zero B frames, so decode order equals presentation order).

use ringclip_core::nalu::{
    self, H264_IDR, H264_PPS, H264_SPS, HEVC_PPS, HEVC_SPS, HEVC_VPS,
};
use ringclip_core::{SampleRef, UNITS_PER_SEC, VideoCodec};
use std::fmt;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

/// Movie timescale (milliseconds).
const MOVIE_TIMESCALE: u32 = 1_000;
/// Extra timescale factor for the video track: track timescale = fps_num * 1000.
const VIDEO_TIMESCALE_SCALE: u64 = 1_000;
/// Nominal AAC-LC frame length in samples.
const AAC_FRAME_SAMPLES: u64 = 1_024;

/// Errors returned by the muxer.
#[derive(Debug)]
pub enum MuxError {
    /// File system error.
    Io(std::io::Error),
    /// Sample data is not valid for the requested track layout.
    InvalidData(String),
    /// The clip is too large for a 32-bit MP4 (about 4 GiB).
    TooLarge(u64),
}

impl fmt::Display for MuxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MuxError::Io(e) => write!(f, "I/O error: {e}"),
            MuxError::InvalidData(m) => write!(f, "invalid media data: {m}"),
            MuxError::TooLarge(n) => write!(f, "clip is too large for MP4 ({n} bytes)"),
        }
    }
}

impl std::error::Error for MuxError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            MuxError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for MuxError {
    fn from(e: std::io::Error) -> Self {
        MuxError::Io(e)
    }
}

fn invalid(msg: impl Into<String>) -> MuxError {
    MuxError::InvalidData(msg.into())
}

/// Video track input.
pub struct VideoTrack<'a> {
    /// Codec of the compressed samples.
    pub codec: VideoCodec,
    /// Coded width in pixels.
    pub width: u32,
    /// Coded height in pixels.
    pub height: u32,
    /// Frame rate numerator (for example 60).
    pub fps_num: u32,
    /// Frame rate denominator (for example 1).
    pub fps_den: u32,
    /// Access units in decode order. The first one must be a key frame.
    pub samples: &'a [SampleRef],
}

/// AAC audio track input.
pub struct AudioTrack<'a> {
    /// Sample rate in Hz (also the track timescale).
    pub sample_rate: u32,
    /// Channel count (1 or 2).
    pub channels: u16,
    /// AudioSpecificConfig from the encoder. When `None`, an AAC-LC config is
    /// synthesized from `sample_rate` and `channels`.
    pub asc: Option<&'a [u8]>,
    /// Optional human-readable handler name (for example `"System Audio"` or
    /// `"Microphone"`).
    pub name: Option<&'a str>,
    /// One AAC access unit per sample.
    pub samples: &'a [SampleRef],
}

/// Result summary of a mux operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MuxSummary {
    /// Total file size in bytes.
    pub bytes: u64,
    /// Movie duration in milliseconds.
    pub movie_duration_ms: u64,
    /// Number of video samples written.
    pub video_samples: usize,
    /// Number of audio samples written across all audio tracks.
    pub audio_samples: usize,
    /// Clip duration in 100 ns units (video timeline).
    pub duration_100ns: i64,
}

/// Writes an MP4 file to `path`. The file is created or truncated.
pub fn write_mp4(
    path: &Path,
    video: &VideoTrack<'_>,
    audio: &[AudioTrack<'_>],
) -> Result<MuxSummary, MuxError> {
    let file = File::create(path)?;
    let mut writer = BufWriter::with_capacity(256 * 1024, file);
    let summary = mux_to_writer(&mut writer, video, audio)?;
    writer.flush()?;
    Ok(summary)
}

/// Writes an MP4 to any writer (used by tests with a `Vec<u8>`).
pub fn mux_to_writer<W: Write>(
    out: &mut W,
    video: &VideoTrack<'_>,
    audio: &[AudioTrack<'_>],
) -> Result<MuxSummary, MuxError> {
    let plan = Plan::build(video, audio)?;
    let ftag = ftyp_box();
    let mdat_payload: u64 = plan.tracks.iter().map(|t| t.total_bytes).sum();
    let mdat_size = 8u64 + mdat_payload;
    if mdat_size > u32::MAX as u64 || ftag.len() as u64 + mdat_size > u32::MAX as u64 {
        return Err(MuxError::TooLarge(mdat_size));
    }
    // First pass: measure moov with placeholder offsets and drop immediately.
    let moov_len = plan.moov(&ftag, 0).len() as u64;
    let moov_and_ftyp = ftag.len() as u64 + moov_len;
    // File layout: ftyp | moov | mdat(header + payload)
    let video_payload_start = moov_and_ftyp + 8;
    let moov = plan.moov(&ftag, video_payload_start);
    if moov.len() as u64 != moov_len {
        return Err(invalid("internal error: moov size changed between passes"));
    }

    out.write_all(&ftag)?;
    out.write_all(&moov)?;
    drop(moov);
    let mut mdat_header = [0u8; 8];
    mdat_header[0..4].copy_from_slice(&(mdat_size as u32).to_be_bytes());
    mdat_header[4..8].copy_from_slice(b"mdat");
    out.write_all(&mdat_header)?;

    // Payload: each track's samples in order. Video NAL units are written as
    // 4-byte length-prefixed units (input may be Annex-B or length-prefixed);
    // audio samples (raw AAC access units) are written verbatim.
    let mut written = 0u64;
    for track in &plan.tracks {
        match &track.kind {
            PreparedKind::Video { .. } => {
                for sample in video.samples {
                    let mut write_err: Option<MuxError> = None;
                    nalu::for_each_nal(&sample.data, |nal| {
                        let len = match u32::try_from(nal.len()) {
                            Ok(n) => n,
                            Err(_) => {
                                write_err = Some(invalid("NAL unit longer than 4 GiB"));
                                return false;
                            }
                        };
                        if let Err(e) = out
                            .write_all(&len.to_be_bytes())
                            .and_then(|()| out.write_all(nal))
                        {
                            write_err = Some(e.into());
                            return false;
                        }
                        written += 4 + nal.len() as u64;
                        true
                    });
                    if let Some(err) = write_err {
                        return Err(err);
                    }
                }
            }
            PreparedKind::Audio {
                source_index,
                sample_indices,
                ..
            } => {
                let src = audio[*source_index].samples;
                for &idx in sample_indices {
                    let data = &src[idx].data;
                    out.write_all(data)?;
                    written += data.len() as u64;
                }
            }
        }
    }
    if written != mdat_payload {
        return Err(invalid(format!(
            "internal error: wrote {written} payload bytes, planned {mdat_payload}"
        )));
    }
    let total = moov_and_ftyp + mdat_size;
    Ok(MuxSummary {
        bytes: total,
        movie_duration_ms: plan.movie_duration_ms,
        video_samples: plan.video_sample_count,
        audio_samples: plan.audio_sample_count,
        duration_100ns: plan.video_duration_100ns,
    })
}

// ---------------------------------------------------------------------------
// Planning (validation + sample tables)
// ---------------------------------------------------------------------------

struct PreparedTrack {
    kind: PreparedKind,
    track_id: u32,
    timescale: u32,
    /// Sample sizes in the mdat (4-byte length prefix + NAL bytes for video,
    /// raw AAC frame bytes for audio).
    sizes: Vec<u32>,
    /// stts entries: (sample_count, sample_delta).
    stts: Vec<(u32, u32)>,
    /// 1-based sync sample numbers (video only).
    sync_samples: Vec<u32>,
    /// Relative byte offset of each chunk (one sample per chunk) inside the
    /// mdat payload.
    rel_offsets: Vec<u64>,
    total_bytes: u64,
    /// Track duration in track timescale units.
    duration: u64,
    /// Track duration in movie timescale units (rounded up).
    movie_duration: u32,
    /// Empty edit before the media starts (movie milliseconds, audio only).
    edit_delay_ms: u32,
    /// Media part of the edit list in movie timescale units (audio only).
    media_movie_duration: u32,
}

enum PreparedKind {
    Video {
        codec: VideoCodec,
        width: u32,
        height: u32,
        config_box: Vec<u8>,
    },
    Audio {
        channels: u16,
        sample_rate: u32,
        asc: Vec<u8>,
        avg_bitrate: u32,
        name: Option<String>,
        source_index: usize,
        sample_indices: Vec<usize>,
    },
}

struct Plan {
    tracks: Vec<PreparedTrack>,
    movie_duration_ms: u64,
    video_duration_100ns: i64,
    video_sample_count: usize,
    audio_sample_count: usize,
}

fn round_div(num: i128, den: i128) -> i128 {
    if num >= 0 {
        (num + den / 2) / den
    } else {
        (num - den / 2) / den
    }
}

fn push_stts(stts: &mut Vec<(u32, u32)>, delta: u32) {
    if let Some(last) = stts.last_mut() {
        if last.1 == delta {
            last.0 += 1;
            return;
        }
    }
    stts.push((1, delta));
}

impl Plan {
    fn build(video: &VideoTrack<'_>, audio: &[AudioTrack<'_>]) -> Result<Self, MuxError> {
        if video.samples.is_empty() {
            return Err(invalid("video track has no samples"));
        }
        if video.width == 0 || video.height == 0 {
            return Err(invalid("video width and height must be non-zero"));
        }
        if video.width > u16::MAX as u32 || video.height > u16::MAX as u32 {
            return Err(invalid("video dimensions exceed 65535 pixels"));
        }
        if video.fps_num == 0 || video.fps_den == 0 {
            return Err(invalid("frame rate must be non-zero"));
        }
        let hevc = video.codec.is_hevc();
        let video_ts = (video.fps_num as u64)
            .checked_mul(VIDEO_TIMESCALE_SCALE)
            .ok_or_else(|| invalid("frame rate too large"))?;
        let video_ts_u32 = u32::try_from(video_ts).map_err(|_| invalid("frame rate too large"))?;
        let frame_ticks = (video.fps_den as u64) * VIDEO_TIMESCALE_SCALE;
        let frame_ticks_u32 = u32::try_from(frame_ticks).map_err(|_| invalid("frame rate too large"))?;

        // --- Video parameter sets and sample sizes ---
        let mut sps: Option<Vec<u8>> = None;
        let mut pps: Option<Vec<u8>> = None;
        let mut vps: Option<Vec<u8>> = None;
        let mut sizes = Vec::with_capacity(video.samples.len());
        let mut keyflags = Vec::with_capacity(video.samples.len());
        let mut ticks = Vec::with_capacity(video.samples.len());

        let t0 = video.samples[0].pts_100ns;
        let mut prev_tick: Option<u64> = None;
        for (idx, sample) in video.samples.iter().enumerate() {
            if sample.data.is_empty() {
                return Err(invalid(format!("video sample {idx} is empty")));
            }
            let mut nal_count = 0usize;
            let mut size = 0u64;
            let mut is_key = false;
            nalu::for_each_nal(&sample.data, |nal| {
                nal_count += 1;
                size += 4 + nal.len() as u64;
                match nalu::nal_unit_type(nal, hevc) {
                    Some(t) if hevc => match t {
                        HEVC_VPS => {
                            if vps.is_none() {
                                vps = Some(nal.to_vec());
                            }
                        }
                        HEVC_SPS => {
                            if sps.is_none() {
                                sps = Some(nal.to_vec());
                            }
                        }
                        HEVC_PPS => {
                            if pps.is_none() {
                                pps = Some(nal.to_vec());
                            }
                        }
                        // IDR_W_RADL, IDR_N_LP, and other IRAP pictures.
                        16..=21 => is_key = true,
                        _ => {}
                    },
                    Some(t) => match t {
                        H264_SPS => {
                            if sps.is_none() {
                                sps = Some(nal.to_vec());
                            }
                        }
                        H264_PPS => {
                            if pps.is_none() {
                                pps = Some(nal.to_vec());
                            }
                        }
                        H264_IDR => is_key = true,
                        _ => {}
                    },
                    None => {}
                }
                true
            });
            if nal_count == 0 {
                return Err(invalid(format!("video sample {idx} has no NAL units")));
            }
            let size = u32::try_from(size).map_err(|_| invalid("video access unit too large"))?;
            if sample.keyframe {
                is_key = true;
            }
            let tick = round_div(
                (sample.pts_100ns - t0) as i128 * video_ts as i128,
                (UNITS_PER_SEC as i128) * (video.fps_den as i128),
            );
            if tick < 0 {
                return Err(invalid(format!("video sample {idx} has a timestamp before sample 0")));
            }
            let tick = tick as u64;
            if let Some(p) = prev_tick {
                if tick <= p {
                    return Err(invalid(format!(
                        "video timestamps must increase (sample {idx}: tick {tick} <= {p}); B-frames must be disabled"
                    )));
                }
            }
            prev_tick = Some(tick);
            ticks.push(tick);
            sizes.push(size);
            keyflags.push(is_key);
        }
        if !keyflags[0] {
            return Err(invalid("clip must start with a video key frame"));
        }
        let sps = sps.ok_or_else(|| invalid("video stream has no SPS"))?;
        let pps = pps.ok_or_else(|| invalid("video stream has no PPS"))?;
        let config_box = if hevc {
            build_hvcc(vps.as_deref(), &sps, &pps)?
        } else {
            build_avcc(&sps, &pps)?
        };

        let mut rel_offsets = Vec::with_capacity(video.samples.len());
        let mut rel = 0u64;
        for &s in &sizes {
            rel_offsets.push(rel);
            rel += s as u64;
        }
        let total_bytes = rel;

        // Deltas: tick[i+1] - tick[i]; last sample uses the nominal frame duration.
        let mut stts = Vec::new();
        for i in 0..ticks.len().saturating_sub(1) {
            let d = (ticks[i + 1] - ticks[i]).min(u32::MAX as u64) as u32;
            push_stts(&mut stts, d.max(1));
        }
        push_stts(&mut stts, frame_ticks_u32.max(1));
        let video_duration_ticks = ticks.last().copied().unwrap_or(0) + frame_ticks.max(1);
        let movie_duration = (video_duration_ticks * MOVIE_TIMESCALE as u64)
            .div_ceil(video_ts)
            .min(u32::MAX as u64) as u32;
        let sync_samples = keyflags
            .iter()
            .enumerate()
            .filter(|(_, k)| **k)
            .map(|(i, _)| (i + 1) as u32)
            .collect();

        let video_duration_100ns = round_div(
            (ticks.last().copied().unwrap_or(0) + frame_ticks) as i128 * UNITS_PER_SEC as i128,
            video_ts as i128,
        ) as i64;
        let video_sample_count = video.samples.len();

        let mut tracks = Vec::with_capacity(1 + audio.len());
        tracks.push(PreparedTrack {
            kind: PreparedKind::Video {
                codec: video.codec,
                width: video.width,
                height: video.height,
                config_box,
            },
            track_id: 1,
            timescale: video_ts_u32,
            sizes,
            stts,
            sync_samples,
            rel_offsets,
            total_bytes,
            duration: video_duration_ticks,
            movie_duration,
            edit_delay_ms: 0,
            media_movie_duration: movie_duration,
        });
        let mut movie_duration_ms = movie_duration as u64;

        // --- Audio tracks ---
        let mut audio_sample_count = 0usize;
        for (ai, atrack) in audio.iter().enumerate() {
            if atrack.samples.is_empty() {
                continue;
            }
            if atrack.sample_rate == 0 {
                return Err(invalid(format!("audio track {ai} has sample rate 0")));
            }
            if !(1..=2).contains(&atrack.channels) {
                return Err(invalid(format!(
                    "audio track {ai} has unsupported channel count {}",
                    atrack.channels
                )));
            }
            let rate = atrack.sample_rate as u64;
            struct AudioSample {
                index: usize,
                size: u32,
                tick: u64,
            }
            let mut prepared: Vec<AudioSample> = Vec::with_capacity(atrack.samples.len());
            // Audio is aligned to the video timeline: the clip origin is the
            // first video frame, not the first audio frame. Samples that end
            // before the clip start are dropped; a later audio start is kept
            // as a leading empty edit so the audio does not jump forward.
            for (idx, sample) in atrack.samples.iter().enumerate() {
                if sample.data.is_empty() {
                    continue;
                }
                let size = u32::try_from(sample.data.len())
                    .map_err(|_| invalid("audio sample too large"))?;
                let tick = round_div(
                    (sample.pts_100ns - t0) as i128 * rate as i128,
                    UNITS_PER_SEC as i128,
                );
                if tick < 0 {
                    tracing::debug!(
                        track = ai,
                        sample = idx,
                        "skipping audio sample that starts before the clip"
                    );
                    continue;
                }
                let tick = tick as u64;
                // Skip zero-duration / out-of-order frames instead of failing the clip.
                if let Some(prev) = prepared.last() {
                    if tick <= prev.tick {
                        tracing::warn!(
                            track = ai,
                            sample = idx,
                            "skipping audio sample with non-increasing timestamp"
                        );
                        continue;
                    }
                }
                prepared.push(AudioSample {
                    index: idx,
                    size,
                    tick,
                });
            }
            if prepared.is_empty() {
                continue;
            }
            let mut sizes = Vec::with_capacity(prepared.len());
            let mut rel_offsets = Vec::with_capacity(prepared.len());
            let mut rel = 0u64;
            for p in &prepared {
                sizes.push(p.size);
                rel_offsets.push(rel);
                rel += p.size as u64;
            }
            let total_bytes = rel;
            // Deltas from the following tick; the last uses the previous delta or 1024.
            let mut deltas: Vec<u32> = Vec::with_capacity(prepared.len());
            for i in 0..prepared.len().saturating_sub(1) {
                let d = (prepared[i + 1].tick - prepared[i].tick).min(u32::MAX as u64) as u32;
                deltas.push(d.max(1));
            }
            let last_delta = deltas.last().copied().unwrap_or(AAC_FRAME_SAMPLES as u32);
            deltas.push(last_delta);
            let mut stts = Vec::new();
            for d in &deltas {
                push_stts(&mut stts, *d);
            }
            let first_tick = prepared[0].tick;
            let last_tick = prepared.last().map(|p| p.tick).unwrap_or(first_tick);
            let duration = last_tick - first_tick + last_delta as u64;
            let media_movie_dur = (duration * MOVIE_TIMESCALE as u64)
                .div_ceil(rate)
                .min(u32::MAX as u64) as u32;
            let edit_delay_ms = round_div(
                first_tick as i128 * MOVIE_TIMESCALE as i128,
                rate as i128,
            )
            .clamp(0, u32::MAX as i128) as u32;
            let movie_dur = edit_delay_ms.saturating_add(media_movie_dur);
            movie_duration_ms = movie_duration_ms.max(movie_dur as u64);

            let asc = match atrack.asc {
                Some(a) if !a.is_empty() => a.to_vec(),
                _ => synth_audio_specific_config(atrack.sample_rate, atrack.channels)?,
            };
            let avg_bitrate = (total_bytes * 8 * rate)
                .checked_div(duration)
                .unwrap_or(0)
                .min(u32::MAX as u64) as u32;
            audio_sample_count += prepared.len();
            tracks.push(PreparedTrack {
                kind: PreparedKind::Audio {
                    channels: atrack.channels,
                    sample_rate: atrack.sample_rate,
                    asc,
                    avg_bitrate,
                    name: atrack
                        .name
                        .map(|s| s.trim().replace('\0', ""))
                        .filter(|s| !s.is_empty()),
                    source_index: ai,
                    sample_indices: prepared.into_iter().map(|p| p.index).collect(),
                },
                track_id: (tracks.len() + 1) as u32,
                timescale: atrack.sample_rate,
                sizes,
                stts,
                sync_samples: Vec::new(),
                rel_offsets,
                total_bytes,
                duration,
                movie_duration: movie_dur,
                edit_delay_ms,
                media_movie_duration: media_movie_dur,
            });
        }

        Ok(Plan {
            tracks,
            movie_duration_ms,
            video_duration_100ns,
            video_sample_count,
            audio_sample_count,
        })
    }

    /// Builds the `moov` atom. `payload_base` is the absolute file offset
    /// where the mdat payload (after the 8-byte mdat header) starts.
    fn moov(&self, ftyp: &[u8], payload_base: u64) -> Vec<u8> {
        let next_track_id = self.tracks.len() as u32 + 1;
        let mut mvhd_body = Vec::with_capacity(100);
        mvhd_body.extend_from_slice(&0u32.to_be_bytes()); // creation_time
        mvhd_body.extend_from_slice(&0u32.to_be_bytes()); // modification_time
        mvhd_body.extend_from_slice(&MOVIE_TIMESCALE.to_be_bytes());
        mvhd_body.extend_from_slice(&(self.movie_duration_ms.min(u32::MAX as u64) as u32).to_be_bytes());
        mvhd_body.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
        mvhd_body.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
        mvhd_body.extend_from_slice(&0u16.to_be_bytes()); // reserved
        mvhd_body.extend_from_slice(&[0u8; 8]); // reserved
        mvhd_body.extend_from_slice(&UNITY_MATRIX);
        mvhd_body.extend_from_slice(&[0u8; 24]); // pre_defined
        mvhd_body.extend_from_slice(&next_track_id.to_be_bytes());
        let mvhd = full_atom(b"mvhd", 0, 0, &mvhd_body);

        let mut moov_body = mvhd;
        // Tracks are stored back to back in the mdat payload.
        let mut track_base = payload_base;
        for track in &self.tracks {
            let mut trak_body = self.tkhd(track);
            if track.edit_delay_ms > 0 {
                trak_body.extend_from_slice(&self.edts(track));
            }
            let mut mdia_body = self.mdhd(track);
            mdia_body.extend_from_slice(&self.hdlr(track));
            mdia_body.extend_from_slice(&self.minf(track, track_base));
            trak_body.extend_from_slice(&atom(b"mdia", &mdia_body));
            moov_body.extend_from_slice(&atom(b"trak", &trak_body));
            track_base += track.total_bytes;
        }
        let _ = ftyp;
        atom(b"moov", &moov_body)
    }

    fn tkhd(&self, track: &PreparedTrack) -> Vec<u8> {
        let mut b = Vec::with_capacity(84);
        b.extend_from_slice(&0u32.to_be_bytes()); // creation_time
        b.extend_from_slice(&0u32.to_be_bytes()); // modification_time
        b.extend_from_slice(&track.track_id.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes()); // reserved
        b.extend_from_slice(&track.movie_duration.to_be_bytes());
        b.extend_from_slice(&[0u8; 8]); // reserved
        b.extend_from_slice(&0u16.to_be_bytes()); // layer
        b.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
        let volume: u16 = match track.kind {
            PreparedKind::Audio { .. } => 0x0100,
            PreparedKind::Video { .. } => 0,
        };
        b.extend_from_slice(&volume.to_be_bytes());
        b.extend_from_slice(&0u16.to_be_bytes()); // reserved
        b.extend_from_slice(&UNITY_MATRIX);
        let (w, h) = match track.kind {
            PreparedKind::Video { width, height, .. } => (width, height),
            PreparedKind::Audio { .. } => (0, 0),
        };
        b.extend_from_slice(&(w << 16).to_be_bytes());
        b.extend_from_slice(&(h << 16).to_be_bytes());
        // flags: track_enabled | track_in_movie
        full_atom(b"tkhd", 0, 0x0000_0003, &b)
    }

    /// Edit list that delays an audio track until its first sample.
    fn edts(&self, track: &PreparedTrack) -> Vec<u8> {
        let mut b = Vec::with_capacity(28);
        b.extend_from_slice(&2u32.to_be_bytes()); // entry_count
        // Entry 1: empty edit (delay) in movie timescale units.
        b.extend_from_slice(&track.edit_delay_ms.to_be_bytes());
        b.extend_from_slice(&(-1i32).to_be_bytes()); // media_time = -1 (empty)
        b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // media_rate 1.0
        // Entry 2: the media itself.
        b.extend_from_slice(&track.media_movie_duration.to_be_bytes());
        b.extend_from_slice(&0u32.to_be_bytes()); // media_time = 0
        b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // media_rate 1.0
        atom(b"edts", &full_atom(b"elst", 0, 0, &b))
    }

    fn mdhd(&self, track: &PreparedTrack) -> Vec<u8> {
        let mut b = Vec::with_capacity(24);
        b.extend_from_slice(&0u32.to_be_bytes()); // creation_time
        b.extend_from_slice(&0u32.to_be_bytes()); // modification_time
        b.extend_from_slice(&track.timescale.to_be_bytes());
        b.extend_from_slice(&(track.duration.min(u32::MAX as u64) as u32).to_be_bytes());
        b.extend_from_slice(&0x55C4u16.to_be_bytes()); // language "und"
        b.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
        full_atom(b"mdhd", 0, 0, &b)
    }

    fn hdlr(&self, track: &PreparedTrack) -> Vec<u8> {
        let (handler, name_owned): (&[u8; 4], Vec<u8>) = match &track.kind {
            PreparedKind::Video { .. } => (b"vide", b"VideoHandler\0".to_vec()),
            PreparedKind::Audio { name, .. } => {
                let mut label = name
                    .as_deref()
                    .unwrap_or("SoundHandler")
                    .as_bytes()
                    .to_vec();
                label.push(0);
                (b"soun", label)
            }
        };
        let mut b = Vec::with_capacity(25 + name_owned.len());
        b.extend_from_slice(&0u32.to_be_bytes()); // pre_defined
        b.extend_from_slice(handler);
        b.extend_from_slice(&[0u8; 12]); // reserved
        b.extend_from_slice(&name_owned);
        full_atom(b"hdlr", 0, 0, &b)
    }

    fn minf(&self, track: &PreparedTrack, payload_base: u64) -> Vec<u8> {
        let mut b = Vec::new();
        match track.kind {
            PreparedKind::Video { .. } => {
                // vmhd: graphicsmode = 0, opcolor = {0,0,0}
                b.extend_from_slice(&full_atom(b"vmhd", 0, 1, &[0u8; 8]));
            }
            PreparedKind::Audio { .. } => {
                // smhd: balance = 0, reserved = 0
                b.extend_from_slice(&full_atom(b"smhd", 0, 0, &[0u8; 4]));
            }
        }
        // dinf -> dref -> url (self-contained)
        let url = full_atom(b"url ", 0, 1, &[]);
        let mut dref_body = Vec::new();
        dref_body.extend_from_slice(&1u32.to_be_bytes());
        dref_body.extend_from_slice(&url);
        let dinf = atom(b"dinf", &full_atom(b"dref", 0, 0, &dref_body));
        b.extend_from_slice(&dinf);
        b.extend_from_slice(&atom(b"stbl", &self.stbl(track, payload_base)));
        atom(b"minf", &b)
    }

    fn stbl(&self, track: &PreparedTrack, payload_base: u64) -> Vec<u8> {
        let mut b = Vec::new();
        // stsd
        let entry = match &track.kind {
            PreparedKind::Video {
                codec,
                width,
                height,
                config_box,
            } => visual_sample_entry(*codec, *width, *height, config_box),
            PreparedKind::Audio {
                channels,
                sample_rate,
                asc,
                avg_bitrate,
                ..
            } => audio_sample_entry(*channels, *sample_rate, track.track_id, asc, *avg_bitrate),
        };
        let mut stsd_body = Vec::new();
        stsd_body.extend_from_slice(&1u32.to_be_bytes());
        stsd_body.extend_from_slice(&entry);
        b.extend_from_slice(&full_atom(b"stsd", 0, 0, &stsd_body));

        // stts
        let mut stts_body = Vec::with_capacity(4 + track.stts.len() * 8);
        stts_body.extend_from_slice(&(track.stts.len() as u32).to_be_bytes());
        for &(count, delta) in &track.stts {
            stts_body.extend_from_slice(&count.to_be_bytes());
            stts_body.extend_from_slice(&delta.to_be_bytes());
        }
        b.extend_from_slice(&full_atom(b"stts", 0, 0, &stts_body));

        // stss (video only)
        if matches!(track.kind, PreparedKind::Video { .. }) {
            let mut stss_body = Vec::with_capacity(4 + track.sync_samples.len() * 4);
            stss_body.extend_from_slice(&(track.sync_samples.len() as u32).to_be_bytes());
            for &n in &track.sync_samples {
                stss_body.extend_from_slice(&n.to_be_bytes());
            }
            b.extend_from_slice(&full_atom(b"stss", 0, 0, &stss_body));
        }

        // stsc: one sample per chunk
        let mut stsc_body = Vec::with_capacity(16);
        stsc_body.extend_from_slice(&1u32.to_be_bytes());
        stsc_body.extend_from_slice(&1u32.to_be_bytes()); // first_chunk
        stsc_body.extend_from_slice(&1u32.to_be_bytes()); // samples_per_chunk
        stsc_body.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
        b.extend_from_slice(&full_atom(b"stsc", 0, 0, &stsc_body));

        // stsz
        let mut stsz_body = Vec::with_capacity(8 + track.sizes.len() * 4);
        stsz_body.extend_from_slice(&0u32.to_be_bytes()); // sample_size = 0 (variable)
        stsz_body.extend_from_slice(&(track.sizes.len() as u32).to_be_bytes());
        for &s in &track.sizes {
            stsz_body.extend_from_slice(&s.to_be_bytes());
        }
        b.extend_from_slice(&full_atom(b"stsz", 0, 0, &stsz_body));

        // stco
        let mut stco_body = Vec::with_capacity(4 + track.rel_offsets.len() * 4);
        stco_body.extend_from_slice(&(track.rel_offsets.len() as u32).to_be_bytes());
        for &rel in &track.rel_offsets {
            let off = payload_base + rel;
            stco_body.extend_from_slice(&(off as u32).to_be_bytes());
        }
        b.extend_from_slice(&full_atom(b"stco", 0, 0, &stco_body));
        b
    }
}

const UNITY_MATRIX: [u8; 36] = [
    0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, // a, b, u
    0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, // c, d, v
    0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00, // x, y, w
];

// ---------------------------------------------------------------------------
// Sample entries and codec configuration boxes
// ---------------------------------------------------------------------------

fn visual_sample_entry(codec: VideoCodec, width: u32, height: u32, config_box: &[u8]) -> Vec<u8> {
    let tag: &[u8; 4] = if codec.is_hevc() { b"hvc1" } else { b"avc1" };
    let mut p = Vec::with_capacity(78 + config_box.len());
    p.extend_from_slice(&[0u8; 6]); // reserved
    p.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    p.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
    p.extend_from_slice(&(width as u16).to_be_bytes());
    p.extend_from_slice(&(height as u16).to_be_bytes());
    p.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horizresolution 72 dpi
    p.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vertresolution 72 dpi
    p.extend_from_slice(&0u32.to_be_bytes()); // reserved
    p.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    p.extend_from_slice(&[0u8; 32]); // compressorname
    p.extend_from_slice(&0x0018u16.to_be_bytes()); // depth
    p.extend_from_slice(&0xFFFFu16.to_be_bytes()); // pre_defined = -1
    p.extend_from_slice(config_box);
    atom(tag, &p)
}

fn audio_sample_entry(
    channels: u16,
    sample_rate: u32,
    track_id: u32,
    asc: &[u8],
    avg_bitrate: u32,
) -> Vec<u8> {
    let mut p = Vec::with_capacity(64);
    p.extend_from_slice(&[0u8; 6]); // reserved
    p.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    p.extend_from_slice(&[0u8; 8]); // reserved
    p.extend_from_slice(&channels.to_be_bytes());
    p.extend_from_slice(&16u16.to_be_bytes()); // samplesize
    p.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
    p.extend_from_slice(&0u16.to_be_bytes()); // reserved
    p.extend_from_slice(&(sample_rate << 16).to_be_bytes());
    p.extend_from_slice(&build_esds(track_id, avg_bitrate, asc));
    atom(b"mp4a", &p)
}

/// Builds the `esds` box (ES_Descriptor + DecoderConfigDescriptor + DecoderSpecificInfo + SLConfig).
fn build_esds(track_id: u32, avg_bitrate: u32, asc: &[u8]) -> Vec<u8> {
    let dsi = descriptor(0x05, asc);
    let mut dcd_body = Vec::with_capacity(13 + dsi.len());
    dcd_body.push(0x40); // objectTypeIndication: MPEG-4 Audio
    dcd_body.push(0x15); // streamType: audio stream (0x05 << 2) | upStream 1
    dcd_body.extend_from_slice(&[0, 0, 0]); // bufferSizeDB
    let max_bitrate = avg_bitrate.saturating_mul(3).max(avg_bitrate);
    dcd_body.extend_from_slice(&max_bitrate.to_be_bytes());
    dcd_body.extend_from_slice(&avg_bitrate.to_be_bytes());
    dcd_body.extend_from_slice(&dsi);
    let dcd = descriptor(0x04, &dcd_body);
    let slc = descriptor(0x06, &[0x02]);
    let mut es_body = Vec::with_capacity(3 + dcd.len() + slc.len());
    es_body.extend_from_slice(&(track_id as u16).to_be_bytes());
    es_body.push(0x00); // flags: no dependency, no URL, no OCR
    es_body.extend_from_slice(&dcd);
    es_body.extend_from_slice(&slc);
    let es = descriptor(0x03, &es_body);
    full_atom(b"esds", 0, 0, &es)
}

/// MPEG-4 descriptor with a 7-bit-per-byte extended length.
fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 4 + body.len());
    out.push(tag);
    let len = body.len();
    if len < 0x80 {
        out.push(len as u8);
    } else {
        out.push(0x80 | ((len >> 21) & 0x7F) as u8);
        out.push(0x80 | ((len >> 14) & 0x7F) as u8);
        out.push(0x80 | ((len >> 7) & 0x7F) as u8);
        out.push((len & 0x7F) as u8);
    }
    out.extend_from_slice(body);
    out
}

fn build_avcc(sps: &[u8], pps: &[u8]) -> Result<Vec<u8>, MuxError> {
    if sps.len() < 4 {
        return Err(invalid("H.264 SPS is too short"));
    }
    let sps_len = u16::try_from(sps.len()).map_err(|_| invalid("H.264 SPS too large"))?;
    let pps_len = u16::try_from(pps.len()).map_err(|_| invalid("H.264 PPS too large"))?;
    let mut p = Vec::with_capacity(16 + sps.len() + pps.len());
    p.push(1); // configurationVersion
    p.push(sps[1]); // AVCProfileIndication
    p.push(sps[2]); // profile_compatibility
    p.push(sps[3]); // AVCLevelIndication
    p.push(0xFF); // lengthSizeMinusOne = 3 (4-byte lengths)
    p.push(0xE1); // numOfSequenceParameterSets = 1
    p.extend_from_slice(&sps_len.to_be_bytes());
    p.extend_from_slice(sps);
    p.push(1); // numOfPictureParameterSets
    p.extend_from_slice(&pps_len.to_be_bytes());
    p.extend_from_slice(pps);
    // High profile family extension (chroma_format_idc=1, 8-bit luma/chroma).
    let profile = sps[1];
    if matches!(profile, 100 | 110 | 122 | 244) {
        p.push(0xFD); // 111111 + chroma_format_idc(1)
        p.push(0xF8); // bit_depth_luma_minus8 = 0
        p.push(0xF8); // bit_depth_chroma_minus8 = 0
        p.push(0); // numOfSequenceParameterSetExt = 0
    }
    Ok(atom(b"avcC", &p))
}

fn build_hvcc(vps: Option<&[u8]>, sps: &[u8], pps: &[u8]) -> Result<Vec<u8>, MuxError> {
    // HEVC SPS payload: 2-byte NAL header, 1 byte vps_id/sub_layers/nesting,
    // then profile_tier_level: profile byte (3), compat (4..8),
    // constraint flags (8..14), level_idc (14).
    if sps.len() < 15 {
        return Err(invalid("HEVC SPS is too short"));
    }
    let mut p = Vec::with_capacity(32 + sps.len() + pps.len());
    p.push(1); // configurationVersion
    p.push(sps[3]); // general_profile_space(2) | tier(1) | profile_idc(5)
    p.extend_from_slice(&sps[4..8]); // general_profile_compatibility_flags
    p.extend_from_slice(&sps[8..14]); // general_constraint_indicator_flags (48 bits)
    p.push(sps[14]); // general_level_idc
    p.extend_from_slice(&[0xF0, 0x00]); // reserved(4) | min_spatial_segmentation_idc(12) = 0
    p.push(0xFC); // reserved(6) | parallelismType(2) = 0
    p.push(0xFD); // reserved(6) | chromaFormat(2) = 1 (4:2:0)
    p.push(0xF8); // reserved(5) | bitDepthLumaMinus8(3) = 0
    p.push(0xF8); // reserved(5) | bitDepthChromaMinus8(3) = 0
    p.extend_from_slice(&0u16.to_be_bytes()); // avgFrameRate = 0 (unspecified)
    // constantFrameRate(2)=0 | numTemporalLayers(3)=1 | temporalIdNested(1)=1 | lengthSizeMinusOne(2)=3
    p.push(0x0F);
    let mut arrays: Vec<(u8, &[u8])> = Vec::with_capacity(3);
    if let Some(v) = vps {
        arrays.push((HEVC_VPS, v));
    }
    arrays.push((HEVC_SPS, sps));
    arrays.push((HEVC_PPS, pps));
    p.push(arrays.len() as u8);
    for (nal_type, nal) in arrays {
        p.push(0x80 | (nal_type & 0x3F)); // array_completeness=1 | reserved=0 | NAL_unit_type
        p.extend_from_slice(&1u16.to_be_bytes()); // numNalus
        let len = u16::try_from(nal.len()).map_err(|_| invalid("HEVC parameter set too large"))?;
        p.extend_from_slice(&len.to_be_bytes());
        p.extend_from_slice(nal);
    }
    Ok(atom(b"hvcC", &p))
}

/// Builds a two-byte AudioSpecificConfig for AAC-LC.
fn synth_audio_specific_config(sample_rate: u32, channels: u16) -> Result<Vec<u8>, MuxError> {
    const FREQ_INDEX: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let freq_idx = FREQ_INDEX
        .iter()
        .position(|&r| r == sample_rate)
        .ok_or_else(|| invalid(format!("unsupported AAC sample rate {sample_rate}")))? as u8;
    if channels == 0 || channels > 2 {
        return Err(invalid(format!("unsupported AAC channel count {channels}")));
    }
    let object_type: u8 = 2; // AAC-LC
    // 5 bits object type | 4 bits sampling frequency index | 4 bits channel config | 3 bits zero
    let bits: u16 = ((object_type as u16) << 11) | ((freq_idx as u16) << 7) | (channels << 3);
    Ok(vec![(bits >> 8) as u8, (bits & 0xFF) as u8])
}

// ---------------------------------------------------------------------------
// Atom helpers
// ---------------------------------------------------------------------------

fn atom(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + payload.len());
    v.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    v.extend_from_slice(tag);
    v.extend_from_slice(payload);
    v
}

fn full_atom(tag: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(12 + payload.len());
    v.extend_from_slice(&((12 + payload.len()) as u32).to_be_bytes());
    v.extend_from_slice(tag);
    v.push(version);
    v.push(((flags >> 16) & 0xFF) as u8);
    v.push(((flags >> 8) & 0xFF) as u8);
    v.push((flags & 0xFF) as u8);
    v.extend_from_slice(payload);
    v
}

fn ftyp_box() -> Vec<u8> {
    let mut p = Vec::with_capacity(24);
    p.extend_from_slice(b"isom"); // major_brand
    p.extend_from_slice(&0x0000_0200u32.to_be_bytes()); // minor_version
    p.extend_from_slice(b"isom");
    p.extend_from_slice(b"iso2");
    p.extend_from_slice(b"avc1");
    p.extend_from_slice(b"mp41");
    atom(b"ftyp", &p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ringclip_core::EncodedSample;
    use std::sync::Arc;

    fn sample(data: Vec<u8>, pts: i64, dur: i64, key: bool) -> SampleRef {
        Arc::new(EncodedSample::new(data, pts, dur, key))
    }

    /// Minimal Annex-B H.264 access units: SPS + PPS + IDR for key frames.
    fn h264_au(key: bool, payload_len: usize) -> Vec<u8> {
        let mut v = Vec::new();
        if key {
            v.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x1F, 0xAC, 0xD9, 0x40]);
            v.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0xB0]);
            v.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]);
        } else {
            v.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x24]);
        }
        v.extend(std::iter::repeat_n(0x21u8, payload_len));
        v
    }

    /// Minimal Annex-B HEVC access units (VPS/SPS/PPS + IDR_W_RADL).
    fn hevc_au(key: bool) -> Vec<u8> {
        let mut v = Vec::new();
        if key {
            v.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF]);
            // NAL header 0x42 0x01, sps[2]=0x01, profile byte 0x01 (Main),
            // compat 0x60000000, constraint 0x900000000000, level_idc 0x5D (93).
            v.extend_from_slice(&[0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x00, 0x90, 0x00, 0x00, 0x00, 0x00, 0x00, 0x5D, 0x95, 0x98, 0x09]);
            v.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x72, 0xB4, 0x62, 0x40]);
            v.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x08, 0x40]);
        } else {
            v.extend_from_slice(&[0, 0, 0, 1, 0x02, 0x01, 0xD0, 0x09, 0x30]);
        }
        v
    }

    fn aac_frames(count: usize, rate: u32) -> Vec<SampleRef> {
        let dur = (AAC_FRAME_SAMPLES as i64 * UNITS_PER_SEC + rate as i64 / 2) / rate as i64;
        (0..count)
            .map(|i| sample(vec![0x21, 0x10, i as u8, 0xAA, 0xBB], i as i64 * dur, dur, true))
            .collect()
    }

    // ---- tiny MP4 parser used only by tests ----
    fn boxes(buf: &[u8]) -> Vec<([u8; 4], usize, usize)> {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while pos + 8 <= buf.len() {
            let size = u32::from_be_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
            let tag: [u8; 4] = buf[pos + 4..pos + 8].try_into().unwrap();
            assert!(size >= 8 && pos + size <= buf.len(), "bad box {tag:?} size {size}");
            out.push((tag, pos, pos + size));
            pos += size;
        }
        assert_eq!(pos, buf.len(), "trailing bytes after boxes");
        out
    }

    fn find(buf: &[u8], tag: &[u8; 4]) -> Option<Vec<u8>> {
        // Searches nested atoms by size-prefixed tags (sufficient for tests).
        let mut pos = 0usize;
        while pos + 8 <= buf.len() {
            let size = u32::from_be_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
            if size < 8 || pos + size > buf.len() {
                pos += 1;
                continue;
            }
            if &buf[pos + 4..pos + 8] == tag {
                return Some(buf[pos..pos + size].to_vec());
            }
            pos += 1;
        }
        None
    }

    fn be32(b: &[u8], off: usize) -> u32 {
        u32::from_be_bytes(b[off..off + 4].try_into().unwrap())
    }

    /// Byte offset of the first size-prefixed atom with `tag` in `buf`.
    fn find_offset(buf: &[u8], tag: &[u8; 4]) -> Option<usize> {
        let mut pos = 0usize;
        while pos + 8 <= buf.len() {
            let size = u32::from_be_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
            if size >= 8 && pos + size <= buf.len() && &buf[pos + 4..pos + 8] == tag {
                return Some(pos);
            }
            pos += 1;
        }
        None
    }

    #[test]
    fn muxes_h264_and_aac_to_a_well_formed_mp4() {
        let mut v = Vec::new();
        let mut a = Vec::new();
        for i in 0..60i64 {
            a.push(sample(h264_au(i % 30 == 0, 10 + (i as usize % 7)), i * 166_667, 166_667, i % 30 == 0));
        }
        let audio_samples = aac_frames(47, 48_000);
        let video = VideoTrack {
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            fps_num: 60,
            fps_den: 1,
            samples: &a,
        };
        let audio = [AudioTrack {
            sample_rate: 48_000,
            channels: 2,
            asc: None,
            name: Some("Game + Mic"),
            samples: &audio_samples,
        }];
        let summary = mux_to_writer(&mut v, &video, &audio).expect("mux");
        assert_eq!(summary.video_samples, 60);
        assert_eq!(summary.audio_samples, 47);
        assert_eq!(summary.bytes as usize, v.len());
        // Audio (47 AAC frames = 1002.7 ms) is slightly longer than the 1000 ms video.
        assert!((summary.movie_duration_ms as i64 - 1003).abs() <= 1, "{}", summary.movie_duration_ms);
        assert!((summary.duration_100ns - 10_000_000).abs() <= 100, "{}", summary.duration_100ns);

        // Top-level layout: ftyp, moov, mdat.
        let top = boxes(&v);
        let tags: Vec<[u8; 4]> = top.iter().map(|b| b.0).collect();
        assert_eq!(tags, vec![*b"ftyp", *b"moov", *b"mdat"]);

        // Brand.
        let ftyp = &v[top[0].1..top[0].2];
        assert_eq!(&ftyp[8..12], b"isom");

        // moov must contain the expected boxes and the sample entry.
        let moov = &v[top[1].1..top[1].2];
        for tag in [b"mvhd", b"tkhd", b"mdhd", b"hdlr", b"vmhd", b"smhd", b"stsd", b"stts", b"stss", b"stsc", b"stsz", b"stco", b"avcC", b"mp4a", b"esds"] {
            assert!(find(moov, tag).is_some(), "missing box {:?}", String::from_utf8_lossy(tag));
        }
        assert!(find(moov, b"hvcC").is_none());
        assert!(moov.windows(b"Game + Mic\0".len()).any(|w| w == b"Game + Mic\0"));

        // Two video/audio tracks (trak boxes).
        let mut count_trak = 0;
        let mut p = 0usize;
        while let Some(rel) = find_offset(&moov[p..], b"trak") {
            count_trak += 1;
            p += rel + 8;
        }
        assert_eq!(count_trak, 2);

        // stco chunk offsets of both tracks must point inside the mdat payload.
        let mdat_start = top[2].1;
        let mdat_payload_start = mdat_start + 8;
        let mdat_end = top[2].2;
        let mut p = 0usize;
        let mut tracks_checked = 0;
        while p < moov.len() {
            let Some(rel) = find_offset(&moov[p..], b"stco") else { break };
            let stco = find(&moov[p..], b"stco").unwrap();
            // stco: 8-byte header + 4-byte version/flags, then entry_count, then entries.
            let entry_count = be32(&stco, 12) as usize;
            assert!(entry_count > 0);
            for i in 0..entry_count {
                let off = be32(&stco, 16 + i * 4) as usize;
                assert!(
                    off >= mdat_payload_start && off < mdat_end,
                    "chunk offset {off} outside mdat {mdat_payload_start}..{mdat_end}"
                );
            }
            // Offsets must be strictly increasing (one chunk per sample, in order).
            for i in 1..entry_count {
                let prev = be32(&stco, 16 + (i - 1) * 4);
                let cur = be32(&stco, 16 + i * 4);
                assert!(cur > prev, "chunk offsets must increase");
            }
            tracks_checked += 1;
            p += rel + 8;
        }
        assert_eq!(tracks_checked, 2);

        // Sum of all stsz sizes equals the mdat payload size.
        let mut total_samples = 0usize;
        let mut total_payload = 0u64;
        let mut p = 0usize;
        while p < moov.len() {
            let Some(rel) = find_offset(&moov[p..], b"stsz") else { break };
            let stsz = find(&moov[p..], b"stsz").unwrap();
            // stsz: 12-byte header, sample_size (12), entry_count (16), entries (20..).
            assert_eq!(be32(&stsz, 12), 0, "stsz sample_size must be 0 for variable sizes");
            let count = be32(&stsz, 16) as usize;
            let mut sum = 0u64;
            for i in 0..count {
                sum += be32(&stsz, 20 + i * 4) as u64;
            }
            total_samples += count;
            total_payload += sum;
            p += rel + 8;
        }
        assert_eq!(total_samples, 60 + 47);
        assert_eq!(total_payload, (mdat_end - mdat_payload_start) as u64);

        // First video sample: length-prefixed SPS, PPS, IDR (starts with 00 00 00 04 67 or 0x67 len).
        let first_video = find(moov, b"stco").unwrap();
        let off = be32(&first_video, 16) as usize;
        assert_eq!(&v[off..off + 4], &[0, 0, 0, 7]);
        assert_eq!(v[off + 4], 0x67);

        // avcC fields.
        let avcc = find(moov, b"avcC").unwrap();
        assert_eq!(&avcc[8..12], &[1, 0x64, 0x00, 0x1F]);
        assert_eq!(avcc[12], 0xFF);
        assert_eq!(avcc[13], 0xE1);
        assert_eq!(u16::from_be_bytes([avcc[14], avcc[15]]) as usize, 7);

        // Synthesized AAC-LC AudioSpecificConfig for 48 kHz stereo = 0x11 0x90.
        let esds = find(moov, b"esds").unwrap();
        let pos = esds.windows(2).position(|w| w == [0x11, 0x90]).expect("ASC 0x11 0x90 in esds");
        assert!(pos > 0);
        // mp4a sample entry fields: channels at entry offset 8+16, sample rate after.
        let mp4a = find(moov, b"mp4a").unwrap();
        assert_eq!(u16::from_be_bytes([mp4a[8 + 16], mp4a[8 + 17]]), 2);
        assert_eq!(be32(&mp4a, 8 + 24), 48_000 << 16);
    }

    #[test]
    fn muxes_hevc_with_two_audio_tracks() {
        let mut v = Vec::new();
        let video_samples: Vec<SampleRef> = (0..30i64)
            .map(|i| sample(hevc_au(i == 0), i * 333_333, 333_333, i == 0))
            .collect();
        let mic = aac_frames(14, 48_000);
        let sys = aac_frames(14, 44_100);
        let video = VideoTrack {
            codec: VideoCodec::Hevc,
            width: 1280,
            height: 720,
            fps_num: 30,
            fps_den: 1,
            samples: &video_samples,
        };
        let audio = [
            AudioTrack { sample_rate: 48_000, channels: 2, asc: None, name: Some("System Audio"), samples: &sys[..0] },
            AudioTrack { sample_rate: 48_000, channels: 1, asc: None, name: Some("Microphone"), samples: &mic },
        ];
        // First audio track has no samples and must be skipped; second becomes track 2.
        let summary = mux_to_writer(&mut v, &video, &audio).unwrap();
        assert_eq!(summary.audio_samples, 14);
        let top = boxes(&v);
        assert_eq!(top[0].0, *b"ftyp");
        let moov = &v[top[1].1..top[1].2];
        assert!(find(moov, b"hvcC").is_some());
        assert!(find(moov, b"hvc1").is_some());
        assert!(find(moov, b"avcC").is_none());
        let hvcc = find(moov, b"hvcC").unwrap();
        // configurationVersion, profile byte from the SPS, level at payload offset 12.
        assert_eq!(hvcc[8], 1);
        assert_eq!(hvcc[9], 0x01);
        assert_eq!(hvcc[8 + 12], 0x5D); // sps[14] = level_idc 93 (main tier level 3.1)
        assert_eq!(hvcc[8 + 21], 0x0F); // constantFrameRate..lengthSizeMinusOne = 3
        assert_eq!(hvcc[8 + 22], 3); // three arrays: VPS, SPS, PPS
        // Array headers must carry completeness=1 and the right NAL types.
        assert_eq!(hvcc[8 + 23], 0x80 | 32);
        // The mp4a ASC for mono 48 kHz = 0x11 0x88? object 2, freq 3, ch 1: 00010 0011 0001 000 = 0x11 0x88.
        let esds = find(moov, b"esds").unwrap();
        assert!(esds.windows(2).any(|w| w == [0x11, 0x88]), "mono ASC missing");
        assert!(moov.windows(b"Microphone\0".len()).any(|w| w == b"Microphone\0"));
    }

    #[test]
    fn audio_starting_after_video_gets_an_empty_edit() {
        // 60 video frames = 1000 ms.
        let video_samples: Vec<SampleRef> = (0..60i64)
            .map(|i| sample(h264_au(i == 0, 4), i * 166_667, 166_667, i == 0))
            .collect();
        // Audio starts 500 ms into the clip: 14 AAC frames.
        let dur = (AAC_FRAME_SAMPLES as i64 * UNITS_PER_SEC + 24_000) / 48_000;
        let audio_samples: Vec<SampleRef> = (0..14i64)
            .map(|i| sample(vec![0x21, 0x10, i as u8, 0xAA, 0xBB], 5_000_000 + i * dur, dur, true))
            .collect();
        let video = VideoTrack {
            codec: VideoCodec::H264,
            width: 640,
            height: 360,
            fps_num: 60,
            fps_den: 1,
            samples: &video_samples,
        };
        let audio = [AudioTrack { sample_rate: 48_000, channels: 2, asc: None, name: None, samples: &audio_samples }];
        let mut out = Vec::new();
        let summary = mux_to_writer(&mut out, &video, &audio).unwrap();
        assert_eq!(summary.audio_samples, 14);
        let top = boxes(&out);
        let moov = &out[top[1].1..top[1].2];
        let edts = find(moov, b"edts").expect("edts for delayed audio");
        let elst = find(&edts, b"elst").expect("elst inside edts");
        assert_eq!(be32(&elst, 12), 2, "two edit entries");
        assert_eq!(be32(&elst, 16), 500, "500 ms empty edit");
        assert_eq!(i32::from_be_bytes(elst[20..24].try_into().unwrap()), -1);
        // Media segment: 14 * 1024 samples = 298.667 ms -> 299 ms.
        assert_eq!(be32(&elst, 28), 299);
        assert_eq!(be32(&elst, 32), 0);
        // The video track has no edit list, so only one edts box exists.
        let video_trak = find(moov, b"trak").unwrap();
        assert!(find(&video_trak, b"edts").is_none());
    }

    #[test]
    fn rejects_bad_input() {
        // Empty video.
        let video = VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, fps_num: 30, fps_den: 1, samples: &[] };
        let mut out = Vec::new();
        assert!(matches!(mux_to_writer(&mut out, &video, &[]), Err(MuxError::InvalidData(_))));

        // Clip does not start with a key frame.
        let p_only = vec![sample(h264_au(false, 4), 0, 33_333, false)];
        let video = VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, fps_num: 30, fps_den: 1, samples: &p_only };
        let err = mux_to_writer(&mut out, &video, &[]).unwrap_err();
        assert!(err.to_string().contains("key frame"), "{err}");

        // Missing parameter sets.
        let idr_only = vec![sample(vec![0, 0, 0, 1, 0x65, 1, 2, 3], 0, 33_333, true)];
        let video = VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, fps_num: 30, fps_den: 1, samples: &idr_only };
        let err = mux_to_writer(&mut out, &video, &[]).unwrap_err();
        assert!(err.to_string().contains("SPS"), "{err}");

        // Non-increasing video timestamps (B-frame order) are rejected.
        let bad = vec![
            sample(h264_au(true, 0), 0, 33_333, true),
            sample(h264_au(false, 0), 66_666, 33_333, false),
            sample(h264_au(false, 0), 33_333, 33_333, false),
        ];
        let video = VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, fps_num: 30, fps_den: 1, samples: &bad };
        let err = mux_to_writer(&mut out, &video, &[]).unwrap_err();
        assert!(err.to_string().contains("increase"), "{err}");
    }

    #[test]
    fn length_prefixed_input_is_accepted() {
        let mut au = Vec::new();
        for nal in [&[0x67u8, 0x42, 0x00, 0x1E][..], &[0x68, 0xCE, 0x3C, 0x80][..], &[0x65, 0x88][..]] {
            au.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            au.extend_from_slice(nal);
        }
        let samples = vec![sample(au.clone(), 0, 33_333, true), sample(au, 33_333, 33_333, true)];
        let video = VideoTrack { codec: VideoCodec::H264, width: 640, height: 360, fps_num: 30, fps_den: 1, samples: &samples };
        let mut out = Vec::new();
        let summary = mux_to_writer(&mut out, &video, &[]).unwrap();
        assert_eq!(summary.video_samples, 2);
        let top = boxes(&out);
        let moov = &out[top[1].1..top[1].2];
        let stco = find(moov, b"stco").unwrap();
        let off = be32(&stco, 16) as usize;
        assert_eq!(&out[off..off + 4], &[0, 0, 0, 4]);
        assert_eq!(out[off + 4], 0x67);
    }

    #[test]
    fn audio_only_frames_skip_out_of_order_and_asc_values() {
        assert_eq!(synth_audio_specific_config(48_000, 2).unwrap(), vec![0x11, 0x90]);
        assert_eq!(synth_audio_specific_config(44_100, 2).unwrap(), vec![0x12, 0x10]);
        assert_eq!(synth_audio_specific_config(48_000, 1).unwrap(), vec![0x11, 0x88]);
        assert!(synth_audio_specific_config(12_345, 2).is_err());
        assert!(synth_audio_specific_config(48_000, 3).is_err());

        // Audio track with one duplicate timestamp: the duplicate is skipped, not fatal.
        let dup = vec![
            sample(vec![1, 2, 3], 0, 213_333, true),
            sample(vec![1, 2, 3], 0, 213_333, true),
            sample(vec![1, 2, 3], 426_666, 213_333, true),
        ];
        let v = vec![sample(h264_au(true, 0), 0, 1_000_000, true)];
        let video = VideoTrack { codec: VideoCodec::H264, width: 320, height: 180, fps_num: 1, fps_den: 1, samples: &v };
        let audio = [AudioTrack { sample_rate: 48_000, channels: 2, asc: Some(&[0x11, 0x90]), name: None, samples: &dup }];
        let mut out = Vec::new();
        let summary = mux_to_writer(&mut out, &video, &audio).unwrap();
        assert_eq!(summary.audio_samples, 2);
    }

    #[test]
    fn esds_descriptor_lengths_support_long_blobs() {
        let long = descriptor(0x05, &[0u8; 300]);
        // tag, 4-byte extended length (0x80,0x80,0x82,0x2C = 300), then 300 bytes.
        assert_eq!(&long[..5], &[0x05, 0x80, 0x80, 0x82, 0x2C]);
        assert_eq!(long.len(), 305);
    }
}
