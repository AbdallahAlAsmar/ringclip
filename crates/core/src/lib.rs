//! Shared types for the ringclip workspace: high-resolution clock helpers,
//! user configuration, hotkey parsing, H.264/HEVC NAL unit helpers and the
//! compressed-sample ring buffer.

pub mod autostart;
pub mod clock;
pub mod config;
pub mod hotkey;
pub mod nalu;
pub mod pcm;
pub mod privilege;
pub mod ring;

pub use clock::{PrecisionTimer, QpcClock, UNITS_PER_SEC};
pub use config::{AudioMode, Config, MicMode, VideoCodec};
pub use hotkey::{Hotkey, parse_hotkey};
pub use pcm::{PcmFormat, PcmKind};
pub use privilege::{is_process_higher_integrity, is_self_elevated};
pub use ring::{AUDIO_TRACKS, ClipSnapshot, EncodedSample, RingBuffer, SampleRef};
