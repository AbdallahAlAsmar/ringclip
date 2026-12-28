//! Replay engine: capture session, audio threads, ring buffer and MP4 flush.
//!
//! One engine thread owns the capture session. Detector events, hotkey
//! presses and config changes arrive as [`EngineCommand`]s on a channel. The
//! capture loop polls commands between frames, so a hotkey flush runs within
//! one frame interval; the actual muxing happens on a separate thread and
//! uses a cheap `Arc` snapshot of the ring buffer.

use ringclip_audio::{AudioCapture, AudioSource, MIX_FORMAT, MixSource, PcmChunk, PcmMixer};
use ringclip_capture::{CaptureError, DesktopCapture, Grab};
use ringclip_core::ring::{TRACK_LOOPBACK, TRACK_MIC};
use ringclip_core::{
    AUDIO_TRACKS, AudioMode, ClipSnapshot, Config, EncodedSample, MicMode, PcmFormat,
    PrecisionTimer, QpcClock, RingBuffer, VideoCodec, is_process_higher_integrity,
};
use ringclip_detector::{DetectorEvent, GameMatch, GameRules, normalize_exe};
use ringclip_encoder::{
    AacEncoder, CrossAdapterBridge, EncodeError, HardwareVideoEncoder, Nv12Converter,
    VideoEncoderConfig, open_secondary_encoder,
};
use ringclip_muxer::{AudioTrack, VideoTrack};
use ringclip_ui::{NoticeKind, Notifier};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

type TimePeriodFn = unsafe extern "system" fn(u32) -> u32;

/// Raises Windows timer resolution to 1 ms only while a capture session is
/// active so the idle tray app leaves the OS scheduler at its default tick.
struct HighResTimerGuard(TimePeriodFn);

impl HighResTimerGuard {
    fn acquire() -> Option<Self> {
        static FNS: OnceLock<Option<(TimePeriodFn, TimePeriodFn)>> = OnceLock::new();
        let (begin, end) = (*FNS.get_or_init(|| {
            use windows::Win32::System::LibraryLoader::{
                GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
            };
            use windows::core::{s, w};
            unsafe {
                let winmm =
                    LoadLibraryExW(w!("winmm.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
                let begin = GetProcAddress(winmm, s!("timeBeginPeriod"))?;
                let end = GetProcAddress(winmm, s!("timeEndPeriod"))?;
                Some((
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, TimePeriodFn>(begin),
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, TimePeriodFn>(end),
                ))
            }
        }))?;
        if unsafe { begin(1) } == 0 {
            Some(Self(end))
        } else {
            None
        }
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.0)(1);
        }
    }
}

/// Duration used while a manual recording runs: long enough that the ring
/// buffer keeps everything until the user stops the recording. The memory
/// cap still bounds RAM use.
const RECORDING_DURATION_100NS: i64 = 24 * 60 * 60 * 10_000_000;

/// Commands processed by the engine thread.
pub enum EngineCommand {
    /// Save the current replay buffer as an `.mp4` clip (hotkey / tray menu).
    Flush,
    /// Start or stop a manual screen recording (hotkey / tray menu).
    ToggleRecording,
    /// Settings were saved; apply them live where possible.
    UpdateConfig(Box<Config>),
    /// Event from the game detector.
    Detector(DetectorEvent),
    /// Stop the engine thread.
    Shutdown,
}

/// Starts the engine thread. `last_clip` receives the path of the most
/// recently saved clip (for the tray menu).
pub fn spawn(
    config: Config,
    rx: Receiver<EngineCommand>,
    notifier: Notifier,
    rules: Arc<RwLock<GameRules>>,
    last_clip: Arc<Mutex<Option<PathBuf>>>,
) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("ringclip-engine".into())
        .spawn(move || engine_main(config, rx, notifier, rules, last_clip))
        .expect("spawn engine thread")
}

// ---------------------------------------------------------------------------
// Capture session (video + audio + ring buffer)
// ---------------------------------------------------------------------------

/// Metadata of one audio track, published by its capture thread.
#[derive(Clone)]
pub struct AudioTrackMeta {
    /// PCM layout fed to the AAC encoder.
    pub format: PcmFormat,
    /// AudioSpecificConfig reported by the encoder (may be empty).
    pub asc: Vec<u8>,
    /// WASAPI endpoint id.
    pub device: String,
    /// Human-readable MP4 handler name.
    pub name: Option<&'static str>,
}

/// Audio track metadata for all tracks (index = track id).
#[derive(Clone, Default)]
pub struct AudioTrackMetas {
    /// Per-track metadata; `None` when the track is disabled or failed to open.
    pub tracks: [Option<AudioTrackMeta>; AUDIO_TRACKS],
}

/// Video track properties of a session.
#[derive(Clone, Copy, Debug)]
pub struct VideoMeta {
    /// H.264 or HEVC.
    pub codec: VideoCodec,
    /// Coded width (even).
    pub width: u32,
    /// Coded height (even).
    pub height: u32,
    /// Frame rate.
    pub fps: u32,
}

/// Why a session could not be created.
#[derive(Debug, Clone)]
pub enum SessionError {
    /// No hardware encoder MFT exists for the codec (fail fast, never CPU).
    NoHardware(String),
    /// Any other startup failure.
    Start(String),
}

/// Why a capture tick ended the session.
#[derive(Debug, Clone)]
pub enum TickError {
    /// Desktop layout changed; restart the session with the new size.
    Restart(String),
    /// Capture or encoder failed; stop the buffer.
    Interrupted(String),
}

/// A running capture pipeline: desktop duplication -> GPU converter ->
/// hardware encoder -> compressed ring buffer, plus WASAPI audio threads.
pub struct CaptureSession {
    capture: DesktopCapture,
    encoder: HardwareVideoEncoder,
    converter: Nv12Converter,
    /// Present when the encoder runs on a second GPU adapter (hybrid systems).
    bridge: Option<CrossAdapterBridge>,
    ring: Arc<Mutex<RingBuffer>>,
    audio_metas: Arc<Mutex<AudioTrackMetas>>,
    audio_stop: Arc<AtomicBool>,
    audio_threads: Vec<JoinHandle<()>>,
    mixer_stop: Option<Arc<AtomicBool>>,
    mixer_thread: Option<JoinHandle<()>>,
    clock: QpcClock,
    /// QPC origin of the video PTS timeline (shared with audio).
    start_qpc: i64,
    frame_index: i64,
    /// Extra PTS added after a late frame so stalls stay on the video timeline.
    pts_offset_100ns: i64,
    gop_frames: i64,
    video: VideoMeta,
    /// Sub-millisecond frame pacing without busy waiting.
    timer: Option<PrecisionTimer>,
    /// Holds `timeBeginPeriod(1)` only while actively capturing.
    _high_res_timer: Option<HighResTimerGuard>,
    /// Last converted NV12 target texture, reused on `Grab::NoChange`.
    last_nv12: Option<ID3D11Texture2D>,
}

impl CaptureSession {
    /// Creates the D3D11 device / desktop duplication, opens the matching
    /// hardware encoder on that adapter, sets up the GPU color converter,
    /// starts the audio capture threads and creates the ring buffer.
    pub fn start(
        cfg: &Config,
        notifier: Option<Notifier>,
        game_pid: Option<u32>,
    ) -> Result<Self, SessionError> {
        let capture = DesktopCapture::new().map_err(|e| SessionError::Start(e.to_string()))?;
        let (surface_w, surface_h) = capture.surface_size();
        let (width, height) = capture.video_size();
        let fps = if cfg.fps == 30 { 30 } else { 60 };
        let bitrate_kbps = cfg.bitrate_for(width, height);
        let gop_frames = (fps as i64 * 2).max(1); // 2 second GOP: GOP-aligned clips lose at most 2 s
        let enc_cfg = VideoEncoderConfig {
            codec: cfg.codec,
            width,
            height,
            fps,
            bitrate_bps: bitrate_kbps.saturating_mul(1000),
            gop_frames: gop_frames as u32,
        };
        let mut bridge: Option<CrossAdapterBridge> = None;
        let mut encode_device = capture.device();
        let mut encode_context = capture.context();
        let force_secondary = std::env::var_os("RINGCLIP_TEST_SECONDARY_ENCODER").is_some();
        let direct = if force_secondary {
            Err(EncodeError::Encoder("secondary encoder forced by test hook".into()))
        } else {
            HardwareVideoEncoder::open(&capture.device(), capture.adapter_luid(), enc_cfg)
        };
        let encoder = match direct {
            Ok(enc) => enc,
            Err(EncodeError::NoHardwareEncoder(msg)) => return Err(SessionError::NoHardware(msg)),
            Err(first_err) => {
                // Hybrid systems: the capture GPU may have no encoder while the
                // other GPU (for example Intel Quick Sync) has one. Copy frames
                // on the GPU to a second device and encode there.
                tracing::warn!(error = %first_err, "no encoder on the capture GPU; trying other GPU adapters");
                let allow_capture_adapter = force_secondary;
                match open_secondary_encoder(
                    &capture.device(),
                    &capture.context(),
                    capture.adapter_luid(),
                    surface_w,
                    surface_h,
                    enc_cfg,
                    allow_capture_adapter,
                ) {
                    Ok(remote) => {
                        tracing::info!(
                            encode_adapter = %remote.adapter_name,
                            encoder = %remote.encoder.name(),
                            "captured frames are copied to the encoder GPU"
                        );
                        encode_device = remote.bridge.encode_device();
                        encode_context = remote.bridge.encode_context();
                        bridge = Some(remote.bridge);
                        remote.encoder
                    }
                    Err(second_err) => {
                        return Err(SessionError::Start(format!(
                            "hardware encoder: {first_err} (other GPU adapters: {second_err})"
                        )));
                    }
                }
            }
        };
        let converter = Nv12Converter::new(
            &encode_device,
            &encode_context,
            surface_w,
            surface_h,
            width,
            height,
            fps,
            capture.rotation_degrees(),
        )
        .map_err(|e| SessionError::Start(e.to_string()))?;

        let clock = QpcClock::new();
        // One origin for video and audio: video PTS 0 is this QPC instant.
        let epoch_qpc = clock.now();
        let ring = Arc::new(Mutex::new(RingBuffer::new(
            cfg.buffer_duration_100ns(),
            cfg.memory_cap_bytes(),
        )));
        let audio_metas = Arc::new(Mutex::new(AudioTrackMetas::default()));
        let audio_stop = Arc::new(AtomicBool::new(false));
        let mut audio_threads = Vec::new();
        let mut mixer_stop = None;
        let mut mixer_thread = None;
        if cfg.loopback_audio && cfg.microphone && cfg.mic_mode == MicMode::Mix {
            let (source, description) = loopback_source(cfg, game_pid);
            tracing::info!(audio = %description, mic_mode = "mix", "audio capture mode");
            let mixer = Arc::new(Mutex::new(PcmMixer::new()));
            let stop_mix = Arc::new(AtomicBool::new(false));
            audio_threads.push(spawn_mix_input_thread(
                TRACK_LOOPBACK,
                MixSource::Loopback,
                source,
                None,
                epoch_qpc,
                clock,
                mixer.clone(),
                audio_stop.clone(),
                notifier.clone(),
            ));
            audio_threads.push(spawn_mix_input_thread(
                TRACK_MIC,
                MixSource::Microphone,
                AudioSource::Microphone,
                Some(cfg.microphone_device.clone()),
                epoch_qpc,
                clock,
                mixer.clone(),
                audio_stop.clone(),
                notifier.clone(),
            ));
            mixer_thread = Some(spawn_mixer_thread(
                epoch_qpc,
                clock,
                mixer,
                ring.clone(),
                audio_metas.clone(),
                stop_mix.clone(),
                notifier.clone(),
            ));
            mixer_stop = Some(stop_mix);
        } else {
            if cfg.loopback_audio {
                let (source, description) = loopback_source(cfg, game_pid);
                tracing::info!(audio = %description, "system audio source");
                audio_threads.push(spawn_audio_thread(
                    TRACK_LOOPBACK,
                    source,
                    None,
                    epoch_qpc,
                    clock,
                    ring.clone(),
                    audio_metas.clone(),
                    audio_stop.clone(),
                    notifier.clone(),
                ));
            }
            if cfg.microphone {
                audio_threads.push(spawn_audio_thread(
                    TRACK_MIC,
                    AudioSource::Microphone,
                    Some(cfg.microphone_device.clone()),
                    epoch_qpc,
                    clock,
                    ring.clone(),
                    audio_metas.clone(),
                    audio_stop.clone(),
                    notifier.clone(),
                ));
            }
        }
        let video = VideoMeta {
            codec: cfg.codec,
            width,
            height,
            fps,
        };
        tracing::info!(
            adapter = %capture.adapter_name(),
            output = %capture.output_name(),
            surface = format!("{surface_w}x{surface_h}"),
            width,
            height,
            rotation = capture.rotation_degrees(),
            fps,
            bitrate_kbps,
            encoder = %encoder.name(),
            buffer_secs = cfg.buffer_secs,
            memory_cap_mb = cfg.memory_cap_mb,
            "capture session started"
        );
        let timer = PrecisionTimer::new();
        let _high_res_timer = if timer.is_none() {
            HighResTimerGuard::acquire()
        } else {
            None
        };
        Ok(Self {
            capture,
            encoder,
            converter,
            bridge,
            ring,
            audio_metas,
            audio_stop,
            audio_threads,
            mixer_stop,
            mixer_thread,
            clock,
            start_qpc: epoch_qpc,
            frame_index: 0,
            pts_offset_100ns: 0,
            gop_frames,
            video,
            timer,
            _high_res_timer,
            last_nv12: None,
        })
    }

    /// Video track properties.
    pub fn video_meta(&self) -> VideoMeta {
        self.video
    }

    /// Current audio track metadata.
    pub fn audio_metas(&self) -> AudioTrackMetas {
        self.audio_metas
            .lock()
            .map(|m| m.clone())
            .unwrap_or_default()
    }

    /// Shared replay buffer.
    pub fn ring(&self) -> &Arc<Mutex<RingBuffer>> {
        &self.ring
    }

    /// Drops the samples currently in the ring buffer.
    pub fn clear_ring(&self) {
        if let Ok(mut rb) = self.ring.lock() {
            rb.clear();
        }
    }

    /// Frames submitted to the encoder so far.
    pub fn frames(&self) -> i64 {
        self.frame_index
    }

    /// Encoder friendly name.
    pub fn encoder_name(&self) -> &str {
        self.encoder.name()
    }

    /// Captured adapter name.
    pub fn adapter_name(&self) -> &str {
        self.capture.adapter_name()
    }

    /// Captured output device name.
    pub fn output_name(&self) -> &str {
        self.capture.output_name()
    }

    /// Applies a new buffer duration live.
    pub fn set_buffer_duration(&self, duration_100ns: i64) {
        if let Ok(mut rb) = self.ring.lock() {
            rb.set_duration(duration_100ns);
        }
    }

    /// Runs one frame step: grab the newest desktop frame, wait for the frame
    /// slot, convert BGRA -> NV12 on the GPU, encode and push compressed
    /// access units into the ring buffer.
    ///
    /// Blocks for at most one frame interval (33 ms at 30 fps).
    pub fn tick(&mut self) -> Result<(), TickError> {
        // 1. Grab the newest desktop frame (GPU -> GPU copy).
        let new_frame = match self.capture.grab() {
            Ok(Grab::NewFrame) => true,
            Ok(Grab::NoChange) => false,
            Err(CaptureError::AccessLost(msg)) => {
                // grab() already rebuilt the duplication once and gave up after
                // repeated failures; the engine restarts the session shortly.
                self.last_nv12 = None;
                return Err(TickError::Interrupted(format!(
                    "desktop duplication lost ({msg})"
                )));
            }
            Err(e) => return Err(TickError::Interrupted(e.to_string())),
        };
        let (vw, vh) = self.capture.video_size();
        if (vw, vh) != (self.video.width, self.video.height) {
            return Err(TickError::Restart(format!(
                "desktop size changed from {}x{} to {vw}x{vh}",
                self.video.width, self.video.height
            )));
        }

        // 2. Wait for this frame's presentation slot (absolute cadence, no drift).
        let frame_dur = self.frame_duration_100ns();
        let base_pts = frame_pts(self.frame_index, self.video.fps);
        let mut pts = base_pts + self.pts_offset_100ns;
        let target = self.start_qpc + self.clock.ticks_for_100ns(pts);
        loop {
            let now = self.clock.now();
            if now >= target {
                break;
            }
            let remaining_100ns = self.clock.delta_100ns(now, target);
            // Within 50 us of the slot: close enough, avoid busy spinning.
            if remaining_100ns <= 500 {
                break;
            }
            match &self.timer {
                Some(t) => t.sleep_100ns(remaining_100ns),
                None => std::thread::sleep(Duration::from_micros(
                    ((remaining_100ns - 2_000) / 10).clamp(100, 4_000) as u64,
                )),
            }
        }
        // If we fell far behind (system stall), move the PTS forward by the
        // lateness and re-anchor the cadence origin. Dropping the lateness
        // would make the video timeline shorter than real time, so video
        // would run ahead of the audio timeline.
        let now = self.clock.now();
        let late_100ns = self.clock.delta_100ns(target, now);
        if late_100ns > frame_dur.saturating_mul(3) {
            self.pts_offset_100ns = self.pts_offset_100ns.saturating_add(late_100ns);
            pts = base_pts + self.pts_offset_100ns;
            self.start_qpc = now - self.clock.ticks_for_100ns(pts);
            tracing::debug!(late_ms = late_100ns as f64 / 10_000.0, "frame late; shifting frame PTS");
        }

        // 3. No desktop frame has arrived yet (desktop idle since start): wait.
        let Some(frame_tex) = self.capture.latest_frame() else {
            return Ok(());
        };
        let nv12 = match (&self.last_nv12, new_frame) {
            // Skip redundant cross-adapter copy and BGRA -> NV12 conversion when
            // the desktop surface did not change since the previous frame.
            (Some(cached), false) => cached.clone(),
            _ => {
                let converted = match &self.bridge {
                    Some(bridge) => {
                        bridge.publish(frame_tex).map_err(|e| {
                            TickError::Interrupted(format!("GPU frame handoff failed: {e}"))
                        })?;
                        bridge.acquire_encode().map_err(|e| {
                            TickError::Interrupted(format!("GPU frame handoff failed: {e}"))
                        })?;
                        let converted = self.converter.convert(bridge.encode_texture());
                        bridge.release_encode();
                        converted.map_err(|e| TickError::Interrupted(e.to_string()))?
                    }
                    None => self
                        .converter
                        .convert(frame_tex)
                        .map_err(|e| TickError::Interrupted(e.to_string()))?,
                };
                self.last_nv12 = Some(converted.clone());
                converted
            }
        };

        // 4. Encode: first frame and every GOP boundary are forced key frames,
        // so the ring buffer can always evict cleanly at key frames.
        let force_key = self.frame_index == 0 || self.frame_index % self.gop_frames == 0;
        let frames = self
            .encoder
            .encode_nv12_texture(&nv12, pts, force_key)
            .map_err(|e| TickError::Interrupted(format!("hardware encoder stopped: {e}")))?;
        if !frames.is_empty() {
            let mut ring = self.ring.lock().unwrap_or_else(|p| p.into_inner());
            for f in frames {
                ring.push_video(EncodedSample::new(
                    f.data,
                    f.pts_100ns,
                    f.duration_100ns,
                    f.keyframe,
                ));
            }
        }
        self.frame_index += 1;
        Ok(())
    }

    fn frame_duration_100ns(&self) -> i64 {
        10_000_000 / self.video.fps.max(1) as i64
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.audio_stop.store(true, Ordering::SeqCst);
        for handle in self.audio_threads.drain(..) {
            let _ = handle.join();
        }
        if let Some(stop) = &self.mixer_stop {
            stop.store(true, Ordering::SeqCst);
        }
        if let Some(handle) = self.mixer_thread.take() {
            let _ = handle.join();
        }
        trim_working_set();
    }
}

/// Returns unused committed/freed pages back to Windows so Task Manager does
/// not stay pinned at a transient spike after saving a clip or ending capture.
fn trim_working_set() {
    use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
    use windows::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let _ = K32EmptyWorkingSet(GetCurrentProcess());
    }
}

/// PTS (100 ns units) of frame `index` at `fps`: rounded `index * 10^7 / fps`.
pub fn frame_pts(index: i64, fps: u32) -> i64 {
    let fps = fps.max(1) as i128;
    ((index as i128 * 10_000_000i128 + fps / 2) / fps) as i64
}

/// Picks the WASAPI source for the system audio track from the config.
fn loopback_source(cfg: &Config, game_pid: Option<u32>) -> (AudioSource, String) {
    match cfg.audio_mode {
        AudioMode::All => (AudioSource::Loopback, "all system audio".into()),
        AudioMode::GameOnly => match game_pid {
            Some(pid) => (
                AudioSource::ProcessInclude(pid),
                format!("game only (process {pid} and its children)"),
            ),
            None => (
                AudioSource::Loopback,
                "all system audio (game-only mode has no game process)".into(),
            ),
        },
        AudioMode::Exclude => match find_named_process(&cfg.audio_exclude) {
            Some((exe, pid)) => (
                AudioSource::ProcessExclude(pid),
                format!("all system audio except {exe} (process {pid} and its children)"),
            ),
            // No listed app is running: exclude our own process (we play no
            // game audio), so the capture stays "all system audio".
            None => (
                AudioSource::ProcessExclude(std::process::id()),
                "all system audio (no excluded app is running)".into(),
            ),
        },
    }
}

fn process_display_name(pid: u32) -> Option<String> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::core::PWSTR;
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let res = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(handle);
        res.ok()?;
        let path = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
        Some(normalize_exe(&path))
    }
}

/// Finds the first running process whose name matches one of `names`.
fn find_named_process(names: &[String]) -> Option<(String, u32)> {
    use windows::Win32::System::ProcessStatus::K32EnumProcesses;
    if names.is_empty() {
        return None;
    }
    unsafe {
        let mut ids = vec![0u32; 4096];
        let mut needed = 0u32;
        if !K32EnumProcesses(ids.as_mut_ptr(), (ids.len() * 4) as u32, &mut needed).as_bool() {
            return None;
        }
        let count = (needed as usize / 4).min(ids.len());
        for &pid in &ids[..count] {
            if pid == 0 {
                continue;
            }
            let Some(exe) = process_display_name(pid) else {
                continue;
            };
            if names.iter().any(|entry| process_name_matches(entry, &exe)) {
                return Some((exe, pid));
            }
        }
    }
    None
}

fn process_name_matches(entry: &str, exe: &str) -> bool {
    let entry = normalize_exe(entry);
    if entry.is_empty() {
        return false;
    }
    let short = |s: &str| s.strip_suffix(".exe").unwrap_or(s).to_string();
    entry == exe || short(&entry) == short(exe)
}

#[allow(clippy::too_many_arguments)]
fn spawn_audio_thread(
    track: usize,
    source: AudioSource,
    device_id: Option<String>,
    epoch_qpc: i64,
    clock: QpcClock,
    ring: Arc<Mutex<RingBuffer>>,
    metas: Arc<Mutex<AudioTrackMetas>>,
    stop: Arc<AtomicBool>,
    notifier: Option<Notifier>,
) -> JoinHandle<()> {
    let label = if track == TRACK_LOOPBACK {
        "System audio"
    } else {
        "Microphone"
    };
    let track_name = if track == TRACK_LOOPBACK {
        Some("System Audio")
    } else {
        Some("Microphone")
    };
    let spawned = std::thread::Builder::new()
        .name(format!("ringclip-audio-{track}"))
        .spawn(move || {
            let warn = |msg: String| {
                tracing::warn!(track, "{msg}");
                if let Some(n) = &notifier {
                    n.notify(NoticeKind::Warning, label, &msg);
                }
            };
            // Device client and MFT are both created and used on this thread (MTA).
            let filtered = matches!(
                source,
                AudioSource::ProcessInclude(_) | AudioSource::ProcessExclude(_)
            );
            let opened = match AudioCapture::open_device(source, device_id.as_deref()) {
                Ok(c) => Ok(c),
                Err(e) if filtered => {
                    warn(format!(
                        "{label}: app audio filter could not start ({e}); recording all system audio instead"
                    ));
                    AudioCapture::open_device(AudioSource::Loopback, None)
                }
                Err(e) => Err(e),
            };
            let mut capture = match opened {
                Ok(c) => c,
                Err(e) => {
                    warn(format!("{label} capture unavailable: {e}"));
                    return;
                }
            };
            let format = capture.format();
            let mut encoder = match AacEncoder::new(format) {
                Ok(e) => e,
                Err(e) => {
                    warn(format!("{label}: AAC encoder unavailable: {e}"));
                    return;
                }
            };
            {
                let meta = AudioTrackMeta {
                    format,
                    asc: encoder.asc().to_vec(),
                    device: capture.device_id().to_string(),
                    name: track_name,
                };
                if let Ok(mut m) = metas.lock() {
                    m.tracks[track] = Some(meta);
                }
            }
            if let Err(e) = capture.start() {
                warn(format!("{label} capture could not start: {e}"));
                return;
            }
            tracing::info!(
                track,
                sample_rate = format.sample_rate,
                channels = format.channels,
                kind = ?format.kind,
                "audio capture started"
            );
            let mut chunks: Vec<PcmChunk> = Vec::new();
            let mut silence_buf: Vec<u8> = Vec::new();
            while !stop.load(Ordering::Relaxed) {
                chunks.clear();
                match capture.drain(&mut chunks) {
                    Ok(()) => {
                        for chunk in chunks.drain(..) {
                            // WASAPI QPC position of the packet start, relative
                            // to the session epoch shared with video frame 0.
                            let pts = clock.delta_100ns(epoch_qpc, chunk.qpc_ticks).max(0);
                            let payload = if chunk.silent {
                                let need = format.bytes_for_frames(chunk.frames);
                                if silence_buf.len() < need {
                                    silence_buf.resize(need, 0);
                                }
                                &silence_buf[..need]
                            } else {
                                &chunk.data
                            };
                            match encoder.encode(payload, chunk.frames, pts) {
                                Ok(samples) => {
                                    if !samples.is_empty() {
                                        if let Ok(mut r) = ring.lock() {
                                            for s in samples {
                                                r.push_audio(track, s);
                                            }
                                        }
                                    }
                                }
                                Err(e) => tracing::warn!(track, error = %e, "AAC encode failed"),
                            }
                        }
                    }
                    Err(e) => {
                        warn(format!("{label} capture failed: {e}"));
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            capture.stop();
            tracing::info!(track, frames_out = encoder.frames_out(), "audio capture stopped");
        });
    match spawned {
        Ok(h) => h,
        Err(e) => {
            tracing::error!("cannot spawn audio thread: {e}");
            thread::empty()
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_mix_input_thread(
    track: usize,
    mix_source: MixSource,
    source: AudioSource,
    device_id: Option<String>,
    epoch_qpc: i64,
    clock: QpcClock,
    mixer: Arc<Mutex<PcmMixer>>,
    stop: Arc<AtomicBool>,
    notifier: Option<Notifier>,
) -> JoinHandle<()> {
    let label = if track == TRACK_LOOPBACK {
        "System audio"
    } else {
        "Microphone"
    };
    let spawned = std::thread::Builder::new()
        .name(format!("ringclip-audio-mix-{track}"))
        .spawn(move || {
            let warn = |msg: String| {
                tracing::warn!(track, "{msg}");
                if let Some(n) = &notifier {
                    n.notify(NoticeKind::Warning, label, &msg);
                }
            };
            let filtered = matches!(
                source,
                AudioSource::ProcessInclude(_) | AudioSource::ProcessExclude(_)
            );
            let opened = match AudioCapture::open_device(source, device_id.as_deref()) {
                Ok(c) => Ok(c),
                Err(e) if filtered => {
                    warn(format!(
                        "{label}: app audio filter could not start ({e}); recording all system audio instead"
                    ));
                    AudioCapture::open_device(AudioSource::Loopback, None)
                }
                Err(e) => Err(e),
            };
            let mut capture = match opened {
                Ok(c) => c,
                Err(e) => {
                    warn(format!("{label} capture unavailable: {e}"));
                    return;
                }
            };
            let format = capture.format();
            if let Err(e) = capture.start() {
                warn(format!("{label} capture could not start: {e}"));
                return;
            }
            tracing::info!(
                track,
                mix = true,
                sample_rate = format.sample_rate,
                channels = format.channels,
                kind = ?format.kind,
                "audio capture started"
            );
            let mut chunks: Vec<PcmChunk> = Vec::new();
            let mut converted: Vec<(i64, Vec<[f32; 2]>)> = Vec::new();
            let mut frames_in: u64 = 0;
            while !stop.load(Ordering::Relaxed) {
                chunks.clear();
                match capture.drain(&mut chunks) {
                    Ok(()) => {
                        if !chunks.is_empty() {
                            converted.clear();
                            for chunk in chunks.drain(..) {
                                frames_in += chunk.frames as u64;
                                if chunk.silent {
                                    // The mixer zero-fills silent gaps automatically.
                                    continue;
                                }
                                let pts = clock.delta_100ns(epoch_qpc, chunk.qpc_ticks).max(0);
                                let frames = ringclip_audio::to_stereo_f32_48k(
                                    format,
                                    &chunk.data,
                                    chunk.frames,
                                );
                                if !frames.is_empty() {
                                    converted.push((pts, frames));
                                }
                            }
                            if !converted.is_empty() {
                                if let Ok(mut m) = mixer.lock() {
                                    for (pts, frames) in converted.drain(..) {
                                        m.push_stereo_frames(mix_source, frames, pts);
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        warn(format!("{label} capture failed: {e}"));
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            capture.stop();
            tracing::info!(track, mix = true, frames_in, "audio capture stopped");
        });
    match spawned {
        Ok(h) => h,
        Err(e) => {
            tracing::error!("cannot spawn mix input audio thread: {e}");
            thread::empty()
        }
    }
}

fn spawn_mixer_thread(
    epoch_qpc: i64,
    clock: QpcClock,
    mixer: Arc<Mutex<PcmMixer>>,
    ring: Arc<Mutex<RingBuffer>>,
    metas: Arc<Mutex<AudioTrackMetas>>,
    stop: Arc<AtomicBool>,
    notifier: Option<Notifier>,
) -> JoinHandle<()> {
    let spawned = std::thread::Builder::new()
        .name("ringclip-audio-mix".into())
        .spawn(move || {
            let mut encoder = match AacEncoder::new(MIX_FORMAT) {
                Ok(e) => e,
                Err(e) => {
                    let msg = format!("Mixed audio: AAC encoder unavailable: {e}");
                    tracing::warn!("{msg}");
                    if let Some(n) = &notifier {
                        n.notify(NoticeKind::Warning, "Audio", &msg);
                    }
                    return;
                }
            };
            {
                let meta = AudioTrackMeta {
                    format: MIX_FORMAT,
                    asc: encoder.asc().to_vec(),
                    device: "System audio + Microphone".into(),
                    name: Some("Game + Mic"),
                };
                if let Ok(mut m) = metas.lock() {
                    m.tracks[TRACK_LOOPBACK] = Some(meta);
                }
            }
            let mut emit = |flush_all: bool| {
                let now_100ns = clock.delta_100ns(epoch_qpc, clock.now()).max(0);
                let blocks = match mixer.lock() {
                    Ok(mut m) => m.emit_ready(now_100ns, flush_all),
                    Err(p) => p.into_inner().emit_ready(now_100ns, flush_all),
                };
                for (pts, pcm) in blocks {
                    let frames = (pcm.len() / MIX_FORMAT.bytes_per_frame()) as u32;
                    match encoder.encode(&pcm, frames, pts) {
                        Ok(samples) => {
                            if !samples.is_empty() {
                                if let Ok(mut r) = ring.lock() {
                                    for s in samples {
                                        r.push_audio(TRACK_LOOPBACK, s);
                                    }
                                }
                            }
                        }
                        Err(e) => tracing::warn!(error = %e, "mixed AAC encode failed"),
                    }
                }
            };
            while !stop.load(Ordering::Relaxed) {
                emit(false);
                std::thread::sleep(Duration::from_millis(20));
            }
            emit(true);
            tracing::info!(frames_out = encoder.frames_out(), "mixed audio encoder stopped");
        });
    match spawned {
        Ok(h) => h,
        Err(e) => {
            tracing::error!("cannot spawn audio mixer thread: {e}");
            thread::empty()
        }
    }
}

mod thread {
    use std::thread::JoinHandle;

    /// A finished thread handle used when spawning a thread fails.
    pub fn empty() -> JoinHandle<()> {
        std::thread::spawn(|| {})
    }
}

// ---------------------------------------------------------------------------
// Clip saving
// ---------------------------------------------------------------------------

fn timestamp_name() -> String {
    use windows::Win32::Foundation::SYSTEMTIME;
    use windows::Win32::System::SystemInformation::GetLocalTime;
    let st: SYSTEMTIME = unsafe { GetLocalTime() };
    format!(
        "{:04}{:02}{:02}_{:02}{:02}{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

/// File-name-safe game name: lower-case letters, digits and `-`; other
/// characters become `_`; at most 32 characters.
fn game_slug(game: Option<&str>) -> Option<String> {
    let raw = game?.trim();
    let stem = match raw.len().checked_sub(4) {
        Some(cut) if raw.is_char_boundary(cut) && raw[cut..].eq_ignore_ascii_case(".exe") => &raw[..cut],
        _ => raw,
    };
    let mut out = String::new();
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('_') {
            out.push('_');
        }
        if out.len() >= 32 {
            break;
        }
    }
    let out = out.trim_matches('_').to_string();
    if out.is_empty() { None } else { Some(out) }
}

/// Subfolder name for a game (or `Desktop` when no game is captured).
/// Known titles get a friendly name; other executables are title-cased.
fn game_folder_name(game: Option<&str>) -> String {
    let Some(raw) = game else {
        return "Desktop".to_string();
    };
    let mut exe = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(raw)
        .trim()
        .to_ascii_lowercase();
    if let Some(stem) = exe.strip_suffix(".exe") {
        exe = stem.to_string();
    }
    let known = match exe.as_str() {
        "league of legends" | "leagueoflegends" => Some("League of Legends"),
        "valorant-win64-shipping" | "valorant" => Some("Valorant"),
        "fortniteclient-win64-shipping" => Some("Fortnite"),
        "cs2" => Some("Counter-Strike 2"),
        "gta5" | "gta5_enhanced" => Some("Grand Theft Auto V"),
        "r5apex" => Some("Apex Legends"),
        "overwatch" => Some("Overwatch"),
        "dota2" => Some("Dota 2"),
        "eldenring" => Some("Elden Ring"),
        "rocketleague" => Some("Rocket League"),
        "minecraft.windows" | "javaw" | "minecraft" => Some("Minecraft"),
        "rustclient" => Some("Rust"),
        "tslgame" => Some("PUBG"),
        "warframe.x64" => Some("Warframe"),
        "destiny2" => Some("Destiny 2"),
        "rainbowsix" | "r6" => Some("Rainbow Six Siege"),
        "fivem" => Some("FiveM"),
        _ => None,
    };
    if let Some(name) = known {
        return name.to_string();
    }
    let mut out = String::new();
    for word in exe.split(['_', '-', ' ']).filter(|w| !w.is_empty()) {
        if !out.is_empty() {
            out.push(' ');
        }
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            out.extend(first.to_uppercase());
            out.extend(chars);
        }
    }
    let out: String = out.chars().take(48).collect();
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "Other".to_string()
    } else {
        trimmed.to_string()
    }
}

fn clip_path(dir: &Path, game: Option<&str>) -> PathBuf {
    let stamp = timestamp_name();
    let base = match game_slug(game) {
        Some(slug) => format!("ringclip_{slug}_{stamp}"),
        None => format!("ringclip_{stamp}"),
    };
    let mut path = dir.join(format!("{base}.mp4"));
    let mut n = 1;
    while path.exists() {
        path = dir.join(format!("{base}_{n}.mp4"));
        n += 1;
    }
    path
}

/// Writes the snapshot + metadata to an MP4 file.
fn mux_snapshot(
    path: &Path,
    snapshot: &ClipSnapshot,
    video_meta: VideoMeta,
    metas: &AudioTrackMetas,
) -> Result<ringclip_muxer::MuxSummary, String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
    }
    let video = VideoTrack {
        codec: video_meta.codec,
        width: video_meta.width,
        height: video_meta.height,
        fps_num: video_meta.fps,
        fps_den: 1,
        samples: &snapshot.video,
    };
    let mut audio: Vec<AudioTrack<'_>> = Vec::new();
    for (t, meta) in metas.tracks.iter().enumerate() {
        if let Some(meta) = meta {
            let samples = &snapshot.audio[t];
            if samples.is_empty() {
                continue;
            }
            audio.push(AudioTrack {
                sample_rate: meta.format.sample_rate,
                channels: meta.format.channels,
                asc: if meta.asc.is_empty() {
                    None
                } else {
                    Some(meta.asc.as_slice())
                },
                name: meta.name,
                samples,
            });
        }
    }
    ringclip_muxer::write_mp4(path, &video, &audio).map_err(|e| e.to_string())
}

/// Spawns a background thread that muxes the current snapshot to disk.
fn flush_clip(
    session: &CaptureSession,
    cfg: &Config,
    notifier: &Notifier,
    game: Option<&str>,
    last_clip: &Arc<Mutex<Option<PathBuf>>>,
) {
    let snapshot = match session.ring.lock() {
        Ok(rb) => rb.snapshot(),
        Err(poisoned) => poisoned.into_inner().snapshot(),
    };
    let Some(snapshot) = snapshot else {
        notifier.notify(
            NoticeKind::Info,
            "ringclip",
            "Nothing to save yet: no key frame is buffered.",
        );
        return;
    };
    let metas = session.audio_metas();
    let video_meta = session.video_meta();
    let mut out_dir = cfg.output_path();
    if cfg.subfolder_per_game {
        out_dir = out_dir.join(game_folder_name(game));
    }
    let path = clip_path(&out_dir, game);
    let audio_tracks = metas
        .tracks
        .iter()
        .enumerate()
        .filter(|(t, m)| m.is_some() && !snapshot.audio[*t].is_empty())
        .count();
    tracing::info!(
        path = %path.display(),
        video_samples = snapshot.video.len(),
        audio_tracks,
        clip_secs = snapshot.duration_secs(),
        bytes = snapshot.total_bytes(),
        "saving clip"
    );
    let notifier_thread = notifier.clone();
    let last_clip_thread = last_clip.clone();
    let spawned = std::thread::Builder::new()
        .name("ringclip-flush".into())
        .spawn(move || {
            let res = mux_snapshot(&path, &snapshot, video_meta, &metas);
            // Release snapshot Arcs before trimming freed pages back to Windows.
            drop(snapshot);
            trim_working_set();
            match res {
                Ok(summary) => {
                    if let Ok(mut slot) = last_clip_thread.lock() {
                        *slot = Some(path.clone());
                    }
                    tracing::info!(
                        path = %path.display(),
                        bytes = summary.bytes,
                        duration_ms = summary.movie_duration_ms,
                        video = summary.video_samples,
                        audio = summary.audio_samples,
                        "clip saved"
                    );
                    let file_label = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    notifier_thread.notify(
                        NoticeKind::Info,
                        "Clip saved",
                        &format!(
                            "{file_label} ({:.1} s, {:.1} MB)",
                            summary.movie_duration_ms as f64 / 1000.0,
                            summary.bytes as f64 / 1_048_576.0
                        ),
                    );
                }
                Err(e) => {
                    tracing::error!(path = %path.display(), error = %e, "clip save failed");
                    notifier_thread.notify(NoticeKind::Error, "Clip not saved", &e);
                }
            }
        });
    if let Err(e) = spawned {
        notifier.notify(
            NoticeKind::Error,
            "Clip not saved",
            &format!("cannot start save thread: {e}"),
        );
    }
}

// ---------------------------------------------------------------------------
// Engine thread
// ---------------------------------------------------------------------------

/// Why a capture session ended.
enum SessionEnd {
    /// The replay buffer stopped (no game, interruption, or shutdown).
    Stopped,
    /// The capture mode changed (game capture <-> desktop capture); restart.
    SwitchMode,
}

struct Engine {
    rx: Receiver<EngineCommand>,
    notifier: Notifier,
    rules: Arc<RwLock<GameRules>>,
    config: Config,
    last_clip: Arc<Mutex<Option<PathBuf>>>,
    /// Most recent foreground game reported by the detector.
    current_game: Option<GameMatch>,
    /// Cooldown so quick alt-tabs do not spam the game-started toast.
    last_start_notice: Option<(String, Instant)>,
    /// Cooldown for the elevated-game UIPI warning toast.
    last_elevated_notice: Option<(String, Instant)>,
    /// Cooldown for the capture-interrupted warning while auto-restarting.
    last_interrupt_notice: Option<Instant>,
    /// True while a manual screen recording is running.
    manual_recording: bool,
    /// True once `EngineCommand::Shutdown` has been received.
    shutting_down: bool,
}

fn engine_main(
    config: Config,
    rx: Receiver<EngineCommand>,
    notifier: Notifier,
    rules: Arc<RwLock<GameRules>>,
    last_clip: Arc<Mutex<Option<PathBuf>>>,
) {
    let mut engine = Engine {
        rx,
        notifier,
        rules,
        config,
        last_clip,
        current_game: None,
        last_start_notice: None,
        last_elevated_notice: None,
        last_interrupt_notice: None,
        manual_recording: false,
        shutting_down: false,
    };
    engine.run();
    tracing::info!("engine stopped");
}

impl Engine {
    fn refresh_rules(&self) {
        if let Ok(mut r) = self.rules.write() {
            *r = GameRules::from_config(&self.config);
        }
    }

    /// Checks whether `game` runs at a higher Windows integrity level than
    /// `ringclip` (UIPI blocks hotkeys while an elevated game has focus).
    /// Returns `true` if a warning toast was sent for this game start.
    fn check_game_elevation(&mut self, game: &GameMatch) -> bool {
        if !is_process_higher_integrity(game.pid) {
            return false;
        }
        let should_warn = match &self.last_elevated_notice {
            Some((exe, at)) => exe != &game.exe || at.elapsed() >= Duration::from_secs(60),
            None => true,
        };
        if !should_warn {
            return false;
        }
        tracing::warn!(
            exe = %game.exe,
            pid = game.pid,
            "game is running elevated; Windows UIPI blocks hotkeys unless ringclip runs as administrator"
        );
        let label = if !game.title.trim().is_empty() {
            game.title.trim()
        } else {
            &game.exe
        };
        let label: String = label.chars().take(36).collect();
        self.notifier.notify(
            NoticeKind::Warning,
            &format!("Run as admin for {label}"),
            "Hotkeys blocked by elevated game — right-click tray -> Restart as administrator",
        );
        self.last_elevated_notice = Some((game.exe.clone(), Instant::now()));
        true
    }

    fn run(&mut self) {
        // Desktop capture mode: the replay buffer starts right away.
        if self.config.capture_desktop {
            self.drive_session();
            if self.shutting_down {
                return;
            }
        }
        while let Ok(cmd) = self.rx.recv() {
            match cmd {
                EngineCommand::Shutdown => {
                    self.shutting_down = true;
                    break;
                }
                EngineCommand::Flush => self.notifier.notify(
                    NoticeKind::Info,
                    "ringclip",
                    "No clip to save: the replay buffer is not running. Start a game or turn on desktop capture.",
                ),
                EngineCommand::ToggleRecording => {
                    if self.manual_recording {
                        self.manual_recording = false;
                    } else {
                        self.manual_recording = true;
                        self.notifier.notify(
                            NoticeKind::Info,
                            "Recording started",
                            &format!(
                                "Press {} again to stop",
                                self.config.record_hotkey
                            ),
                        );
                        self.drive_session();
                    }
                }
                EngineCommand::UpdateConfig(cfg) => {
                    let was_desktop = self.config.capture_desktop;
                    self.config = *cfg;
                    self.refresh_rules();
                    if !was_desktop && self.config.capture_desktop {
                        // Desktop capture was turned on: start the buffer now.
                        self.drive_session();
                    }
                }
                EngineCommand::Detector(ev) => match ev {
                    DetectorEvent::Warning(w) => tracing::warn!("{w}"),
                    DetectorEvent::Started(game) => {
                        self.current_game = Some(game.clone());
                        if !self.config.auto_detect_games {
                            tracing::info!(exe = %game.exe, "game detected, but automatic capture is disabled");
                            continue;
                        }
                        if self.config.capture_desktop {
                            continue; // The desktop buffer keeps running.
                        }
                        self.drive_session();
                    }
                    DetectorEvent::Stopped { .. } => {
                        self.current_game = None;
                    }
                },
            }
            if self.shutting_down {
                break;
            }
        }
    }

    /// Runs capture sessions until the buffer stops or the capture mode changes.
    fn drive_session(&mut self) {
        loop {
            let game = if self.config.capture_desktop {
                None
            } else if self.manual_recording {
                // Manual recording runs with the foreground game if there is
                // one, and captures the desktop otherwise.
                self.current_game.clone()
            } else {
                if !self.config.auto_detect_games {
                    return;
                }
                match self.current_game.clone() {
                    Some(g) => Some(g),
                    None => return,
                }
            };
            let desktop = game.is_none();
            match self.run_session(game) {
                SessionEnd::Stopped => return,
                SessionEnd::SwitchMode => {
                    tracing::info!(desktop, "capture mode changed; applying it now");
                }
            }
        }
    }

    /// Runs one capture session. `game` is `None` in desktop capture mode.
    fn run_session(&mut self, game: Option<GameMatch>) -> SessionEnd {
        let desktop = game.is_none();
        let mut game_name = game.as_ref().map(|g| g.exe.clone());
        let game_title = game
            .as_ref()
            .map(|g| g.title.trim().to_string())
            .filter(|s| !s.is_empty());
        let game_pid = game.as_ref().map(|g| g.pid);
        let mut switch_mode = false;
        let mut restarted = false;
        let mut restart_delay_ms: u64 = 300;
        loop {
            let session_started = Instant::now();
            let cfg = self.config.clone();
            let mut session = match CaptureSession::start(&cfg, Some(self.notifier.clone()), game_pid) {
                Ok(s) => s,
                Err(SessionError::NoHardware(msg)) => {
                    tracing::error!(error = %msg, "no hardware encoder");
                    self.notifier.notify(
                        NoticeKind::Error,
                        "No hardware video encoder",
                        &format!(
                            "{msg}. Clipping is disabled; ringclip never falls back to CPU encoding."
                        ),
                    );
                    return SessionEnd::Stopped;
                }
                Err(SessionError::Start(msg)) => {
                    tracing::error!(error = %msg, "capture start failed");
                    self.notifier.notify(NoticeKind::Error, "Capture could not start", &msg);
                    return SessionEnd::Stopped;
                }
            };
            if self.manual_recording {
                session.clear_ring();
                session.set_buffer_duration(RECORDING_DURATION_100NS);
            }
            if desktop {
                self.notifier.set_status("ringclip - buffering desktop");
            } else {
                let exe = game_name.as_deref().unwrap_or("game");
                self.notifier.set_status(&format!("ringclip - buffering {exe}"));
                let warned_elevated = game
                    .as_ref()
                    .map(|g| self.check_game_elevation(g))
                    .unwrap_or(false);
                if !restarted && !warned_elevated {
                    let should_notify = match &self.last_start_notice {
                        Some((last_exe, at)) => {
                            last_exe != exe || at.elapsed() >= Duration::from_secs(15)
                        }
                        None => true,
                    };
                    if should_notify {
                        let label = game_title
                            .as_deref()
                            .unwrap_or(exe)
                            .chars()
                            .take(40)
                            .collect::<String>();
                        self.notifier.notify(
                            NoticeKind::Info,
                            &format!("Recording {label}"),
                            &format!(
                                "Replay buffer active — press {} to save",
                                self.config.hotkey
                            ),
                        );
                        self.last_start_notice = Some((exe.to_string(), Instant::now()));
                    }
                }
            }
            tracing::info!(
                desktop,
                exe = game_name.as_deref().unwrap_or(""),
                pid = game_pid.unwrap_or(0),
                "replay buffer active"
            );
            let mut restart: Option<String> = None;

            'session: loop {
                // Process pending commands between frames.
                loop {
                    match self.rx.try_recv() {
                        Ok(EngineCommand::Shutdown) => {
                            self.shutting_down = true;
                            drop(session);
                            self.notifier.set_status("ringclip - ready");
                            return SessionEnd::Stopped;
                        }
                        Ok(EngineCommand::Flush) => {
                            let clip_game = game_name
                                .as_deref()
                                .or_else(|| self.current_game.as_ref().map(|g| g.exe.as_str()));
                            flush_clip(
                                &session,
                                &self.config,
                                &self.notifier,
                                clip_game,
                                &self.last_clip,
                            );
                        }
                        Ok(EngineCommand::ToggleRecording) => {
                            if self.manual_recording {
                                self.manual_recording = false;
                                session.set_buffer_duration(self.config.buffer_duration_100ns());
                                tracing::info!(
                                    exe = game_name.as_deref().unwrap_or(""),
                                    "manual recording stopped; saving"
                                );
                                flush_clip(
                                    &session,
                                    &self.config,
                                    &self.notifier,
                                    game_name.as_deref(),
                                    &self.last_clip,
                                );
                                if self.current_game.is_none() && !self.config.capture_desktop {
                                    break 'session;
                                }
                            } else {
                                self.manual_recording = true;
                                session.clear_ring();
                                session.set_buffer_duration(RECORDING_DURATION_100NS);
                                tracing::info!(
                                    exe = game_name.as_deref().unwrap_or(""),
                                    "manual recording started"
                                );
                                self.notifier.notify(
                                    NoticeKind::Info,
                                    "Recording started",
                                    &format!(
                                        "Press {} again to stop",
                                        self.config.record_hotkey
                                    ),
                                );
                            }
                        }
                        Ok(EngineCommand::UpdateConfig(new_cfg)) => {
                            let audio_changed = new_cfg.loopback_audio != self.config.loopback_audio
                                || new_cfg.audio_mode != self.config.audio_mode
                                || new_cfg.audio_exclude != self.config.audio_exclude
                                || new_cfg.microphone != self.config.microphone
                                || new_cfg.mic_mode != self.config.mic_mode
                                || new_cfg.microphone_device != self.config.microphone_device;
                            self.config = *new_cfg;
                            self.refresh_rules();
                            session.set_buffer_duration(self.config.buffer_duration_100ns());
                            tracing::info!(
                                buffer_secs = self.config.buffer_secs,
                                capture_desktop = self.config.capture_desktop,
                                audio_changed,
                                "settings applied (codec, fps and bitrate apply to the next session)"
                            );
                            if self.config.capture_desktop != desktop {
                                switch_mode = true;
                                break 'session;
                            }
                            if !self.config.auto_detect_games && !self.config.capture_desktop {
                                break 'session;
                            }
                            if audio_changed {
                                restart = Some("audio settings changed".into());
                                break 'session;
                            }
                        }
                        Ok(EngineCommand::Detector(ev)) => match ev {
                            DetectorEvent::Stopped { exe, .. } => {
                                self.current_game = None;
                                if self.manual_recording {
                                    game_name = None;
                                    tracing::debug!(%exe, "game left the foreground; recording continues on the desktop");
                                } else if desktop {
                                    tracing::debug!(%exe, "game left the foreground; desktop capture continues");
                                } else {
                                    tracing::info!(%exe, "game left the foreground; stopping buffer");
                                    break 'session;
                                }
                            }
                            DetectorEvent::Started(g) => {
                                self.current_game = Some(g.clone());
                                self.check_game_elevation(&g);
                                if !desktop {
                                    tracing::info!(exe = %g.exe, "foreground game changed; continuing buffer");
                                    game_name = Some(g.exe);
                                }
                            }
                            DetectorEvent::Warning(w) => tracing::warn!("{w}"),
                        },
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => {
                            self.shutting_down = true;
                            drop(session);
                            return SessionEnd::Stopped;
                        }
                    }
                }
                match session.tick() {
                    Ok(()) => {}
                    Err(TickError::Restart(reason)) => {
                        restart = Some(reason);
                        break 'session;
                    }
                    Err(TickError::Interrupted(reason)) => {
                        tracing::warn!(error = %reason, "capture interrupted");
                        let still_wanted = self.config.capture_desktop
                            || self.manual_recording
                            || (self.config.auto_detect_games && self.current_game.is_some());
                        if still_wanted {
                            // Restart automatically: a short capture or encoder
                            // fault must not leave the game open with no
                            // replay buffer. Warn at most once per 30 seconds.
                            let notify = self
                                .last_interrupt_notice
                                .map(|at| at.elapsed() >= Duration::from_secs(30))
                                .unwrap_or(true);
                            if notify {
                                self.notifier.notify(
                                    NoticeKind::Warning,
                                    "Capture interrupted",
                                    &format!("{reason}. Restarting the replay buffer."),
                                );
                                self.last_interrupt_notice = Some(Instant::now());
                            }
                            restart = Some(reason);
                            break 'session;
                        }
                        self.notifier.notify(
                            NoticeKind::Warning,
                            "Capture interrupted",
                            &format!("{reason}. The replay buffer stopped."),
                        );
                        break 'session;
                    }
                }
            }

            let frames = session.frames();
            tracing::info!(frames, "replay buffer stopped");
            drop(session);
            self.notifier.set_status("ringclip - ready");

            if let Some(reason) = restart {
                tracing::info!(%reason, "restarting capture session");
                self.notifier
                    .set_status(&format!("ringclip - restarting capture ({reason})"));
                restarted = true;
                // Back off when sessions fail right away; reset the delay
                // after a session that ran for a while.
                if session_started.elapsed() < Duration::from_secs(5) {
                    std::thread::sleep(Duration::from_millis(restart_delay_ms));
                    restart_delay_ms = (restart_delay_ms * 2).min(3_000);
                } else {
                    restart_delay_ms = 300;
                    std::thread::sleep(Duration::from_millis(300));
                }
                continue;
            }
            return if switch_mode {
                SessionEnd::SwitchMode
            } else {
                SessionEnd::Stopped
            };
        }
    }
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    #[test]
    fn game_folder_names_are_readable() {
        assert_eq!(game_folder_name(None), "Desktop");
        assert_eq!(game_folder_name(Some("League of Legends.exe")), "League of Legends");
        assert_eq!(game_folder_name(Some("VALORANT-Win64-Shipping.exe")), "Valorant");
        assert_eq!(game_folder_name(Some("eldenring.exe")), "Elden Ring");
        assert_eq!(game_folder_name(Some("my_game.exe")), "My Game");
        assert_eq!(game_folder_name(Some("counter-strike 2.exe")), "Counter Strike 2");
    }

    #[test]
    fn game_slug_is_safe_for_file_names() {
        assert_eq!(game_slug(Some("eldenring.exe")).as_deref(), Some("eldenring"));
        assert_eq!(game_slug(Some("My Game.EXE")).as_deref(), Some("my_game"));
        assert_eq!(game_slug(Some("half-life 2.exe")).as_deref(), Some("half-life_2"));
        assert_eq!(game_slug(Some("a\\b/c*.exe")).as_deref(), Some("a_b_c"));
        assert_eq!(game_slug(Some(".exe")), None);
        assert_eq!(game_slug(None), None);
        let long = game_slug(Some("abcdefghijklmnopqrstuvwxyz0123456789.exe")).unwrap();
        assert!(long.len() <= 32);
    }
}

// ---------------------------------------------------------------------------
// Self test / benchmark session
// ---------------------------------------------------------------------------

fn process_stats() -> (f64, f64) {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    unsafe {
        let mut cpu_seconds = 0.0f64;
        let proc = GetCurrentProcess();
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        if GetProcessTimes(proc, &mut creation, &mut exit, &mut kernel, &mut user).is_ok() {
            let to_u64 = |ft: &FILETIME| ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
            cpu_seconds = (to_u64(&kernel) + to_u64(&user)) as f64 / 1e7;
        }
        let mut counters = PROCESS_MEMORY_COUNTERS {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        let _ = K32GetProcessMemoryInfo(proc, &mut counters, counters.cb);
        let peak_mb = counters.PeakWorkingSetSize as f64 / 1_048_576.0;
        (cpu_seconds, peak_mb)
    }
}

/// Runs a capture session for `seconds` without the tray UI and saves one
/// clip to `out_mp4`. Returns text report lines (also useful for benchmarks).
pub fn run_selftest(seconds: f64, out_mp4: &Path) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut cfg = Config {
        buffer_secs: 120,
        fps: 60,
        loopback_audio: true,
        microphone: false,
        auto_detect_games: false,
        ..Config::default()
    };
    cfg.normalize();
    let (cpu0, _) = process_stats();
    let wall = Instant::now();
    let mut session = match CaptureSession::start(&cfg, None, None) {
        Ok(s) => Some(s),
        Err(SessionError::NoHardware(msg)) => {
            lines.push(format!("ERROR: {msg}"));
            return lines;
        }
        Err(SessionError::Start(msg)) => {
            lines.push(format!("ERROR: {msg}"));
            return lines;
        }
    };
    if let Some(s) = &session {
        lines.push(format!("adapter: {}", s.adapter_name()));
        lines.push(format!("output: {}", s.output_name()));
        let vm0 = s.video_meta();
        lines.push(format!(
            "video: {} {}x{} @ {} fps, encoder: {}",
            vm0.codec.label(),
            vm0.width,
            vm0.height,
            vm0.fps,
            s.encoder_name()
        ));
    }
    let mut interruptions: Vec<String> = Vec::new();
    let mut frames_done: i64 = 0;
    while wall.elapsed().as_secs_f64() < seconds {
        let Some(s) = session.as_mut() else {
            break;
        };
        match s.tick() {
            Ok(()) => {}
            Err(TickError::Restart(reason)) => {
                interruptions.push(format!("session restarted: {reason}"));
                let frames_before = s.frames();
                frames_done += frames_before;
                lines.push(format!("restart after {frames_before} frames: {reason}"));
                session = None;
                match CaptureSession::start(&cfg, None, None) {
                    Ok(ns) => session = Some(ns),
                    Err(e) => {
                        interruptions.push(format!("restart failed: {e:?}"));
                        break;
                    }
                }
            }
            Err(TickError::Interrupted(reason)) => {
                interruptions.push(format!("interrupted: {reason}"));
                break;
            }
        }
    }
    let elapsed = wall.elapsed().as_secs_f64();
    let (cpu1, peak_mb) = process_stats();
    let Some(session) = session.as_ref() else {
        lines.push(format!("ERROR: no capture session ({})", interruptions.join("; ")));
        return lines;
    };
    let frames = frames_done + session.frames();
    let encoder_frames = frames;
    let vm = session.video_meta();
    let metas = session.audio_metas();
    let snapshot = session
        .ring()
        .lock()
        .map(|rb| rb.snapshot())
        .unwrap_or(None);
    let mut saved_bytes = 0u64;
    let mut saved_ms = 0u64;
    let mut ring_bytes = 0usize;
    let mut gops = 0usize;
    if let Ok(rb) = session.ring().lock() {
        ring_bytes = rb.total_bytes();
        gops = rb.gop_count();
    }
    match &snapshot {
        Some(snap) => {
            lines.push(format!(
                "buffered clip: {:.2} s, {} video frames, {} GOPs, {} audio frames (track0={}, track1={}), {:.2} MiB compressed",
                snap.duration_secs(),
                snap.video.len(),
                gops,
                snap.audio.iter().map(|a| a.len()).sum::<usize>(),
                snap.audio[0].len(),
                snap.audio[1].len(),
                snap.total_bytes() as f64 / 1_048_576.0
            ));
            match mux_snapshot(out_mp4, snap, vm, &metas) {
                Ok(summary) => {
                    saved_bytes = summary.bytes;
                    saved_ms = summary.movie_duration_ms;
                    lines.push(format!(
                        "saved: {} ({} bytes, {} ms, {} video samples, {} audio samples)",
                        out_mp4.display(),
                        summary.bytes,
                        summary.movie_duration_ms,
                        summary.video_samples,
                        summary.audio_samples
                    ));
                }
                Err(e) => lines.push(format!("ERROR saving clip: {e}")),
            }
        }
        None => lines.push("ERROR: ring buffer is empty (no key frame captured)".into()),
    }
    for (t, m) in metas.tracks.iter().enumerate() {
        if let Some(m) = m {
            lines.push(format!(
                "audio track {t}: {} Hz, {} ch, {:?}, asc {} bytes, device {}",
                m.format.sample_rate,
                m.format.channels,
                m.format.kind,
                m.asc.len(),
                if m.device.is_empty() { "<unknown>" } else { m.device.as_str() }
            ));
        }
    }
    let cpu = (cpu1 - cpu0).max(0.0);
    let cpu_one_core = if elapsed > 0.0 { cpu / elapsed * 100.0 } else { 0.0 };
    lines.push(format!("frames submitted to encoder: {encoder_frames}"));
    lines.push(format!("wall time: {elapsed:.2} s, achieved: {:.2} fps", frames as f64 / elapsed.max(0.001)));
    lines.push(format!(
        "CPU time: {cpu:.3} s ({cpu_one_core:.2}% of one core; divide by logical cores for Task Manager style %)"
    ));
    lines.push(format!("peak working set: {peak_mb:.1} MiB (ring: {:.1} MiB)", ring_bytes as f64 / 1_048_576.0));
    lines.push(format!("mp4: {saved_bytes} bytes, {saved_ms} ms"));
    for i in &interruptions {
        lines.push(format!("note: {i}"));
    }
    lines
}
