# Requirements
**Purpose:** Functional and non-functional acceptance criteria.
**Priority:** Essential
**Depends on:** ARCHITECTURE.md

## Confirmed
- **Replay Buffer:** Compressed H.264/HEVC ring buffer in RAM supporting 30s, 60s, 90s, 120s, 3 minutes, and 5 minutes.
- **Desktop Capture:** Optional capture of the whole desktop at all times, with or without a game in the foreground.
- **Trigger:** Global hotkey (`Alt+X` default) flushes buffer to `.mp4` on disk.
- **Audio:** WASAPI loopback (game/system) + optional mic mixed into a single track by default (or on a separate labeled track).
- **Game Detection:** `SetWinEventHook` foreground monitor + fullscreen/DirectX heuristics + allowlist/blocklist.
- **UI:** System tray icon + minimal settings window (hotkey, duration, output folder, game list).
- **Performance Budgets (1080p60, 120s):** <1.5% CPU, <2% GPU Video Encode (0% 3D/Compute), <500 MB RAM.
- **Failure Mode:** Notify user via tray if no hardware encoder exists; never fall back to CPU.

## Assumptions (change if wrong)
- Output clips are saved as `.mp4` in the user's Videos folder by default.

## Open Questions
- None.