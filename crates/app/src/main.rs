//! ringclip: lightweight Windows 10/11 game clipping with a compressed
//! hardware-encoded replay ring buffer in RAM.
//!
//! Run without arguments for the system tray application. See `--help`.

#![windows_subsystem = "windows"]

mod diag;
mod engine;
mod update;

use engine::EngineCommand;
use ringclip_core::config::{default_config_path, Config};
use ringclip_detector::{DetectorEvent, GameMonitor, GameRules};
use ringclip_ui::{MenuAction, NoticeKind, Notifier, TrayApp, UiCallbacks};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = match args.first().map(String::as_str) {
        Some("--diagnose") => {
            init_logging();
            diag::run_diagnose(args.get(1).map(String::as_str))
        }
        Some("--selftest") => {
            init_logging();
            let seconds = args.get(1).and_then(|s| s.parse::<f64>().ok()).unwrap_or(5.0);
            let out = args.get(2).map(String::as_str).unwrap_or("ringclip-selftest.mp4");
            diag::run_selftest(seconds, out, args.get(3).map(String::as_str))
        }
        Some("--help") | Some("-h") => {
            init_logging();
            diag::run_help(args.get(1).map(String::as_str))
        }
        _ => {
            run_tray();
            0
        }
    };
    std::process::exit(code);
}

fn init_logging() {
    let dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("ringclip")
        .join("logs");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("ringclip.log");
    // Rotate by truncation when the log grows beyond 4 MiB.
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 4 * 1024 * 1024 {
            let _ = std::fs::remove_file(&path);
        }
    }
    if let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(std::sync::Mutex::new(file))
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
    }
}

/// Holds the single-instance mutex for the lifetime of the tray app.
struct InstanceGuard(Option<windows::Win32::Foundation::HANDLE>);

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0 {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(handle);
            }
        }
    }
}

/// Creates the named mutex. Returns `None` when another ringclip tray app
/// already owns it.
fn single_instance_guard() -> Option<InstanceGuard> {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::core::w;
    // Retry a few times: after an in-place update the previous process may
    // not have released the mutex yet when this process first checks.
    for _ in 0..20 {
        unsafe {
            match CreateMutexW(None, false, w!("Local\\ringclip-single-instance")) {
                Ok(handle) => {
                    if GetLastError() == ERROR_ALREADY_EXISTS {
                        let _ = windows::Win32::Foundation::CloseHandle(handle);
                    } else {
                        return Some(InstanceGuard(Some(handle)));
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "cannot create the single-instance mutex; continuing");
                    return Some(InstanceGuard(None));
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    None
}

/// Finds the newest `.mp4` clip inside `dir` or one of its immediate subfolders.
fn newest_clip_in(dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    let mut check_dir = |folder: &Path| {
        let Ok(entries) = std::fs::read_dir(folder) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let is_mp4 = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("mp4"));
            if !is_mp4 {
                continue;
            }
            let modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().is_none_or(|(t, _)| modified > *t) {
                best = Some((modified, path));
            }
        }
    };
    check_dir(dir);
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let sub = entry.path();
            if sub.is_dir() {
                check_dir(&sub);
            }
        }
    }
    best.map(|(_, path)| path)
}

/// Opens a file or folder with its default Windows handler.
fn open_path(path: &Path) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, w};
    let text: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    unsafe {
        let res = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(text.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        if res.0 as isize <= 32 {
            tracing::warn!(path = %path.display(), "cannot open path with ShellExecuteW");
        }
    }
}

fn run_tray() {
    init_logging();
    let updated_to = update::prepare_startup();
    let _guard = match single_instance_guard() {
        Some(guard) => guard,
        None => {
            let activated = ringclip_ui::activate_running_instance();
            tracing::info!(activated, "another ringclip instance is running; exiting");
            if !activated {
                show_fatal("ringclip is already running in the system tray.");
            }
            return;
        }
    };
    let config_path = default_config_path();
    let config = Config::load(&config_path);
    tracing::info!(
        config = %config_path.display(),
        elevated = ringclip_core::is_self_elevated(),
        "ringclip starting"
    );

    let rules = Arc::new(RwLock::new(GameRules::from_config(&config)));
    let shared_config = Arc::new(RwLock::new(config.clone()));
    let last_clip: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
    let (tx, rx) = channel::<EngineCommand>();
    let notifier_cell: Arc<OnceLock<Notifier>> = Arc::new(OnceLock::new());

    let mut callbacks = UiCallbacks::default();
    {
        let tx = tx.clone();
        callbacks.on_hotkey = Box::new(move || {
            tracing::info!("hotkey pressed: save clip");
            let _ = tx.send(EngineCommand::Flush);
        });
    }
    {
        let tx = tx.clone();
        callbacks.on_record_hotkey = Box::new(move || {
            tracing::info!("hotkey pressed: start/stop recording");
            let _ = tx.send(EngineCommand::ToggleRecording);
        });
    }
    {
        let tx = tx.clone();
        let cell = notifier_cell.clone();
        let cfg = shared_config.clone();
        let last = last_clip.clone();
        callbacks.on_menu = Box::new(move |action| match action {
            MenuAction::SaveClip => {
                let _ = tx.send(EngineCommand::Flush);
            }
            MenuAction::ToggleRecording => {
                let _ = tx.send(EngineCommand::ToggleRecording);
            }
            MenuAction::OpenClipsFolder => {
                let dir = cfg.read().map(|c| c.output_path()).unwrap_or_default();
                if let Err(e) = std::fs::create_dir_all(&dir) {
                    tracing::warn!(error = %e, path = %dir.display(), "cannot create clips folder");
                }
                open_path(&dir);
            }
            MenuAction::PlayLastClip => {
                let path = last
                    .lock()
                    .map(|slot| slot.clone())
                    .unwrap_or_else(|p| p.into_inner().clone())
                    .filter(|p| p.exists())
                    .or_else(|| {
                        let dir = cfg.read().map(|c| c.output_path()).unwrap_or_default();
                        newest_clip_in(&dir)
                    });
                match path {
                    Some(path) => open_path(&path),
                    None => {
                        if let Some(n) = cell.get() {
                            n.notify(NoticeKind::Info, "ringclip", "No clip has been saved yet.");
                        }
                    }
                }
            }
            MenuAction::CheckUpdates => {
                let repo = cfg
                    .read()
                    .map(|c| update::update_repo(&c.update_repo))
                    .unwrap_or_default();
                if repo.is_empty() {
                    if let Some(n) = cell.get() {
                        n.notify(
                            NoticeKind::Info,
                            "ringclip",
                            "Updates are off: no GitHub repository is set.",
                        );
                    }
                } else if let Some(n) = cell.get() {
                    update::spawn_check(repo, true, n.clone(), tx.clone());
                }
            }
            MenuAction::RestartAsAdmin => match relaunch_as_admin() {
                Ok(()) => {
                    tracing::info!("restarting as administrator");
                    let _ = tx.send(EngineCommand::Shutdown);
                    if let Some(n) = cell.get() {
                        n.quit();
                    }
                }
                Err(msg) => {
                    tracing::warn!(error = %msg, "cannot restart as administrator");
                    if let Some(n) = cell.get() {
                        n.notify(
                            NoticeKind::Warning,
                            "ringclip",
                            &format!("Could not restart as administrator: {msg}"),
                        );
                    }
                }
            },
            MenuAction::Exit => {
                let _ = tx.send(EngineCommand::Shutdown);
                if let Some(n) = cell.get() {
                    n.quit();
                }
            }
            // The clip menu is opened by the UI crate itself.
            MenuAction::OpenMenu | MenuAction::OpenSettings => {}
        });
    }
    {
        let config_path = config_path.clone();
        let tx = tx.clone();
        let rules = rules.clone();
        let shared = shared_config.clone();
        callbacks.on_save_settings = Box::new(move |new_cfg: Config| {
            new_cfg
                .save(&config_path)
                .map_err(|e| format!("cannot write {}: {e}", config_path.display()))?;
            if let Ok(mut r) = rules.write() {
                *r = GameRules::from_config(&new_cfg);
            }
            if let Ok(mut c) = shared.write() {
                *c = new_cfg.clone();
            }
            let _ = tx.send(EngineCommand::UpdateConfig(Box::new(new_cfg)));
            tracing::info!(config = %config_path.display(), "settings saved");
            Ok(())
        });
    }

    let mut app = match TrayApp::new(config.clone(), callbacks) {
        Ok(app) => app,
        Err(e) => {
            tracing::error!("cannot start tray UI: {e}");
            show_fatal(&format!("ringclip cannot start its tray icon:\n{e}"));
            return;
        }
    };
    let notifier = app.notifier();
    let _ = notifier_cell.set(notifier.clone());
    notifier.set_status("ringclip - ready");

    // Confirm to the user that the update finished and the new version runs.
    if let Some(tag) = &updated_to {
        let version = tag.trim_start_matches(['v', 'V']);
        tracing::info!(version, "started after an update");
        notifier.notify(
            NoticeKind::Info,
            "ringclip updated",
            &format!("You are now running version {version}."),
        );
    }

    // Engine thread.
    let engine_handle = engine::spawn(
        config.clone(),
        rx,
        notifier.clone(),
        rules.clone(),
        last_clip.clone(),
    );

    // Detector thread, bridged into the engine command channel.
    let (det_tx, det_rx) = channel::<DetectorEvent>();
    let bridge_tx = tx.clone();
    let bridge = std::thread::Builder::new()
        .name("ringclip-detector-bridge".into())
        .spawn(move || {
            while let Ok(ev) = det_rx.recv() {
                if bridge_tx.send(EngineCommand::Detector(ev)).is_err() {
                    break;
                }
            }
        })
        .ok();
    let mut monitor = GameMonitor::start(rules.clone(), det_tx);

    if !config.auto_detect_games && !config.capture_desktop {
        notifier.set_status("ringclip - automatic game detection is off");
    }

    // Automatic update check on startup, when a GitHub repository is set.
    // Skip it right after an update, because the new version is the latest.
    let update_repo = update::update_repo(&config.update_repo);
    if !update_repo.is_empty() && updated_to.is_none() {
        tracing::info!(repo = %update_repo, "checking for updates");
        update::spawn_check(update_repo, false, notifier.clone(), tx.clone());
    }

    // Trim startup-only committed pages before sitting idle in the system tray.
    unsafe {
        let _ = windows::Win32::System::ProcessStatus::K32EmptyWorkingSet(
            windows::Win32::System::Threading::GetCurrentProcess(),
        );
    }

    // Blocks until Exit / tray close.
    app.run();
    tracing::info!("UI loop ended; stopping engine");
    monitor.stop();

    // Make sure the engine stops even if Exit was not the trigger.
    let _ = tx.send(EngineCommand::Shutdown);
    drop(tx);
    let _ = engine_handle.join();
    // Engine is stopped; its receiver is dropped, so the bridge thread exits
    // once the detector sender is gone (dropped with monitor above).
    det_tx_closed();
    if let Some(b) = bridge {
        let _ = b.join();
    }
    std::thread::sleep(Duration::from_millis(50));
    let _ = app;
    tracing::info!("ringclip exited");
}

/// Placeholder to keep the detector sender owned by `monitor` only.
fn det_tx_closed() {}

/// Relaunches the current executable elevated via UAC, passing `--wait-pid`
/// so the new process waits for this instance to exit cleanly.
fn relaunch_as_admin() -> Result<(), String> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::{PCWSTR, w};
    let exe = std::env::current_exe().map_err(|e| format!("cannot find current exe: {e}"))?;
    let exe_w: Vec<u16> = exe.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let params = format!("--wait-pid {}", std::process::id());
    let params_w: Vec<u16> = params.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let res = ShellExecuteW(
            None,
            w!("runas"),
            PCWSTR(exe_w.as_ptr()),
            PCWSTR(params_w.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        if res.0 as isize <= 32 {
            Err("UAC prompt was cancelled or blocked".into())
        } else {
            Ok(())
        }
    }
}

fn show_fatal(message: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows::core::PCWSTR;
    let text: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    let caption: Vec<u16> = "ringclip".encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(caption.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}
