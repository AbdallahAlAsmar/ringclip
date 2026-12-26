//! Replay ring buffer: compressed access units only (never raw frames).
//!
//! The video is kept as GOPs (groups of pictures, each starting at a key
//! frame) so the oldest GOP can be evicted without ever leaving a clip that
//! starts with a non-decodable frame. Audio tracks are kept by time and
//! trimmed to the same window.
//!
//! Eviction policy for video: evict the oldest GOP while the remaining video
//! still spans at least the configured duration. So the buffered clip is
//! always at least as long as configured, and at most one GOP longer.
//! A hard byte cap evicts more GOPs if the encoder produces more data than
//! expected, which keeps RAM inside the budget.

use crate::clock::UNITS_PER_SEC;
use std::collections::VecDeque;
use std::sync::Arc;

/// Number of audio tracks: 0 = system/game loopback, 1 = microphone.
pub const AUDIO_TRACKS: usize = 2;

/// Track index for the system/game loopback audio.
pub const TRACK_LOOPBACK: usize = 0;
/// Track index for the optional microphone audio.
pub const TRACK_MIC: usize = 1;

/// One compressed access unit (video frame or AAC frame).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedSample {
    /// Compressed bytes (H.264/HEVC Annex-B or length-prefixed AU, or one AAC frame).
    pub data: Vec<u8>,
    /// Presentation time in 100 ns units relative to the session epoch.
    pub pts_100ns: i64,
    /// Nominal duration in 100 ns units.
    pub duration_100ns: i64,
    /// True for a video key frame (IDR / IRAP).
    pub keyframe: bool,
}

impl EncodedSample {
    /// Creates a sample.
    pub fn new(data: impl Into<Vec<u8>>, pts_100ns: i64, duration_100ns: i64, keyframe: bool) -> Self {
        Self {
            data: data.into(),
            pts_100ns,
            duration_100ns,
            keyframe,
        }
    }

    /// End timestamp (pts + duration).
    pub fn end_100ns(&self) -> i64 {
        self.pts_100ns.saturating_add(self.duration_100ns.max(0))
    }

    /// Compressed size in bytes.
    pub fn byte_len(&self) -> usize {
        self.data.len()
    }
}

/// Shared, immutable sample handle used by the ring buffer and the muxer.
pub type SampleRef = Arc<EncodedSample>;

struct Gop {
    /// PTS of the first (key) frame.
    start_pts: i64,
    /// End timestamp of the newest frame.
    end_pts: i64,
    samples: Vec<SampleRef>,
    bytes: usize,
}

/// A consistent copy of the replay buffer at one instant.
///
/// Samples are `Arc` handles, so taking a snapshot does not copy any
/// compressed data and the capture threads can keep running.
#[derive(Debug, Clone)]
pub struct ClipSnapshot {
    /// PTS of the first video frame (always a key frame).
    pub start_pts_100ns: i64,
    /// Video access units in decode order, starting at a key frame.
    pub video: Vec<SampleRef>,
    /// Audio access units per track (`TRACK_LOOPBACK`, `TRACK_MIC`).
    pub audio: [Vec<SampleRef>; AUDIO_TRACKS],
}

impl ClipSnapshot {
    /// PTS of the end of the last video sample.
    pub fn end_pts_100ns(&self) -> i64 {
        self.video.last().map(|s| s.end_100ns()).unwrap_or(self.start_pts_100ns)
    }

    /// Clip length in 100 ns units.
    pub fn duration_100ns(&self) -> i64 {
        (self.end_pts_100ns() - self.start_pts_100ns).max(0)
    }

    /// Clip length in tenths of a second, for log messages.
    pub fn duration_secs(&self) -> f64 {
        self.duration_100ns() as f64 / UNITS_PER_SEC as f64
    }

    /// Compressed payload bytes of all tracks.
    pub fn total_bytes(&self) -> usize {
        self.video.iter().map(|s| s.byte_len()).sum::<usize>()
            + self.audio.iter().flatten().map(|s| s.byte_len()).sum::<usize>()
    }
}

/// Compressed-sample replay ring buffer.
pub struct RingBuffer {
    duration_100ns: i64,
    max_bytes: usize,
    gops: VecDeque<Gop>,
    audio: [VecDeque<SampleRef>; AUDIO_TRACKS],
    video_bytes: usize,
    audio_bytes: [usize; AUDIO_TRACKS],
    last_gop_len: usize,
    dropped_leading: u64,
    evicted_gops: u64,
}

impl RingBuffer {
    /// Smallest allowed ring capacity (about 8 seconds at 1080p60).
    pub fn minimum_capacity() -> usize {
        32 * 1024 * 1024
    }

    /// Creates an empty buffer holding at least `duration_100ns` and at most
    /// `max_bytes` of compressed video.
    pub fn new(duration_100ns: i64, max_bytes: usize) -> Self {
        Self {
            duration_100ns: duration_100ns.max(1),
            max_bytes: max_bytes.max(1),
            gops: VecDeque::new(),
            audio: [VecDeque::new(), VecDeque::new()],
            video_bytes: 0,
            audio_bytes: [0; AUDIO_TRACKS],
            last_gop_len: 8,
            dropped_leading: 0,
            evicted_gops: 0,
        }
    }

    /// Drops all buffered video and audio samples.
    pub fn clear(&mut self) {
        self.gops.clear();
        self.gops.shrink_to_fit();
        self.audio[0].clear();
        self.audio[0].shrink_to_fit();
        self.audio[1].clear();
        self.audio[1].shrink_to_fit();
        self.video_bytes = 0;
        self.audio_bytes = [0; AUDIO_TRACKS];
    }

    /// Changes the target duration (applied live when the user saves settings).
    pub fn set_duration(&mut self, duration_100ns: i64) {
        self.duration_100ns = duration_100ns.max(1);
        self.trim();
    }

    /// Target duration in 100 ns units.
    pub fn duration_100ns(&self) -> i64 {
        self.duration_100ns
    }

    /// Hard byte cap for compressed video.
    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Total compressed bytes currently held (video + audio).
    pub fn total_bytes(&self) -> usize {
        self.video_bytes + self.audio_bytes.iter().sum::<usize>()
    }

    /// Compressed video bytes currently held.
    pub fn video_bytes(&self) -> usize {
        self.video_bytes
    }

    /// Compressed bytes of one audio track.
    pub fn audio_bytes(&self, track: usize) -> usize {
        self.audio_bytes.get(track).copied().unwrap_or(0)
    }

    /// Number of video samples currently held.
    pub fn video_samples(&self) -> usize {
        self.gops.iter().map(|g| g.samples.len()).sum()
    }

    /// Number of audio samples currently held on a track.
    pub fn audio_samples(&self, track: usize) -> usize {
        self.audio.get(track).map(|q| q.len()).unwrap_or(0)
    }

    /// Number of GOPs (key-frame-aligned groups) currently held.
    pub fn gop_count(&self) -> usize {
        self.gops.len()
    }

    /// PTS of the oldest retained key frame.
    pub fn oldest_video_pts(&self) -> Option<i64> {
        self.gops.front().map(|g| g.start_pts)
    }

    /// PTS of the newest video frame end.
    pub fn newest_video_end(&self) -> Option<i64> {
        self.gops.back().map(|g| g.end_pts)
    }

    /// Video samples dropped because no key frame was available yet.
    pub fn dropped_leading_samples(&self) -> u64 {
        self.dropped_leading
    }

    /// GOPs evicted so far (duration or memory pressure).
    pub fn evicted_gops(&self) -> u64 {
        self.evicted_gops
    }

    /// True when there is no decodable video in the buffer.
    pub fn is_empty(&self) -> bool {
        self.gops.is_empty()
    }

    /// Adds one video access unit.
    ///
    /// Non-key frames that arrive before the first key frame are dropped
    /// (they cannot start a clip). A key frame always starts a new GOP.
    /// Returns `true` if the sample was stored.
    pub fn push_video(&mut self, sample: EncodedSample) -> bool {
        if sample.data.is_empty() {
            return false;
        }
        let sample = Arc::new(sample);
        if sample.keyframe {
            if let Some(prev) = self.gops.back() {
                self.last_gop_len = prev.samples.len().max(8);
            }
            let start_pts = sample.pts_100ns;
            let end_pts = sample.end_100ns();
            let bytes = sample.byte_len();
            let mut samples = Vec::with_capacity(self.last_gop_len);
            samples.push(sample);
            self.gops.push_back(Gop {
                start_pts,
                end_pts,
                samples,
                bytes,
            });
            self.video_bytes += bytes;
        } else {
            let Some(gop) = self.gops.back_mut() else {
                self.dropped_leading = self.dropped_leading.saturating_add(1);
                return false;
            };
            // Ignore out-of-order (older) frames inside the newest GOP.
            if sample.pts_100ns < gop.start_pts {
                return false;
            }
            gop.end_pts = gop.end_pts.max(sample.end_100ns());
            let bytes = sample.byte_len();
            gop.bytes += bytes;
            gop.samples.push(sample);
            self.video_bytes += bytes;
        }
        self.trim();
        true
    }

    /// Adds one compressed audio sample on `track` (0 = loopback, 1 = mic).
    pub fn push_audio(&mut self, track: usize, sample: EncodedSample) {
        if track >= AUDIO_TRACKS || sample.data.is_empty() {
            return;
        }
        let sample = Arc::new(sample);
        self.audio_bytes[track] += sample.byte_len();
        self.audio[track].push_back(sample);
        self.trim_audio();
    }

    /// Evicts old video GOPs and audio outside the window.
    pub fn trim(&mut self) {
        let mut evicted = false;
        // 1. Duration: evict the oldest GOP while the remainder still spans
        //    at least the configured duration.
        while self.gops.len() > 1 {
            let last_end = self.gops.back().map(|g| g.end_pts).unwrap_or(0);
            let next_start = self.gops[1].start_pts;
            if last_end.saturating_sub(next_start) >= self.duration_100ns {
                self.pop_oldest_gop();
                evicted = true;
            } else {
                break;
            }
        }
        // 2. Memory cap: evict more GOPs if needed, but always keep the newest.
        while self.video_bytes + self.audio_bytes.iter().sum::<usize>() > self.max_bytes
            && self.gops.len() > 1
        {
            self.pop_oldest_gop();
            evicted = true;
        }
        if evicted || self.gops.is_empty() {
            self.trim_audio();
        }
    }

    fn pop_oldest_gop(&mut self) {
        if let Some(gop) = self.gops.pop_front() {
            self.video_bytes = self.video_bytes.saturating_sub(gop.bytes);
            self.evicted_gops = self.evicted_gops.saturating_add(1);
        }
    }

    fn trim_audio(&mut self) {
        let cutoff = match self.gops.front() {
            // Audio that ends before the oldest kept key frame is useless.
            Some(gop) => gop.start_pts,
            // No video yet: bound the audio pre-roll by the buffer duration.
            None => self
                .audio
                .iter()
                .filter_map(|q| q.back().map(|s| s.end_100ns()))
                .max()
                .unwrap_or(0)
                .saturating_sub(self.duration_100ns),
        };
        for track in 0..AUDIO_TRACKS {
            while let Some(front) = self.audio[track].front() {
                if front.end_100ns() <= cutoff {
                    let bytes = front.byte_len();
                    self.audio[track].pop_front();
                    self.audio_bytes[track] = self.audio_bytes[track].saturating_sub(bytes);
                } else {
                    break;
                }
            }
        }
    }

    /// Returns a consistent snapshot for muxing, or `None` when no decodable
    /// video (first GOP with key frame) is buffered.
    pub fn snapshot(&self) -> Option<ClipSnapshot> {
        let first = self.gops.front()?;
        let start = first.start_pts;
        let end = self.gops.back().map(|g| g.end_pts).unwrap_or(start);
        let video_len: usize = self.gops.iter().map(|g| g.samples.len()).sum();
        let mut video = Vec::with_capacity(video_len);
        for gop in &self.gops {
            video.extend(gop.samples.iter().cloned());
        }
        let audio = std::array::from_fn(|track| {
            let q = &self.audio[track];
            // Audio queues are time-ordered; binary-search the [start, end) window.
            let lo = q.partition_point(|s| s.end_100ns() <= start);
            let hi = q.partition_point(|s| s.pts_100ns < end);
            if lo >= hi {
                return Vec::new();
            }
            let mut out = Vec::with_capacity(hi - lo);
            out.extend(q.range(lo..hi).cloned());
            out
        });
        Some(ClipSnapshot {
            start_pts_100ns: start,
            video,
            audio,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video_frame(i: i64, key: bool) -> EncodedSample {
        // 60 fps: frame duration 166667 (100 ns units).
        EncodedSample::new(vec![i as u8; 100], i * 166_667, 166_667, key)
    }

    fn one_second_gop(second: i64) -> Vec<EncodedSample> {
        (0..60)
            .map(|f| {
                let i = second * 60 + f;
                video_frame(i, f == 0)
            })
            .collect()
    }

    fn push_gops_from(ring: &mut RingBuffer, first_second: i64, count: i64) {
        for sec in first_second..first_second + count {
            for frame in one_second_gop(sec) {
                ring.push_video(frame);
            }
        }
    }

    fn push_gops(ring: &mut RingBuffer, count: i64) {
        push_gops_from(ring, 0, count);
    }

    #[test]
    fn drops_frames_before_the_first_key_frame() {
        let mut ring = RingBuffer::new(UNITS_PER_SEC * 30, 64 << 20);
        assert!(!ring.push_video(video_frame(0, false)));
        assert!(!ring.push_video(video_frame(1, false)));
        assert_eq!(ring.dropped_leading_samples(), 2);
        assert!(ring.is_empty());
        assert!(ring.snapshot().is_none());
        assert!(ring.push_video(video_frame(2, true)));
        let snap = ring.snapshot().unwrap();
        assert_eq!(snap.video.len(), 1);
        assert!(snap.video[0].keyframe);
        assert_eq!(snap.start_pts_100ns, 2 * 166_667);
    }

    #[test]
    fn keeps_at_least_the_configured_duration_and_evicts_whole_gops() {
        let mut ring = RingBuffer::new(UNITS_PER_SEC * 30, 64 << 20);
        push_gops(&mut ring, 40);
        // 30 s window with 1 s GOPs: exactly 30 GOPs remain, clip starts at 10 s.
        assert_eq!(ring.gop_count(), 30);
        // Frame 600 is the first key frame of GOP 10: 600 * 166_667 (100 ns units).
        assert_eq!(ring.oldest_video_pts(), Some(600 * 166_667));
        let snap = ring.snapshot().unwrap();
        assert_eq!(snap.video.len(), 30 * 60);
        assert!(snap.video[0].keyframe);
        assert_eq!(snap.video[0].pts_100ns, 600 * 166_667);
        assert!(snap.duration_secs() >= 29.99, "duration={}", snap.duration_secs());
        assert!(snap.duration_secs() <= 30.01, "duration={}", snap.duration_secs());
        assert_eq!(ring.evicted_gops(), 10);
        // Every retained GOP starts with a key frame.
        let mut keys = 0;
        for s in &snap.video {
            if s.keyframe {
                keys += 1;
            }
        }
        assert_eq!(keys, 30);
    }

    #[test]
    fn duration_change_trims_immediately() {
        let mut ring = RingBuffer::new(UNITS_PER_SEC * 60, 64 << 20);
        push_gops(&mut ring, 60);
        assert_eq!(ring.gop_count(), 60);
        ring.set_duration(UNITS_PER_SEC * 30);
        assert_eq!(ring.gop_count(), 30);
        let snap = ring.snapshot().unwrap();
        assert_eq!(snap.video[0].pts_100ns, 1800 * 166_667);
    }

    #[test]
    fn memory_cap_evicts_more_gops_but_keeps_the_newest() {
        // 10 GOPs, each 60 * 1024 bytes = 61440 bytes; cap fits 3 GOPs.
        let mut ring = RingBuffer::new(UNITS_PER_SEC * 120, 3 * 61_440);
        for sec in 0..10i64 {
            for f in 0..60 {
                let i = sec * 60 + f;
                ring.push_video(EncodedSample::new(vec![0u8; 1024], i * 166_667, 166_667, f == 0));
            }
        }
        assert_eq!(ring.gop_count(), 3);
        assert!(ring.total_bytes() <= 3 * 61_440);
        let snap = ring.snapshot().unwrap();
        assert_eq!(snap.video.len(), 180);
        assert_eq!(snap.video[0].pts_100ns, 7 * 60 * 166_667);
    }

    #[test]
    fn audio_is_trimmed_to_the_video_window() {
        let mut ring = RingBuffer::new(UNITS_PER_SEC * 30, 64 << 20);
        // AAC frames: 1024 samples at 48 kHz = 21.333 ms, 213_333 (100 ns).
        // Push 40 s of audio first (1875 frames), then 40 s of video.
        let frame_dur = 1024 * UNITS_PER_SEC / 48_000;
        for i in 0..1875i64 {
            ring.push_audio(TRACK_LOOPBACK, EncodedSample::new(vec![1u8; 400], i * frame_dur, frame_dur, true));
        }
        push_gops(&mut ring, 40);
        let start = ring.oldest_video_pts().unwrap();
        let snap = ring.snapshot().unwrap();
        assert!(!snap.audio[TRACK_LOOPBACK].is_empty());
        for s in &snap.audio[TRACK_LOOPBACK] {
            assert!(s.end_100ns() > start, "audio frame before clip kept: {:?} < {start}", s.pts_100ns);
        }
        assert!(snap.audio[TRACK_MIC].is_empty());
        // About 30 s of AAC frames remain (1406.25 frames), not all 40 s.
        let kept = ring.audio_samples(TRACK_LOOPBACK);
        assert!((1400..=1408).contains(&kept), "kept {kept} audio frames");
        assert_eq!(ring.audio_bytes(TRACK_LOOPBACK), kept * 400);
    }

    #[test]
    fn snapshot_is_stable_while_the_ring_keeps_mutating() {
        let mut ring = RingBuffer::new(UNITS_PER_SEC * 30, 64 << 20);
        push_gops(&mut ring, 20);
        let snap = ring.snapshot().unwrap();
        let first_pts = snap.video[0].pts_100ns;
        let count = snap.video.len();
        push_gops_from(&mut ring, 20, 30);
        // The old snapshot still has its own Arc handles and samples.
        assert_eq!(snap.video.len(), count);
        assert_eq!(snap.video[0].pts_100ns, first_pts);
        assert!(ring.oldest_video_pts().unwrap() > first_pts);
    }

    #[test]
    fn empty_and_tiny_samples_are_ignored() {
        let mut ring = RingBuffer::new(UNITS_PER_SEC * 30, 64 << 20);
        assert!(!ring.push_video(EncodedSample::new(Vec::new(), 0, 0, true)));
        ring.push_audio(TRACK_LOOPBACK, EncodedSample::new(Vec::new(), 0, 100, false));
        ring.push_audio(99, EncodedSample::new(vec![1], 0, 100, false));
        assert_eq!(ring.total_bytes(), 0);
        assert_eq!(ring.audio_samples(TRACK_LOOPBACK), 0);
    }
}
