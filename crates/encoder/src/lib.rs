//! Hardware video encoding (H.264 / HEVC through Media Foundation hardware
//! MFTs: NVENC, AMF, Quick Sync) and AAC audio encoding, plus the GPU color
//! converter (D3D11 video processor) that feeds NV12 textures straight to the
//! encoder without a CPU copy.
//!
//! There is deliberately no CPU video encoder in this crate: when no hardware
//! encoder MFT accepts the D3D11 device, opening fails with
//! [`EncodeError::NoHardwareEncoder`].

pub mod aac;
pub mod bridge;
pub mod converter;
mod mf;
pub mod video;

pub use aac::AacEncoder;
pub use bridge::{
    CrossAdapterBridge, SecondaryEncoder, open_secondary_encoder, probe_encoders_per_adapter,
};
pub use converter::Nv12Converter;
pub use ringclip_core::{PcmFormat, PcmKind, VideoCodec};
pub use video::{
    EncodedVideoFrame, HardwareVideoEncoder, VideoEncoderConfig, hardware_encoder_available,
    probe_hardware_encoders,
};

use std::fmt;

/// Errors from encoder setup and runtime.
#[derive(Debug, Clone)]
pub enum EncodeError {
    /// Media Foundation could not be started (mfplat missing, COM failure).
    MediaFoundation(String),
    /// No hardware encoder MFT is available for this codec/GPU. The caller
    /// must notify the user and must not fall back to CPU encoding.
    NoHardwareEncoder(String),
    /// A hardware encoder exists but rejected the configuration.
    Encoder(String),
    /// The GPU color converter is unavailable or failed.
    Converter(String),
    /// Invalid or unsupported encoder configuration.
    Unsupported(String),
    /// AAC audio encoder error.
    Audio(String),
}

impl fmt::Display for EncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodeError::MediaFoundation(m) => write!(f, "Media Foundation unavailable: {m}"),
            EncodeError::NoHardwareEncoder(m) => write!(f, "no hardware video encoder: {m}"),
            EncodeError::Encoder(m) => write!(f, "hardware encoder error: {m}"),
            EncodeError::Converter(m) => write!(f, "GPU converter error: {m}"),
            EncodeError::Unsupported(m) => write!(f, "unsupported encoder configuration: {m}"),
            EncodeError::Audio(m) => write!(f, "audio encoder error: {m}"),
        }
    }
}

impl std::error::Error for EncodeError {}
