//! Real-time QPC-aligned stereo PCM mixer for combining loopback and microphone
//! audio into a single playable track.
//!
//! Each source converts incoming packets to 48 kHz stereo `f32` frames and
//! pushes them stamped with their frame index relative to the capture session
//! epoch. The mixer waits a small delay window behind real time (100 ms) so
//! packets from both WASAPI threads arrive before the window is emitted,
//! filling gaps (such as a silent loopback endpoint) with zeros and applying
//! a smooth limiter above -0.9 dBFS so summed peaks do not clip harshly.

use ringclip_core::{PcmFormat, PcmKind, UNITS_PER_SEC};
use std::collections::VecDeque;

/// Output sample rate of the mixed stream (Hz).
pub const MIX_RATE: u32 = 48_000;
/// Output channel count of the mixed stream (stereo).
pub const MIX_CHANNELS: u16 = 2;
/// Output PCM format accepted by the AAC encoder.
pub const MIX_FORMAT: PcmFormat = PcmFormat {
    sample_rate: MIX_RATE,
    channels: MIX_CHANNELS,
    kind: PcmKind::F32,
};

/// Delay behind real time before mixing (100 ms at 48 kHz).
const MIX_DELAY_FRAMES: i64 = (MIX_RATE as i64) / 10;
/// Chunk size emitted to the AAC encoder (matches one AAC-LC frame).
const MIX_QUANTUM: i64 = 1024;
/// Maximum drift/jitter snapped to a source's previous end frame (1 ms).
const JITTER_SNAP_FRAMES: i64 = (MIX_RATE as i64) / 1000;
/// Maximum audio held per source or lagged behind real time (2 s).
const MAX_LAG_FRAMES: i64 = (MIX_RATE as i64) * 2;

/// Input slot of [`PcmMixer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MixSource {
    /// System / game loopback capture.
    Loopback = 0,
    /// Microphone capture.
    Microphone = 1,
}

impl MixSource {
    fn index(self) -> usize {
        self as usize
    }
}

struct Segment {
    start_frame: i64,
    frames: Vec<[f32; 2]>,
}

impl Segment {
    fn end_frame(&self) -> i64 {
        self.start_frame + self.frames.len() as i64
    }
}

#[derive(Default)]
struct SourceQueue {
    segments: VecDeque<Segment>,
    last_end: Option<i64>,
}

impl SourceQueue {
    fn push(&mut self, mut start_frame: i64, frames: Vec<[f32; 2]>) {
        if frames.is_empty() {
            return;
        }
        // Absorb small QPC rounding jitter so continuous streams do not get
        // 1-sample clicks or overlaps.
        if let Some(prev_end) = self.last_end {
            let delta = start_frame - prev_end;
            if delta.abs() <= JITTER_SNAP_FRAMES {
                start_frame = prev_end;
            }
        }
        let end = start_frame + frames.len() as i64;
        self.last_end = Some(self.last_end.map_or(end, |prev| prev.max(end)));
        self.segments.push_back(Segment { start_frame, frames });
        // Bound queue size if the consumer ever stalls.
        while let Some(front) = self.segments.front() {
            if end - front.start_frame > MAX_LAG_FRAMES {
                self.segments.pop_front();
            } else {
                break;
            }
        }
    }

    fn earliest_frame(&self) -> Option<i64> {
        self.segments.front().map(|s| s.start_frame)
    }

    fn latest_end(&self) -> Option<i64> {
        self.segments.back().map(Segment::end_frame)
    }

    fn mix_into(&mut self, window_start: i64, acc: &mut [[f32; 2]]) -> bool {
        let window_end = window_start + acc.len() as i64;
        let mut mixed_any = false;
        while let Some(front) = self.segments.front() {
            if front.end_frame() <= window_start {
                self.segments.pop_front();
            } else {
                break;
            }
        }
        for seg in &self.segments {
            let seg_end = seg.end_frame();
            if seg.start_frame >= window_end {
                break;
            }
            let overlap_start = window_start.max(seg.start_frame);
            let overlap_end = window_end.min(seg_end);
            if overlap_end <= overlap_start {
                continue;
            }
            let dst_off = (overlap_start - window_start) as usize;
            let src_off = (overlap_start - seg.start_frame) as usize;
            let count = (overlap_end - overlap_start) as usize;
            for (dst, src) in acc[dst_off..dst_off + count]
                .iter_mut()
                .zip(&seg.frames[src_off..src_off + count])
            {
                dst[0] += src[0];
                dst[1] += src[1];
            }
            mixed_any = true;
        }
        while let Some(front) = self.segments.front() {
            if front.end_frame() <= window_end {
                self.segments.pop_front();
            } else {
                break;
            }
        }
        mixed_any
    }
}

/// Converts a 100 ns timestamp (relative to session epoch) into a 48 kHz frame index.
pub fn pts_100ns_to_frame(pts_100ns: i64) -> i64 {
    let num = pts_100ns.max(0) as i128 * MIX_RATE as i128;
    let den = UNITS_PER_SEC as i128;
    ((num + den / 2) / den) as i64
}

/// Converts a 48 kHz frame index into a 100 ns timestamp.
pub fn frame_to_pts_100ns(frame: i64) -> i64 {
    let num = frame.max(0) as i128 * UNITS_PER_SEC as i128;
    let den = MIX_RATE as i128;
    ((num + den / 2) / den) as i64
}

/// Two-source 48 kHz stereo timeline mixer.
#[derive(Default)]
pub struct PcmMixer {
    sources: [SourceQueue; 2],
    cursor: Option<i64>,
    /// Reusable mix scratch buffer so `emit_ready` avoids allocating per quantum.
    acc: Vec<[f32; 2]>,
}

impl PcmMixer {
    /// Creates an empty mixer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues pre-converted 48 kHz stereo `f32` frames for `source` (lets callers
    /// run format conversion outside the mixer mutex).
    pub fn push_stereo_frames(
        &mut self,
        source: MixSource,
        frames: Vec<[f32; 2]>,
        pts_100ns: i64,
    ) {
        if frames.is_empty() {
            return;
        }
        let start_frame = pts_100ns_to_frame(pts_100ns);
        self.sources[source.index()].push(start_frame, frames);
    }

    /// Queues PCM frames for `source`, starting at `pts_100ns` relative to the
    /// session epoch. Converts sample rate, channel count and sample type to
    /// 48 kHz stereo `f32`.
    pub fn push_pcm(
        &mut self,
        source: MixSource,
        format: PcmFormat,
        pcm: &[u8],
        frames: u32,
        pts_100ns: i64,
    ) {
        if frames == 0 {
            return;
        }
        let converted = to_stereo_f32_48k(format, pcm, frames);
        self.push_stereo_frames(source, converted, pts_100ns);
    }

    /// Emits all mixed blocks that are ready as of `now_pts_100ns`. When
    /// `flush_all` is `true`, emits every remaining queued sample regardless of
    /// the delay window.
    ///
    /// Returns `(pts_100ns, interleaved_stereo_f32_le_bytes)` blocks ready for
    /// [`MIX_FORMAT`] encoding.
    pub fn emit_ready(&mut self, now_pts_100ns: i64, flush_all: bool) -> Vec<(i64, Vec<u8>)> {
        let earliest = self
            .sources
            .iter()
            .filter_map(SourceQueue::earliest_frame)
            .min();
        let latest = self
            .sources
            .iter()
            .filter_map(SourceQueue::latest_end)
            .max();
        let now_frame = pts_100ns_to_frame(now_pts_100ns);
        let safe_end = if flush_all {
            match latest {
                Some(end) => end,
                None => return Vec::new(),
            }
        } else {
            now_frame - MIX_DELAY_FRAMES
        };
        let cursor = match self.cursor {
            Some(c) => c,
            None => {
                let Some(first) = earliest else {
                    return Vec::new();
                };
                if !flush_all && safe_end <= first {
                    return Vec::new();
                }
                self.cursor = Some(first.max(0));
                first.max(0)
            }
        };
        if safe_end <= cursor {
            return Vec::new();
        }
        // If we fell very far behind (system stall), skip ahead so RAM stays bounded.
        let mut cur = if !flush_all && safe_end - cursor > MAX_LAG_FRAMES {
            safe_end - MIX_DELAY_FRAMES
        } else {
            cursor
        };
        let mut out = Vec::new();
        while cur < safe_end {
            let remaining = safe_end - cur;
            let len = if flush_all {
                remaining.min(MIX_QUANTUM)
            } else if remaining >= MIX_QUANTUM {
                MIX_QUANTUM
            } else {
                break;
            };
            self.acc.clear();
            self.acc.resize(len as usize, [0.0f32; 2]);
            let mut mixed_any = false;
            for q in &mut self.sources {
                mixed_any |= q.mix_into(cur, &mut self.acc);
            }
            let bytes = if mixed_any {
                let mut bytes = Vec::with_capacity(self.acc.len() * 8);
                for &frame in &self.acc {
                    bytes.extend_from_slice(&soft_clip(frame[0]).to_le_bytes());
                    bytes.extend_from_slice(&soft_clip(frame[1]).to_le_bytes());
                }
                bytes
            } else {
                vec![0u8; self.acc.len() * 8]
            };
            out.push((frame_to_pts_100ns(cur), bytes));
            cur += len;
        }
        self.cursor = Some(cur);
        out
    }
}

/// Converts interleaved `F32`/`I16` mono/stereo PCM at any non-zero rate into
/// 48 kHz stereo `f32` frames.
pub fn to_stereo_f32_48k(format: PcmFormat, pcm: &[u8], frames: u32) -> Vec<[f32; 2]> {
    let frames = frames as usize;
    if frames == 0 || format.sample_rate == 0 || format.channels == 0 {
        return Vec::new();
    }
    let expected = format.bytes_for_frames(frames as u32);
    if pcm.len() < expected {
        return Vec::new();
    }
    const INV_I16: f32 = 1.0 / 32768.0;
    let ch = format.channels as usize;
    // Fast path for the common 48 kHz stereo float32 mix format.
    if format.sample_rate == MIX_RATE && ch == 2 && format.kind == PcmKind::F32 {
        let mut out = Vec::with_capacity(frames);
        for chunk in pcm[..expected].chunks_exact(8) {
            let l = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let r = f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            out.push([sanitize_sample(l), sanitize_sample(r)]);
        }
        return out;
    }
    let read_frame = |idx: usize| -> [f32; 2] {
        match format.kind {
            PcmKind::F32 => {
                let base = idx * ch * 4;
                let l = f32::from_le_bytes([
                    pcm[base],
                    pcm[base + 1],
                    pcm[base + 2],
                    pcm[base + 3],
                ]);
                let r = if ch >= 2 {
                    f32::from_le_bytes([
                        pcm[base + 4],
                        pcm[base + 5],
                        pcm[base + 6],
                        pcm[base + 7],
                    ])
                } else {
                    l
                };
                [sanitize_sample(l), sanitize_sample(r)]
            }
            PcmKind::I16 => {
                let base = idx * ch * 2;
                let l = i16::from_le_bytes([pcm[base], pcm[base + 1]]) as f32 * INV_I16;
                let r = if ch >= 2 {
                    i16::from_le_bytes([pcm[base + 2], pcm[base + 3]]) as f32 * INV_I16
                } else {
                    l
                };
                [l, r]
            }
        }
    };
    if format.sample_rate == MIX_RATE {
        let mut out = Vec::with_capacity(frames);
        for i in 0..frames {
            out.push(read_frame(i));
        }
        return out;
    }
    let out_frames = ((frames as u64 * MIX_RATE as u64 + format.sample_rate as u64 / 2)
        / format.sample_rate as u64)
        .max(1) as usize;
    let ratio = format.sample_rate as f64 / MIX_RATE as f64;
    let mut out = Vec::with_capacity(out_frames);
    for i in 0..out_frames {
        let pos = i as f64 * ratio;
        let idx0 = (pos.floor() as usize).min(frames - 1);
        let idx1 = (idx0 + 1).min(frames - 1);
        let frac = (pos - idx0 as f64) as f32;
        let a = read_frame(idx0);
        let b = read_frame(idx1);
        out.push([
            a[0] + (b[0] - a[0]) * frac,
            a[1] + (b[1] - a[1]) * frac,
        ]);
    }
    out
}

#[inline]
fn sanitize_sample(x: f32) -> f32 {
    if x.is_finite() { x } else { 0.0 }
}

/// Bit-exact below 0.9 (~ -0.9 dBFS); smoothly approaches +/-1.0 above it.
#[inline]
fn soft_clip(x: f32) -> f32 {
    let a = x.abs();
    if a <= 0.9 {
        x
    } else {
        let over = a - 0.9;
        x.signum() * (0.9 + 0.1 * (over / 0.1).tanh())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f32_bytes(frames: &[[f32; 2]]) -> Vec<u8> {
        let mut b = Vec::with_capacity(frames.len() * 8);
        for f in frames {
            b.extend_from_slice(&f[0].to_le_bytes());
            b.extend_from_slice(&f[1].to_le_bytes());
        }
        b
    }

    fn read_stereo(bytes: &[u8]) -> Vec<[f32; 2]> {
        bytes
            .chunks_exact(8)
            .map(|c| {
                [
                    f32::from_le_bytes([c[0], c[1], c[2], c[3]]),
                    f32::from_le_bytes([c[4], c[5], c[6], c[7]]),
                ]
            })
            .collect()
    }

    #[test]
    fn mixes_loopback_and_mic_with_soft_clip() {
        let mut mixer = PcmMixer::new();
        let game = vec![[0.6, 0.2]; 2048];
        let mic = vec![[0.5, 0.5]; 2048];
        mixer.push_pcm(MixSource::Loopback, MIX_FORMAT, &f32_bytes(&game), 2048, 0);
        mixer.push_pcm(MixSource::Microphone, MIX_FORMAT, &f32_bytes(&mic), 2048, 0);

        let blocks = mixer.emit_ready(5_000_000, false);
        // 500 ms - 100 ms delay = 400 ms = 19,200 frames -> 18 full 1024-frame blocks.
        assert_eq!(blocks.len(), 18);
        let first = read_stereo(&blocks[0].1);
        assert_eq!(first.len(), 1024);
        // L: 0.6 + 0.5 = 1.1 -> soft-clipped cleanly between 0.9 and 1.0.
        assert!(first[0][0] > 0.9 && first[0][0] < 1.0, "L={}", first[0][0]);
        // R: 0.2 + 0.5 = 0.7 -> exact sum.
        assert!((first[0][1] - 0.7).abs() < 1e-6, "R={}", first[0][1]);
        // Trailing blocks past the pushed audio are zero-filled silence.
        let trailing = read_stereo(&blocks[2].1);
        assert_eq!(trailing[0], [0.0, 0.0]);
    }

    #[test]
    fn keeps_mic_flowing_when_loopback_is_silent() {
        let mut mixer = PcmMixer::new();
        let mic = vec![[0.25, 0.25]; 1024];
        mixer.push_pcm(MixSource::Microphone, MIX_FORMAT, &f32_bytes(&mic), 1024, 0);
        // Loopback arrives 1024 frames later.
        let game = vec![[0.4, -0.4]; 1024];
        mixer.push_pcm(
            MixSource::Loopback,
            MIX_FORMAT,
            &f32_bytes(&game),
            1024,
            frame_to_pts_100ns(1024),
        );

        let blocks = mixer.emit_ready(0, true);
        assert_eq!(blocks.len(), 2);
        let b0 = read_stereo(&blocks[0].1);
        let b1 = read_stereo(&blocks[1].1);
        assert!((b0[0][0] - 0.25).abs() < 1e-6);
        assert!((b0[0][1] - 0.25).abs() < 1e-6);
        assert!((b1[0][0] - 0.4).abs() < 1e-6);
        assert!((b1[0][1] + 0.4).abs() < 1e-6);
    }

    #[test]
    fn converts_mono_i16_44100_to_stereo_f32_48k() {
        let fmt = PcmFormat {
            sample_rate: 44_100,
            channels: 1,
            kind: PcmKind::I16,
        };
        let mut pcm = Vec::new();
        for _ in 0..441 {
            pcm.extend_from_slice(&16_384i16.to_le_bytes()); // +0.5
        }
        let out = to_stereo_f32_48k(fmt, &pcm, 441);
        assert_eq!(out.len(), 480);
        assert!((out[0][0] - 0.5).abs() < 1e-4);
        assert_eq!(out[0][0], out[0][1]);
    }

    #[test]
    fn snaps_small_qpc_jitter_without_gaps() {
        let mut mixer = PcmMixer::new();
        let a = vec![[0.2, 0.2]; 512];
        let b = vec![[0.3, 0.3]; 512];
        mixer.push_pcm(MixSource::Microphone, MIX_FORMAT, &f32_bytes(&a), 512, 0);
        // 5 frames late (< 48-frame snap threshold): should snap cleanly to frame 512.
        mixer.push_pcm(
            MixSource::Microphone,
            MIX_FORMAT,
            &f32_bytes(&b),
            512,
            frame_to_pts_100ns(517),
        );
        let blocks = mixer.emit_ready(0, true);
        let out = read_stereo(&blocks[0].1);
        assert_eq!(out.len(), 1024);
        assert!((out[511][0] - 0.2).abs() < 1e-6);
        assert!((out[512][0] - 0.3).abs() < 1e-6);
    }
}
