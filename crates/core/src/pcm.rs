//! PCM sample format shared by the WASAPI capture and the AAC encoder.

/// Sample representation of a PCM stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PcmKind {
    /// 32-bit IEEE float (the usual WASAPI shared-mode mix format).
    F32,
    /// 16-bit signed integer.
    I16,
}

impl PcmKind {
    /// Bytes per sample of one channel.
    pub fn bytes_per_sample(self) -> usize {
        match self {
            PcmKind::F32 => 4,
            PcmKind::I16 => 2,
        }
    }

    /// Bits per sample, for Media Foundation audio media types.
    pub fn bits_per_sample(self) -> u32 {
        (self.bytes_per_sample() * 8) as u32
    }
}

/// Interleaved PCM layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmFormat {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Channel count (1 or 2).
    pub channels: u16,
    /// Sample representation.
    pub kind: PcmKind,
}

impl PcmFormat {
    /// Bytes per sample of one channel.
    pub fn bytes_per_sample(&self) -> usize {
        self.kind.bytes_per_sample()
    }

    /// Bytes for one interleaved frame (all channels).
    pub fn bytes_per_frame(&self) -> usize {
        self.bytes_per_sample() * self.channels as usize
    }

    /// Size in bytes of `frames` interleaved frames.
    pub fn bytes_for_frames(&self, frames: u32) -> usize {
        frames as usize * self.bytes_per_frame()
    }

    /// 100 ns duration of `frames` frames, rounded to nearest.
    pub fn frames_to_100ns(&self, frames: u64) -> i64 {
        if self.sample_rate == 0 {
            return 0;
        }
        let num = frames as i128 * 10_000_000i128;
        let den = self.sample_rate as i128;
        ((num + den / 2) / den) as i64
    }

    /// Number of frames that fit into `duration_100ns` (rounded down).
    pub fn duration_to_frames(&self, duration_100ns: i64) -> u64 {
        if duration_100ns <= 0 {
            return 0;
        }
        (duration_100ns as i128 * self.sample_rate as i128 / 10_000_000i128) as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_math() {
        let fmt = PcmFormat {
            sample_rate: 48_000,
            channels: 2,
            kind: PcmKind::F32,
        };
        assert_eq!(fmt.bytes_per_frame(), 8);
        assert_eq!(fmt.bytes_for_frames(1024), 8192);
        assert_eq!(fmt.frames_to_100ns(1024), 213_333);
        assert_eq!(fmt.frames_to_100ns(1024) * 3, 639_999);
        assert_eq!(fmt.duration_to_frames(10_000_000), 48_000);
        // 1024 frames at 48 kHz is 21.333 ms = 213_333 (100 ns units).
        assert_eq!(fmt.duration_to_frames(213_333), 1023);
        let i16fmt = PcmFormat {
            sample_rate: 44_100,
            channels: 1,
            kind: PcmKind::I16,
        };
        assert_eq!(i16fmt.bytes_per_frame(), 2);
        assert_eq!(PcmKind::I16.bits_per_sample(), 16);
    }
}
