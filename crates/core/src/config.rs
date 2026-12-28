//! Persistent application configuration (`%APPDATA%\ringclip\config.json`).

use crate::hotkey::parse_hotkey;
use crate::ring::RingBuffer;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Replay buffer durations offered in the settings window (seconds).
pub const BUFFER_CHOICES: [u32; 6] = [30, 60, 90, 120, 180, 300];

/// Largest accepted replay ring memory cap in MiB.
pub const MAX_MEMORY_CAP_MB: u32 = 1024;

/// Smallest ring memory cap (MiB) that can hold `buffer_secs` at the
/// 1080p60 automatic bitrate plus audio, with some headroom for GOP
/// alignment and bitrate overshoot.
pub fn minimum_memory_cap_mb(buffer_secs: u32) -> u32 {
    // About 12 Mbit/s video + 256 kbit/s audio = 1.532 MB/s; 20% headroom.
    let bytes = buffer_secs as u64 * 1_532_000 * 12 / 10;
    (bytes.div_ceil(1024 * 1024) as u32).max(64)
}

/// Hardware video codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    /// H.264 (AVC), the default and most widely supported choice.
    H264,
    /// H.265 (HEVC).
    Hevc,
}

impl VideoCodec {
    /// File/UI label.
    pub fn label(self) -> &'static str {
        match self {
            VideoCodec::H264 => "H.264",
            VideoCodec::Hevc => "HEVC",
        }
    }

    /// True for HEVC.
    pub fn is_hevc(self) -> bool {
        matches!(self, VideoCodec::Hevc)
    }
}

/// Which system audio is recorded on the loopback track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioMode {
    /// Record the whole system output mix (all apps).
    #[default]
    All,
    /// Record only the foreground game process and its child processes.
    GameOnly,
    /// Record the whole mix, but leave out the apps in `audio_exclude`.
    Exclude,
}

impl AudioMode {
    /// UI label.
    pub fn label(self) -> &'static str {
        match self {
            AudioMode::All => "All system audio",
            AudioMode::GameOnly => "Game only",
            AudioMode::Exclude => "All except listed apps",
        }
    }
}

/// How microphone audio is saved into clips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MicMode {
    /// Mix microphone and system audio into one playable track.
    #[default]
    Mix,
    /// Save microphone on its own separate audio track (for video editors).
    Separate,
}

impl MicMode {
    /// UI label.
    pub fn label(self) -> &'static str {
        match self {
            MicMode::Mix => "Mix with system audio",
            MicMode::Separate => "Separate audio track",
        }
    }
}

/// User-editable settings. All fields have defaults so older config files
/// keep loading after upgrades (`#[serde(default)]`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Global hotkey text, for example `Alt+X`.
    pub hotkey: String,
    /// Hotkey that starts and stops a manual screen recording, for example `Alt+R`.
    pub record_hotkey: String,
    /// Hotkey that opens the in-game clip menu, for example `Alt+Z`.
    pub menu_hotkey: String,
    /// Replay buffer length in seconds: 30, 60, 90, 120, 180 or 300.
    pub buffer_secs: u32,
    /// Output folder for clips. Empty means the user's Videos folder.
    pub output_dir: String,
    /// Process names that are always captured when in the foreground.
    pub allowlist: Vec<String>,
    /// Process names that are never captured.
    pub blocklist: Vec<String>,
    /// Preferred hardware video codec.
    pub codec: VideoCodec,
    /// Capture frame rate: 30 or 60.
    pub fps: u32,
    /// Video bitrate in kbit/s; 0 selects an automatic value.
    pub bitrate_kbps: u32,
    /// Capture system/game audio through WASAPI loopback.
    pub loopback_audio: bool,
    /// Which apps' sound is recorded on the system audio track.
    pub audio_mode: AudioMode,
    /// Process names left out of system audio in `AudioMode::Exclude`
    /// (for example `spotify.exe`). The first running match is used.
    pub audio_exclude: Vec<String>,
    /// Capture the microphone when recording.
    pub microphone: bool,
    /// How microphone audio is saved (`mix` or `separate`).
    pub mic_mode: MicMode,
    /// Microphone endpoint id (WASAPI device id). Empty means the default microphone.
    pub microphone_device: String,
    /// Hard memory cap for the replay buffer in MiB (64..=400).
    pub memory_cap_mb: u32,
    /// Automatically start and stop the buffer from the game detector.
    pub auto_detect_games: bool,
    /// Capture the whole desktop at all times, even when no game is running.
    pub capture_desktop: bool,
    /// Save each game in its own subfolder under the output folder.
    pub subfolder_per_game: bool,
    /// Remembered Settings window bounds `[x, y, width, height]`.
    pub settings_bounds: Option<[i32; 4]>,
    /// GitHub repository for automatic updates, for example `owner/ringclip`.
    /// Empty uses the repository that built the app (set by the release
    /// workflow); when both are empty, updates are off.
    pub update_repo: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hotkey: "Alt+X".into(),
            record_hotkey: "Alt+R".into(),
            menu_hotkey: "Alt+Z".into(),
            buffer_secs: 60,
            output_dir: String::new(),
            allowlist: Vec::new(),
            blocklist: Vec::new(),
            codec: VideoCodec::H264,
            fps: 60,
            bitrate_kbps: 0,
            loopback_audio: true,
            audio_mode: AudioMode::All,
            audio_exclude: Vec::new(),
            microphone: false,
            mic_mode: MicMode::Mix,
            microphone_device: String::new(),
            memory_cap_mb: 384,
            auto_detect_games: true,
            capture_desktop: false,
            subfolder_per_game: true,
            settings_bounds: None,
            update_repo: String::new(),
        }
    }
}

impl Config {
    /// Clamps and repairs out-of-range values from hand-edited files or UI input.
    pub fn normalize(&mut self) {
        if !BUFFER_CHOICES.contains(&self.buffer_secs) {
            // Snap to the closest offered duration.
            self.buffer_secs = *BUFFER_CHOICES
                .iter()
                .min_by_key(|c| (**c as i64 - self.buffer_secs as i64).abs())
                .unwrap_or(&60);
        }
        if self.fps != 30 && self.fps != 60 {
            self.fps = 60;
        }
        if self.bitrate_kbps != 0 && !(500..=100_000).contains(&self.bitrate_kbps) {
            self.bitrate_kbps = 0;
        }
        self.memory_cap_mb = self
            .memory_cap_mb
            .clamp(64, MAX_MEMORY_CAP_MB)
            .max(minimum_memory_cap_mb(self.buffer_secs))
            .min(MAX_MEMORY_CAP_MB);
        self.hotkey = self.hotkey.trim().to_string();
        if parse_hotkey(&self.hotkey).is_none() {
            self.hotkey = "Alt+X".into();
        }
        self.record_hotkey = self.record_hotkey.trim().to_string();
        if parse_hotkey(&self.record_hotkey).is_none() {
            self.record_hotkey = "Alt+R".into();
        }
        self.menu_hotkey = self.menu_hotkey.trim().to_string();
        if parse_hotkey(&self.menu_hotkey).is_none() {
            self.menu_hotkey = "Alt+Z".into();
        }
        self.output_dir = self.output_dir.trim().to_string();
        self.microphone_device = self.microphone_device.trim().to_string();
        self.update_repo = self.update_repo.trim().to_string();
        if let Some([x, y, w, h]) = self.settings_bounds {
            if w < 540 || h < 600 || w > 4096 || h > 4096 {
                self.settings_bounds = None;
            } else {
                self.settings_bounds = Some([x, y, w, h]);
            }
        }
        self.allowlist = normalize_names(std::mem::take(&mut self.allowlist));
        self.blocklist = normalize_names(std::mem::take(&mut self.blocklist));
        self.audio_exclude = normalize_names(std::mem::take(&mut self.audio_exclude));
    }

    /// Buffer duration in 100 ns units.
    pub fn buffer_duration_100ns(&self) -> i64 {
        self.buffer_secs as i64 * 10_000_000
    }

    /// Replay ring memory cap in bytes.
    pub fn memory_cap_bytes(&self) -> usize {
        self.memory_cap_mb as usize * 1024 * 1024
    }

    /// Directory where clips are written.
    pub fn output_path(&self) -> PathBuf {
        if self.output_dir.is_empty() {
            PathBuf::from(default_output_dir())
        } else {
            PathBuf::from(&self.output_dir)
        }
    }

    /// Effective video bitrate for a frame size. `bitrate_kbps == 0` selects
    /// about 12 Mbit/s at 1080p60, scaled with pixel rate and clamped to
    /// 2000..=50000 kbit/s so the ring buffer stays inside the RAM budget.
    pub fn bitrate_for(&self, width: u32, height: u32) -> u32 {
        if self.bitrate_kbps != 0 {
            return self.bitrate_kbps;
        }
        let pixels = (width as f64) * (height as f64);
        let scale = (pixels / (1920.0 * 1080.0)) * (self.fps as f64 / 60.0);
        let kbps = (12_000.0 * scale).clamp(2_000.0, 50_000.0);
        // Round to the nearest 500 kbit/s.
        ((kbps / 500.0).round() as u32).max(1) * 500
    }

    /// Loads the config, falling back to defaults when the file is missing or
    /// unreadable. The result is always normalized.
    pub fn load(path: &Path) -> Self {
        let mut cfg = match std::fs::read_to_string(path) {
            Ok(text) => match serde_json::from_str::<Config>(&text) {
                Ok(cfg) => cfg,
                Err(err) => {
                    tracing::warn!(?path, %err, "config file is invalid; using defaults");
                    Config::default()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(err) => {
                tracing::warn!(?path, %err, "cannot read config; using defaults");
                Config::default()
            }
        };
        cfg.normalize();
        cfg
    }

    /// Saves the config atomically (temporary file + rename).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let mut clean = self.clone();
        clean.normalize();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(&clean)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, json)?;
        if let Err(err) = std::fs::rename(&tmp, path) {
            // Windows rename fails when the destination exists on some filesystems.
            let _ = std::fs::remove_file(path);
            std::fs::rename(&tmp, path).map_err(|_| err)?;
        }
        Ok(())
    }
}

fn normalize_names(names: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for name in names {
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() {
            continue;
        }
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// `%APPDATA%\ringclip\config.json` (falls back to the current directory).
pub fn default_config_path() -> PathBuf {
    match std::env::var_os("APPDATA") {
        Some(appdata) if !appdata.is_empty() => {
            PathBuf::from(appdata).join("ringclip").join("config.json")
        }
        _ => PathBuf::from("ringclip-config.json"),
    }
}

/// The user's Videos folder (known folder `FOLDERID_Videos`), with fallbacks.
pub fn default_output_dir() -> String {
    if let Some(path) = known_videos_folder() {
        return path;
    }
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        if !profile.is_empty() {
            return PathBuf::from(profile)
                .join("Videos")
                .to_string_lossy()
                .into_owned();
        }
    }
    ".".into()
}

fn known_videos_folder() -> Option<String> {
    static CACHED: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            use windows::Win32::System::Com::CoTaskMemFree;
            use windows::Win32::UI::Shell::{
                FOLDERID_Videos, KNOWN_FOLDER_FLAG, SHGetKnownFolderPath,
            };
            unsafe {
                let path =
                    SHGetKnownFolderPath(&FOLDERID_Videos, KNOWN_FOLDER_FLAG(0), None).ok()?;
                if path.is_null() {
                    return None;
                }
                let text = path.to_string().ok();
                CoTaskMemFree(Some(path.0 as *const _));
                text.filter(|s| !s.is_empty())
            }
        })
        .clone()
}

/// Maximum bytes the ring buffer may hold for this config.
pub fn ring_capacity(cfg: &Config) -> usize {
    cfg.memory_cap_bytes().max(RingBuffer::minimum_capacity())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_requirements() {
        let cfg = Config::default();
        assert_eq!(cfg.hotkey, "Alt+X");
        assert_eq!(cfg.menu_hotkey, "Alt+Z");
        assert!(BUFFER_CHOICES.contains(&cfg.buffer_secs));
        assert_eq!(cfg.append_ok(), ());
    }

    trait AppendOk {
        fn append_ok(&self);
    }
    impl AppendOk for Config {
        fn append_ok(&self) {
            assert!(self.loopback_audio);
            assert!(!self.microphone);
            assert_eq!(self.codec, VideoCodec::H264);
            assert!((self.memory_cap_mb as usize) < 500);
        }
    }

    #[test]
    fn normalize_repairs_bad_values() {
        let mut cfg = Config {
            hotkey: "bogus".into(),
            buffer_secs: 45,
            fps: 144,
            bitrate_kbps: 1,
            memory_cap_mb: 9000,
            allowlist: vec!["  Game.EXE ".into(), "game.exe".into(), "".into()],
            ..Config::default()
        };
        cfg.normalize();
        assert_eq!(cfg.hotkey, "Alt+X");
        assert_eq!(cfg.buffer_secs, 30); // 45 is closer to 30 than to 60
        assert_eq!(cfg.fps, 60);
        assert_eq!(cfg.bitrate_kbps, 0);
        assert_eq!(cfg.memory_cap_mb, MAX_MEMORY_CAP_MB);
        assert_eq!(cfg.allowlist, vec!["game.exe".to_string()]);
    }

    #[test]
    fn long_buffers_are_offered_and_get_enough_memory() {
        assert!(BUFFER_CHOICES.contains(&180));
        assert!(BUFFER_CHOICES.contains(&300));
        let mut cfg = Config {
            buffer_secs: 300,
            memory_cap_mb: 128,
            ..Config::default()
        };
        cfg.normalize();
        assert_eq!(cfg.buffer_secs, 300);
        assert!(cfg.memory_cap_mb >= 500, "cap={}", cfg.memory_cap_mb);
        assert!(cfg.memory_cap_mb >= minimum_memory_cap_mb(300));
        // A short buffer does not inflate the cap.
        let mut cfg = Config {
            buffer_secs: 30,
            memory_cap_mb: 128,
            ..Config::default()
        };
        cfg.normalize();
        assert_eq!(cfg.memory_cap_mb, 128);
        // Old configs load with desktop capture off.
        let cfg: Config = serde_json::from_str(r#"{"buffer_secs": 60}"#).unwrap();
        assert!(!cfg.capture_desktop);
    }

    #[test]
    fn auto_bitrate_scales_with_resolution_and_rate() {
        let mut cfg = Config::default();
        assert_eq!(cfg.bitrate_for(1920, 1080), 12_000);
        assert_eq!(cfg.bitrate_for(1280, 720), 5_500);
        assert_eq!(cfg.bitrate_for(3840, 2160), 48_000);
        assert_eq!(cfg.bitrate_for(7680, 4320), 50_000);
        cfg.fps = 30;
        assert_eq!(cfg.bitrate_for(1920, 1080), 6_000);
        cfg.bitrate_kbps = 7777;
        assert_eq!(cfg.bitrate_for(1920, 1080), 7777);
    }

    #[test]
    fn config_round_trips_through_json_and_disk() {
        let dir = std::env::temp_dir().join(format!("ringclip-config-test-{}", std::process::id()));
        let path = dir.join("config.json");
        let cfg = Config {
            buffer_secs: 120,
            output_dir: dir.to_string_lossy().into_owned(),
            allowlist: vec!["game.exe".into()],
            microphone: true,
            ..Config::default()
        };
        cfg.save(&path).expect("save");
        let loaded = Config::load(&path);
        assert_eq!(loaded, cfg);
        std::fs::remove_dir_all(&dir).ok();

        // Missing file yields defaults.
        let missing = Config::load(&dir.join("nope.json"));
        assert_eq!(missing, Config::default());
    }

    #[test]
    fn audio_mode_round_trips_and_old_configs_load_as_all() {
        let cfg: Config = serde_json::from_str(r#"{"buffer_secs": 60}"#).unwrap();
        assert_eq!(cfg.audio_mode, AudioMode::All);
        assert!(cfg.audio_exclude.is_empty());
        for mode in [AudioMode::All, AudioMode::GameOnly, AudioMode::Exclude] {
            let json = serde_json::to_string(&Config { audio_mode: mode, ..Config::default() }).unwrap();
            let back: Config = serde_json::from_str(&json).unwrap();
            assert_eq!(back.audio_mode, mode);
        }
        let mut cfg = Config {
            audio_exclude: vec!["  Spotify.EXE ".into(), "spotify.exe".into(), "".into()],
            ..Config::default()
        };
        cfg.normalize();
        assert_eq!(cfg.audio_exclude, vec!["spotify.exe".to_string()]);
    }

    #[test]
    fn mic_mode_round_trips_and_old_configs_default_to_mix() {
        let cfg: Config = serde_json::from_str(r#"{"buffer_secs": 60, "microphone": true}"#).unwrap();
        assert_eq!(cfg.mic_mode, MicMode::Mix);
        for mode in [MicMode::Mix, MicMode::Separate] {
            let json = serde_json::to_string(&Config { mic_mode: mode, ..Config::default() }).unwrap();
            let back: Config = serde_json::from_str(&json).unwrap();
            assert_eq!(back.mic_mode, mode);
        }
    }

    #[test]
    fn unknown_json_fields_are_ignored_and_missing_fields_default() {
        let cfg: Config = serde_json::from_str(r#"{"buffer_secs": 90, "future_flag": true}"#).unwrap();
        assert_eq!(cfg.buffer_secs, 90);
        assert_eq!(cfg.hotkey, "Alt+X");
    }
}
