# AGENTS.md
**Purpose:** Agent rules and execution workflow for freebuff on the Rust game-clipping app.
**Priority:** Essential
**Depends on:** REQUIREMENTS.md, ARCHITECTURE.md

## Confirmed
- Target AI: freebuff.
- Target OS: Windows 10/11 only.
- Language: Rust (latest stable) using `windows` crate.
- No external `ffmpeg` processes; no CPU software encoding fallback.

## Assumptions (change if wrong)
- Target GPU has NVENC, AMF, or QSV hardware encoding.

## Details
- Read `REQUIREMENTS.md` and `ARCHITECTURE.md` before implementing.
- Keep modules decoupled: `detector`, `capture`, `encoder`, `audio`, `muxer`, `ui`.
- Use `tracing` for structured logging; never panic on transient DXGI `ACCESS_LOST` (reinitialize duplication).
- Verify every milestone with `cargo clippy --all-targets -- -D warnings` and `cargo test`.

## Open Questions
- None.