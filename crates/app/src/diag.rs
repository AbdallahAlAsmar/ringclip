//! Command-line diagnostics: `--diagnose` and `--selftest`.

use crate::engine;
use ringclip_audio::{AudioCapture, AudioSource};
use ringclip_capture::DesktopCapture;
use ringclip_core::config::{default_output_dir, default_config_path};
use ringclip_core::{Config, VideoCodec};
use ringclip_encoder::{Nv12Converter, VideoEncoderConfig, HardwareVideoEncoder, probe_hardware_encoders};
use std::path::Path;

/// `--diagnose [out.txt]`: writes an environment report and returns 0 when a
/// hardware H.264 encoder exists, 2 otherwise.
pub fn run_diagnose(out: Option<&str>) -> i32 {
    let mut lines: Vec<String> = Vec::new();
    lines.push(format!("ringclip {}", env!("CARGO_PKG_VERSION")));
    lines.push("== Media Foundation hardware encoders ==".into());
    let h264 = probe_hardware_encoders(VideoCodec::H264);
    let hevc = probe_hardware_encoders(VideoCodec::Hevc);
    lines.push(format!("H.264 hardware MFTs: {}", if h264.is_empty() { "NONE".into() } else { h264.join(", ") }));
    lines.push(format!("HEVC hardware MFTs: {}", if hevc.is_empty() { "NONE".into() } else { hevc.join(", ") }));

    lines.push("== Hardware encoder per GPU adapter ==".into());
    for line in ringclip_encoder::probe_encoders_per_adapter(VideoCodec::H264) {
        lines.push(line);
    }

    lines.push("== Desktop duplication + encoder probe ==".into());
    match DesktopCapture::new() {
        Ok(capture) => {
            let (sw, sh) = capture.surface_size();
            let (vw, vh) = capture.video_size();
            lines.push(format!(
                "adapter: {} (LUID {:#x}), output: {}, surface {}x{}, rotation {} deg, video {}x{}",
                capture.adapter_name(),
                capture.adapter_luid(),
                capture.output_name(),
                sw,
                sh,
                capture.rotation_degrees(),
                vw,
                vh
            ));
            let cfg = Config::default();
            let bitrate_kbps = cfg.bitrate_for(vw, vh);
            let enc_cfg = VideoEncoderConfig {
                codec: VideoCodec::H264,
                width: vw,
                height: vh,
                fps: 60,
                bitrate_bps: bitrate_kbps.saturating_mul(1000),
                gop_frames: 120,
            };
            match HardwareVideoEncoder::open(&capture.device(), capture.adapter_luid(), enc_cfg) {
                Ok(enc) => lines.push(format!(
                    "hardware encoder OK: {} ({}x{} @60, {} kbit/s)",
                    enc.name(),
                    vw,
                    vh,
                    bitrate_kbps
                )),
                Err(e) => lines.push(format!("hardware encoder FAILED: {e}")),
            }
            match Nv12Converter::new(
                &capture.device(),
                &capture.context(),
                sw,
                sh,
                vw,
                vh,
                60,
                capture.rotation_degrees(),
            ) {
                Ok(_) => lines.push("GPU color converter OK (BGRA -> NV12 via D3D11 video processor)".into()),
                Err(e) => lines.push(format!("GPU color converter FAILED: {e}")),
            }
        }
        Err(e) => lines.push(format!("desktop capture FAILED: {e}")),
    }

    lines.push("== Audio endpoints ==".into());
    for (label, source) in [("loopback (system audio)", AudioSource::Loopback), ("microphone", AudioSource::Microphone)] {
        match AudioCapture::open(source) {
            Ok(cap) => {
                let f = cap.format();
                lines.push(format!(
                    "{label}: OK, {} Hz, {} ch, {:?}, endpoint {}",
                    f.sample_rate, f.channels, f.kind, cap.device_id()
                ));
            }
            Err(e) => lines.push(format!("{label}: FAILED: {e}")),
        }
    }

    lines.push("== Paths ==".into());
    lines.push(format!("config file: {}", default_config_path().display()));
    lines.push(format!("default output folder: {}", default_output_dir()));
    let target = out.unwrap_or("ringclip-diagnose.txt");
    let text = format!("{}\r\n", lines.join("\r\n"));
    if let Err(e) = std::fs::write(target, &text) {
        tracing::error!("cannot write {target}: {e}");
    }
    if h264.is_empty() { 2 } else { 0 }
}

/// `--selftest <seconds> <out.mp4> [stats.txt]`: captures the desktop for a
/// few seconds, buffers it, saves one MP4 and writes a benchmark report.
pub fn run_selftest(seconds: f64, out_mp4: &str, stats: Option<&str>) -> i32 {
    let lines = engine::run_selftest(seconds.max(0.5).min(600.0), Path::new(out_mp4));
    let ok = lines.iter().any(|l| l.starts_with("saved:"));
    let text = format!("{}\r\n", lines.join("\r\n"));
    let stats_path = stats.map(str::to_string).unwrap_or_else(|| format!("{out_mp4}.txt"));
    let _ = std::fs::write(&stats_path, &text);
    for line in &lines {
        tracing::info!(target: "selftest", "{line}");
    }
    if ok { 0 } else { 1 }
}

/// Help text written next to the executable's working directory.
pub fn run_help(out: Option<&str>) -> i32 {
    let text = concat!(
        "ringclip - game clipping with a replay buffer in RAM\r\n",
        "\r\n",
        "Usage:\r\n",
        "  ringclip                         start in the system tray\r\n",
        "  ringclip --diagnose [file]       write encoder/capture/audio diagnostics\r\n",
        "  ringclip --selftest <secs> <out.mp4> [stats.txt]\r\n",
        "                                   capture, buffer and save a test clip\r\n",
        "  ringclip --help [file]           write this help\r\n",
        "\r\n",
        "Hotkey: Alt+X (configurable in the tray Settings window) saves the replay buffer.\r\n",
    );
    let target = out.unwrap_or("ringclip-help.txt");
    let _ = std::fs::write(target, text);
    0
}
