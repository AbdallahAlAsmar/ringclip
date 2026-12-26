<div align="center">

# ringclip

**Lightweight game clipping for Windows 10 and 11.**

Press one hotkey to save the last 30 seconds to 5 minutes of gameplay as an `.mp4` file.

[![License](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/platform-Windows%2010%20%7C%2011-0078D6.svg)](#requirements)
[![Rust](https://img.shields.io/badge/built%20with-Rust-orange.svg)](https://www.rust-lang.org)

</div>

![ringclip settings window](docs/settings.png)

## Features

- **Replay buffer in RAM:** keep the last 30 seconds, 60 seconds, 90 seconds, 2 minutes, 3 minutes or 5 minutes ready at all times.
- **One hotkey:** press `Alt+X` (or your own hotkey) to save the buffer as an `.mp4` file in your Videos folder.
- **Hardware video encoding:** H.264 or HEVC on your GPU (NVIDIA NVENC, Intel Quick Sync or AMD AMF). ringclip never falls back to CPU encoding.
- **Automatic game detection:** starts and stops the buffer when a game is in the foreground. Includes a game allowlist and a blocklist.
- **Desktop capture:** optional mode that keeps the buffer running at all times, with or without a game.
- **Audio:** system sound or game-only sound, plus an optional microphone mixed into one playable track (or on a separate labeled track).
- **Lightweight:** one ~2.2 MB `.exe`, no installer, plain Win32 tray app (~2.2% of one core / ~36 MB peak RAM during 60 fps hardware capture).
- **Auto-update:** checks GitHub Releases on startup, shows progress, verifies SHA-256, swaps in place, restarts, and cleans up old/temp files.

## Requirements

- Windows 10 or Windows 11 (64-bit)
- A GPU with a hardware H.264 encoder: NVIDIA NVENC, Intel Quick Sync or AMD AMF. HEVC needs GPU support too.
- No external tools. ringclip uses DXGI and Media Foundation directly.

## Download

1. Open the [Releases](../../releases/latest) page.
2. Download `ringclip.exe`.
3. Run `ringclip.exe`. It starts in the system tray. No installer is needed.

> [!NOTE]
> The `.exe` is not code-signed yet. Windows SmartScreen may ask for confirmation the first time. Choose **More info** then **Run anyway**.

### Check the file

Release notes for v0.2.6 and newer show the SHA-256 hash of `ringclip.exe`. Release notes for older versions do not show it. Compare the hash with your download. Open PowerShell in the folder that holds `ringclip.exe` and run:

```powershell
Get-FileHash .\ringclip.exe -Algorithm SHA256
```

The `Hash` value must match the hash in the release note. If it does not match, delete the file and download it again from the Releases page.

### Antivirus false positives

Some antivirus products flag `ringclip.exe` as a virus. This is a false positive. GitHub Actions builds the file from the source code in this repository, and the file is not packed or changed after the build. Scanners react to what the app does: a global keyboard hook for the hotkey, a start-with-Windows entry, and an update that downloads a new `.exe`. Malware uses the same actions, so scanners cannot tell early. The file is also not code-signed yet, so it has no trusted publisher.

If your antivirus flags the file:

1. Check the SHA-256 hash (see above). If it matches, the file is the one from the release.
2. Report it to Microsoft as a false positive: <https://www.microsoft.com/en-us/wdsi/filesubmission>. Choose **File**, upload `ringclip.exe`, and select **Incorrectly detected as malware**.
3. Add an exclusion for `ringclip.exe` in your antivirus product until the vendor corrects the detection.
4. You can also [build from source](#build-from-source) and run your own `target\release\ringclip.exe`.

## Usage

- Press **Alt+X** to save the last part of the replay buffer as `ringclip_<app>_<date>_<time>.mp4`.
- Left-click the tray icon to open settings. Right-click to open the tray menu: **Save clip now**, **Start/stop recording**, **Open clips folder**, **Play last clip**, **Clip menu**, **Settings...**, **Check for updates...**, **Exit**.
- Press **Alt+Z** (or your own clip menu hotkey) to open the clip menu over a game. It includes game filter pills, paged clip browsing, and **Save clip**, **Record**, **Folder** and **Settings** buttons.
- Click a clip row to play it inside the menu with YouTube-style on-video controls: seek bar (click or drag with hover timestamp), **Prev**, **Play/Pause**, **Next**, **Mute**, draggable volume slider, **Clips**, **Open**, **Folder** and **Fullscreen**. Clicking the video toggles play/pause, and controls auto-hide while playing until you move the mouse.
- **Settings** in the clip menu opens all four settings tabs directly inside the menu (**General**, **Clips**, **Audio**, **Games**) with no separate window — click a hotkey box to rebind, pick running apps with one click, adjust buffer length/codec/FPS/audio, and save immediately.
- In settings you can change the save clip hotkey, the record hotkey, the clip menu hotkey, replay buffer length, output folder, microphone, audio mode, app lists, desktop capture and start with Windows.
- The **Add app...** buttons show a list of open apps. You pick apps from the list, so no typing of `.exe` names is needed.

### Capture modes

- **Game capture (default):** the buffer runs while a game is in the foreground. A fullscreen game starts it automatically, or an app in the game allowlist starts it in a window.
- **Desktop capture:** tick **Capture the desktop at all times (no game needed)** in settings. The buffer then runs from startup and keeps running when you switch apps.

## Automatic updates

When you publish a new [Release](../../releases/latest), ringclip downloads `ringclip.exe` from that release, verifies its SHA-256 checksum against the release notes, replaces itself, restarts, and cleans up temporary files.

- Releases built by the GitHub workflow point to the repository that built them. No setting is needed.
- For local builds, set `"update_repo": "owner/ringclip"` in `config.json`, or build with the `RINGCLIP_UPDATE_REPO` environment variable.
- Use **Check for updates...** in the tray menu to check at any time. Live overlay toasts track every step (**Checking**, **Downloading %**, **Verifying**, **Installing**, and **Updated** after restart).
- After restarting into the new version and waiting for the previous process to exit, ringclip automatically deletes `ringclip.exe.old` and `%LOCALAPPDATA%\ringclip\update\ringclip-new.exe`.
- With no repository set, updates are off and ringclip makes no network request.

## Configuration

Settings are saved in `%APPDATA%\ringclip\config.json`. Logs are in `%LOCALAPPDATA%\ringclip\logs\ringclip.log`.

| Field | Default | Meaning |
| --- | --- | --- |
| `hotkey` | `Alt+X` | Global hotkey that saves a clip. |
| `record_hotkey` | `Alt+R` | Global hotkey that starts/stops manual recording. |
| `menu_hotkey` | `Alt+Z` | Global hotkey that opens the clip menu. |
| `buffer_secs` | `60` | Replay buffer length: 30, 60, 90, 120, 180 or 300. |
| `output_dir` | Videos folder | Folder for saved clips. |
| `codec` | `h264` | `h264` or `hevc`. |
| `fps` | `60` | Capture frame rate: 30 or 60. |
| `bitrate_kbps` | `0` | Video bitrate in kbit/s. `0` selects an automatic value. |
| `loopback_audio` | `true` | Record system audio. |
| `audio_mode` | `all` | `all`, `game_only` or `exclude`. |
| `audio_exclude` | `[]` | Apps left out of system audio in `exclude` mode. |
| `microphone` | `false` | Record the microphone. |
| `mic_mode` | `mix` | `mix` (combine with system audio) or `separate` (own labeled track). |
| `allowlist` / `blocklist` | `[]` | Apps that start or never start the buffer. |
| `memory_cap_mb` | `384` | Memory cap for the replay buffer in MiB. Grows with the buffer length. |
| `capture_desktop` | `false` | Keep the buffer running at all times. |
| `update_repo` | `""` | GitHub repository for updates, for example `owner/ringclip`. |

## Build from source

You need Rust 1.85 or newer with the MSVC toolchain.

```powershell
git clone https://github.com/AbdallahAlAsmar/ringclip.git
cd ringclip
cargo build --release
```

The program is `target/release/ringclip.exe`. Run the tests with:

```powershell
cargo test
```

### Publish a release

1. Push the repository to GitHub.
2. Change the version in `Cargo.toml` when needed.
3. Create and push a version tag:

```powershell
git tag v0.2.8
git push origin v0.2.8
```

The **Release** workflow tests, builds and publishes `ringclip.exe` to GitHub Releases. That file is also what the auto-update downloads.

## Command line

```text
ringclip                              start in the system tray
ringclip --diagnose [file]            write encoder, capture and audio diagnostics
ringclip --selftest <secs> <out.mp4>  capture, buffer and save a test clip
ringclip --help [file]                write this help
```

## Troubleshooting

- **"No hardware video encoder":** your GPU has no supported encoder for the selected codec. Try H.264 instead of HEVC. ringclip never falls back to CPU encoding.
- **No clip saved when you press the hotkey:** the replay buffer is not running. Start a game, add the app to the game allowlist, or turn on desktop capture.
- **Hotkey stops working inside an elevated game (e.g. League of Legends):** Windows blocks global hotkeys from standard apps when an administrator/elevated game has focus. Right-click the tray icon and choose **Restart as administrator** (ringclip also warns via toast when it detects an elevated game).
- **Hybrid laptops (`0x887A0004` / `DuplicateOutput` unsupported):** ringclip automatically falls back to `Windows.Graphics.Capture` (preferring an integrated GPU when available). If it still fails, set `ringclip.exe` to **Power saving** (integrated GPU) in Windows **Settings > System > Display > Graphics**.
- **Hybrid laptops:** if the display GPU has no encoder, ringclip copies frames to the other GPU (for example Intel Quick Sync) and encodes there.
- **Need help?** Run `ringclip --diagnose ringclip-diagnose.txt` and attach `ringclip-diagnose.txt` and `ringclip.log` to an issue.

## Project structure

| Crate | Role |
| --- | --- |
| `crates/app` | Tray binary, replay engine and GitHub updater. |
| `crates/capture` | DXGI Desktop Duplication capture with `Windows.Graphics.Capture` fallback. |
| `crates/encoder` | Hardware video encoding, BGRA to NV12 conversion, cross-GPU frame copy. |
| `crates/audio` | WASAPI loopback and microphone capture, mixing, AAC encoding. |
| `crates/muxer` | MP4 writer. |
| `crates/detector` | Foreground game detection. |
| `crates/ui` | Self-healing Win32 tray icon, toast overlay, `Alt+Z` clip menu/player and settings. |
| `crates/core` | Config, ring buffer, clock, hotkeys and autostart. |

## Contributing

Issues and pull requests are welcome. Keep changes small and focused. Run `cargo test` before you open a pull request.

## License

MIT. See [LICENSE](LICENSE).
