//! Game detection: foreground window monitoring with `SetWinEventHook`,
//! fullscreen heuristics and an allowlist/blocklist rule set.
//!
//! The decision logic ([`evaluate`]) is pure and unit-tested. The Win32 part
//! ([`GameMonitor`]) runs on its own thread, never blocks the hook callback
//! (the callback only posts a message) and falls back to polling if the hook
//! cannot be installed.

use ringclip_core::Config;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_SYSTEM_FOREGROUND, GetForegroundWindow, GetMessageW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, KillTimer, MSG, PM_REMOVE, PeekMessageW,
    PostThreadMessageW, SetTimer, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_QUIT,
    WM_TIMER,
};
use windows::core::PWSTR;

/// Name comparison rules for games.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GameRules {
    /// Process names that are always captured when in the foreground.
    /// An empty allowlist enables the fullscreen heuristic.
    pub allowlist: Vec<String>,
    /// Process names that are never captured.
    pub blocklist: Vec<String>,
}

impl GameRules {
    /// Builds rules from the user configuration.
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            allowlist: cfg.allowlist.clone(),
            blocklist: cfg.blocklist.clone(),
        }
    }
}

/// Snapshot of the current foreground window.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ForegroundInfo {
    /// Process id of the foreground window.
    pub pid: u32,
    /// Lower-case executable file name, for example `game.exe`.
    pub exe: String,
    /// Window title (may be empty).
    pub title: String,
    /// True when the window covers its whole monitor and is visible, not
    /// minimized and not cloaked.
    pub is_fullscreen: bool,
}

/// Why a foreground process was classified as a game.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerReason {
    /// Matched an entry in the allowlist.
    Allowlisted,
    /// Not allowlisted, allowlist is empty, and the window is fullscreen.
    Fullscreen,
}

/// A foreground process that should be captured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameMatch {
    /// Lower-case executable name.
    pub exe: String,
    /// Window title.
    pub title: String,
    /// Process id.
    pub pid: u32,
    /// Why it matched.
    pub reason: TriggerReason,
}

/// Events emitted by the monitor thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectorEvent {
    /// A game came to the foreground; start the replay buffer.
    Started(GameMatch),
    /// The captured game left the foreground; stop the replay buffer.
    Stopped { exe: String, pid: u32 },
    /// Non-fatal problem (for logging).
    Warning(String),
}

/// Normalizes a process name: basename, lower-case.
pub fn normalize_exe(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    base.trim().trim_matches('"').to_ascii_lowercase()
}

fn strip_exe(name: &str) -> &str {
    name.strip_suffix(".exe").unwrap_or(name)
}

fn list_matches(list: &[String], exe: &str) -> bool {
    let exe_short = strip_exe(exe);
    list.iter().any(|entry| {
        let e = normalize_exe(entry);
        if e.is_empty() {
            return false;
        }
        e == exe || strip_exe(&e) == exe_short
    })
}

/// Desktop shell / OS processes that are never treated as games by the
/// fullscreen heuristic. They can still be allowlisted explicitly.
const SHELL_PROCESSES: &[&str] = &[
    "explorer.exe",
    "searchhost.exe",
    "searchapp.exe",
    "searchui.exe",
    "startmenuexperiencehost.exe",
    "shellexperiencehost.exe",
    "lockapp.exe",
    "dwm.exe",
    "textinputhost.exe",
    "sihost.exe",
    "taskmgr.exe",
    "ringclip.exe",
];

fn is_shell_process(exe: &str) -> bool {
    SHELL_PROCESSES.contains(&exe)
}

/// Decides whether the foreground window should be captured.
///
/// Rules, in order:
/// 1. The process is in the blocklist: never capture (blocklist wins over
///    everything, including the allowlist).
/// 2. The process is in the allowlist: capture (`TriggerReason::Allowlisted`).
/// 3. The allowlist is not empty: do not capture unlisted processes.
/// 4. The window is fullscreen and the process is not a desktop shell process:
///    capture (`TriggerReason::Fullscreen`).
pub fn evaluate(rules: &GameRules, fg: &ForegroundInfo) -> Option<GameMatch> {
    let exe = normalize_exe(&fg.exe);
    if exe.is_empty() {
        return None;
    }
    if list_matches(&rules.blocklist, &exe) {
        return None;
    }
    if list_matches(&rules.allowlist, &exe) {
        return Some(GameMatch {
            exe,
            title: fg.title.clone(),
            pid: fg.pid,
            reason: TriggerReason::Allowlisted,
        });
    }
    if !rules.allowlist.iter().any(|e| !e.trim().is_empty())
        && fg.is_fullscreen
        && !is_shell_process(&exe)
    {
        return Some(GameMatch {
            exe,
            title: fg.title.clone(),
            pid: fg.pid,
            reason: TriggerReason::Fullscreen,
        });
    }
    None
}

// ---------------------------------------------------------------------------
// Win32 monitor thread
// ---------------------------------------------------------------------------

static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
const WM_APP_FOREGROUND: u32 = 0x8000 + 0x41;

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    _event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _dwms_event_time: u32,
) {
    let tid = HOOK_THREAD_ID.load(Ordering::Relaxed);
    if tid != 0 {
        // The callback must return quickly; the monitor thread evaluates.
        let _ = unsafe { PostThreadMessageW(tid, WM_APP_FOREGROUND, WPARAM(0), LPARAM(0)) };
    }
}

/// Foreground monitor thread handle.
pub struct GameMonitor {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl GameMonitor {
    /// Starts the monitor thread. The hook callback wakes the thread within
    /// one poll tick; a 400 ms timer re-evaluates the foreground window even
    /// without events (fullscreen state can change without a foreground event).
    pub fn start(rules: Arc<RwLock<GameRules>>, events: Sender<DetectorEvent>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let thread = std::thread::Builder::new()
            .name("ringclip-detector".into())
            .spawn(move || monitor_thread(rules, events, stop_thread))
            .ok();
        Self { stop, thread }
    }

    /// Stops the monitor thread and waits for it.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let tid = HOOK_THREAD_ID.load(Ordering::SeqCst);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for GameMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn monitor_thread(
    rules: Arc<RwLock<GameRules>>,
    events: Sender<DetectorEvent>,
    stop: Arc<AtomicBool>,
) {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_MULTITHREADED,
        );
    }
    // Create the thread message queue before publishing HOOK_THREAD_ID so
    // `GameMonitor::stop()` never races `PostThreadMessageW(WM_QUIT)`.
    let mut msg = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE);
    }
    let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    HOOK_THREAD_ID.store(tid, Ordering::SeqCst);
    if stop.load(Ordering::SeqCst) {
        HOOK_THREAD_ID.store(0, Ordering::SeqCst);
        return;
    }

    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook.is_invalid() {
        let _ = events.send(DetectorEvent::Warning(
            "SetWinEventHook failed; using foreground polling only".into(),
        ));
        tracing::warn!("SetWinEventHook(EVENT_SYSTEM_FOREGROUND) failed; polling only");
    }

    let mut current: Option<GameMatch> = None;
    let mut last_hwnd: isize = 0;
    let mut last_fg: Option<ForegroundInfo> = None;
    let mut evaluate_now = |current: &mut Option<GameMatch>, from_timer: bool| {
        let rules_now = rules.read().map(|r| r.clone()).unwrap_or_default();
        let has_allowlist = rules_now.allowlist.iter().any(|e| !e.trim().is_empty());
        let hwnd = unsafe { GetForegroundWindow() };
        let hwnd_raw = hwnd.0 as isize;
        let same_hwnd = hwnd_raw != 0 && hwnd_raw == last_hwnd;
        // When an explicit allowlist is active, fullscreen state is unused, so
        // timer ticks with an unchanged foreground window are pure no-ops.
        if from_timer && has_allowlist && same_hwnd {
            return;
        }
        let fg = if from_timer && same_hwnd {
            if let Some(cached) = last_fg.as_mut() {
                cached.is_fullscreen = is_fullscreen(hwnd);
                Some(cached.clone())
            } else {
                foreground_info()
            }
        } else {
            foreground_info()
        };
        last_hwnd = hwnd_raw;
        last_fg = fg.clone();
        let decision = fg.as_ref().and_then(|info| evaluate(&rules_now, info));
        match (&*current, decision) {
            (None, Some(m)) => {
                tracing::info!(exe = %m.exe, title = %m.title, ?m.reason, "game detected");
                let _ = events.send(DetectorEvent::Started(m.clone()));
                *current = Some(m);
            }
            (Some(old), Some(new)) => {
                if old.exe != new.exe || old.pid != new.pid || old.title != new.title {
                    tracing::info!(exe = %new.exe, title = %new.title, ?new.reason, "game changed");
                    let _ = events.send(DetectorEvent::Started(new.clone()));
                    *current = Some(new);
                }
            }
            (Some(old), None) => {
                let _ = events.send(DetectorEvent::Stopped {
                    exe: old.exe.clone(),
                    pid: old.pid,
                });
                tracing::info!(exe = %old.exe, "game left the foreground");
                *current = None;
            }
            (None, None) => {}
        }
    };

    // Initial check before blocking on GetMessageW.
    if !stop.load(Ordering::SeqCst) {
        evaluate_now(&mut current, false);
    }
    // Wake every 400 ms only as a fallback for fullscreen changes without a
    // foreground switch; `SetWinEventHook` wakes `GetMessageW` immediately.
    let timer_id = unsafe { SetTimer(None, 0, 400, None) };
    while !stop.load(Ordering::SeqCst) {
        let mut m = MSG::default();
        let res = unsafe { GetMessageW(&mut m, None, 0, 0) };
        if !res.as_bool() || m.message == WM_QUIT {
            break;
        }
        if m.message == WM_APP_FOREGROUND {
            evaluate_now(&mut current, false);
        } else if m.message == WM_TIMER {
            evaluate_now(&mut current, true);
        }
    }
    if timer_id != 0 {
        unsafe {
            let _ = KillTimer(None, timer_id);
        }
    }

    if !hook.is_invalid() {
        unsafe {
            let _ = UnhookWinEvent(hook);
        }
    }
    HOOK_THREAD_ID.store(0, Ordering::SeqCst);
}

/// Reads the current foreground window information (process, title, fullscreen).
pub fn foreground_info() -> Option<ForegroundInfo> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let exe = process_exe(pid).unwrap_or_default();
        let mut title_buf = [0u16; 512];
        let title_len = GetWindowTextW(hwnd, &mut title_buf).max(0) as usize;
        let title = String::from_utf16_lossy(&title_buf[..title_len.min(title_buf.len())]);
        Some(ForegroundInfo {
            pid,
            exe,
            title,
            is_fullscreen: is_fullscreen(hwnd),
        })
    }
}

fn process_exe(pid: u32) -> Option<String> {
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

fn is_fullscreen(hwnd: HWND) -> bool {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
        // Cloaked windows (other virtual desktops, suspended UWP) are not visible.
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return false;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return false;
        }
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return false;
        }
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if monitor.0.is_null() {
            return false;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return false;
        }
        let mon = info.rcMonitor;
        rect.left <= mon.left
            && rect.top <= mon.top
            && rect.right >= mon.right
            && rect.bottom >= mon.bottom
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fg(exe: &str, fullscreen: bool) -> ForegroundInfo {
        ForegroundInfo {
            pid: 4242,
            exe: exe.into(),
            title: "Test Window".into(),
            is_fullscreen: fullscreen,
        }
    }

    #[test]
    fn empty_allowlist_uses_fullscreen_heuristic() {
        let rules = GameRules::default();
        let m = evaluate(&rules, &fg("game.exe", true)).expect("fullscreen game");
        assert_eq!(m.reason, TriggerReason::Fullscreen);
        assert_eq!(m.exe, "game.exe");
        assert_eq!(m.pid, 4242);
        assert!(evaluate(&rules, &fg("game.exe", false)).is_none());
    }

    #[test]
    fn shell_processes_are_not_games_by_heuristic() {
        let rules = GameRules::default();
        for exe in ["explorer.exe", "SearchHost.exe", "dwm.exe", "ringclip.exe"] {
            assert!(evaluate(&rules, &fg(exe, true)).is_none(), "{exe}");
        }
        // But an explicit allowlist entry overrides the shell exclusion.
        let rules = GameRules { allowlist: vec!["explorer.exe".into()], blocklist: vec![] };
        assert!(evaluate(&rules, &fg("explorer.exe", false)).is_some());
    }

    #[test]
    fn allowlist_captures_even_windowed_and_ignores_other_processes() {
        let rules = GameRules {
            allowlist: vec!["Game.EXE".into(), "eldenring".into()],
            blocklist: vec![],
        };
        assert_eq!(
            evaluate(&rules, &fg("game.exe", false)).map(|m| m.reason),
            Some(TriggerReason::Allowlisted)
        );
        // Entry without .exe also matches "eldenring.exe".
        assert!(evaluate(&rules, &fg("eldenring.exe", false)).is_some());
        // Fullscreen unlisted process is not captured when an allowlist is set.
        assert!(evaluate(&rules, &fg("other.exe", true)).is_none());
    }

    #[test]
    fn blocklist_wins_over_allowlist_and_heuristic() {
        let rules = GameRules {
            allowlist: vec!["game.exe".into()],
            blocklist: vec!["GAME.exe".into()],
        };
        assert!(evaluate(&rules, &fg("game.exe", true)).is_none());

        let rules = GameRules { allowlist: vec![], blocklist: vec!["browser.exe".into()] };
        assert!(evaluate(&rules, &fg("browser.exe", true)).is_none());
        assert!(evaluate(&rules, &fg("game.exe", true)).is_some());
    }

    #[test]
    fn paths_are_normalized_to_basenames() {
        assert_eq!(normalize_exe(r"C:\Games\My Game\Game.EXE"), "game.exe");
        assert_eq!(normalize_exe("  \"game.exe\" "), "game.exe");
        let rules = GameRules { allowlist: vec!["C:\\Games\\game.exe".into()], blocklist: vec![] };
        assert!(evaluate(&rules, &fg("game.exe", false)).is_some());
        // Empty process name never matches.
        assert!(evaluate(&GameRules::default(), &ForegroundInfo { pid: 1, exe: String::new(), title: String::new(), is_fullscreen: true }).is_none());
    }

    #[test]
    fn rules_from_config_copy_lists() {
        let cfg = Config {
            allowlist: vec!["a.exe".into()],
            blocklist: vec!["b.exe".into()],
            ..Config::default()
        };
        let rules = GameRules::from_config(&cfg);
        assert_eq!(rules.allowlist, vec!["a.exe".to_string()]);
        assert_eq!(rules.blocklist, vec!["b.exe".to_string()]);
    }
}
