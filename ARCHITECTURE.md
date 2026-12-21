# System Architecture
**Purpose:** High-level pipeline and module boundaries.
**Priority:** Essential
**Depends on:** REQUIREMENTS.md

## Confirmed
- **Pipeline:** `DXGI Desktop Duplication` -> `GPU Texture` -> `Media Foundation Hardware Encoder` -> `RAM Ring Buffer` -> `MP4 Muxer (on Alt+X)`.
- **Audio Pipeline:** `WASAPI Loopback + Mic` -> `AAC Hardware/MF Encoder` -> `RAM Ring Buffer` (synced via QPC timestamps).
- **Control Plane:** `Game Detector` (`SetWinEventHook`) starts/stops capture; `Tray UI` manages config and hotkey.

## Assumptions (change if wrong)
- Windows Media Foundation `SinkWriter` or a pure-Rust MP4 muxer handles final `.mp4` assembly.

## Details
- Keep GPU textures on-device until encoded; copy only compressed NALUs into the RAM ring buffer.
- Evict oldest GOPs cleanly when the ring buffer exceeds the configured duration.

## Open Questions
- None.