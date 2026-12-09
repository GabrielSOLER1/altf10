# altf10

A lightweight, always-on replay buffer for **Windows 10 / 11** written in **Rust**.
Press **Alt+F10** at any time to save the last **2m30 (150 seconds)** of your screen and audio to an MP4 in milliseconds — without an in-game overlay, background bloat, or FFmpeg.

Inspired by [veyzyn/bufferless](https://github.com/veyzyn/bufferless), redesigned with a focus on minimizing **GPU, CPU, and RAM** usage over longer replay windows (2m30+).

## Quick Install

- **1-click download:** [**`altf10.exe` (latest Windows x64)**](https://github.com/gabbackx/altf10/releases/download/latest/altf10.exe)
- Portable single `.exe` — no installer, no FFmpeg, no in-game overlay, and a built-in 1-click GitHub updater with **SHA-256 checksum verification** in the tray/Settings.
- **Portable mode & CLI flags:** place `portable` / `portable.txt` / `config.toml` next to `altf10.exe` (or pass `--portable`) to keep config & logs beside the executable. Supports `--save` (trigger save on running instance), `--paused` (start paused), and `--open-settings`.

## Key Features & Optimizations

- **Non-blocking async hardware AV1, HEVC (H.265) & H.264 + optional 10-bit (P010)** via Windows Media Foundation MFT (NVENC, AMD AMF, Intel QuickSync) with a **4-slot NV12/P010 surface pool** and wall-clock **VFR GOP keyframe pacing** — `Auto` picks HEVC with H.264 fallback, `AV1` unlocks 8th-gen hardware AV1 (RTX 40/50, RX 7000, Intel Arc), and optional 10-bit P010 eliminates color banding (with automatic 8-bit fallback). Supports up to **4K (`2160p`)** output.
- **Zero-`CopyResource` DXGI capture & GPU thread priority `-7`** — skips the extra GPU copy when the cursor is hidden, performs lazy VRAM cleanup, and lowers capture/encode D3D11 GPU priority (`-7`) to preserve **Hardware: Independent Flip** and **VRR / G-Sync** in games.
- **Precompiled DXBC GPU cursor shader with 64×64 patch backing** — HLSL cursor quad (`cursor_shader.hlsl`) compiled at build time into DXBC with zero runtime `d3dcompiler_47.dll` dependency, zero `Map(READ)` CPU readback stalls, and a compact **64×64 cursor patch** texture instead of a full-frame backup for minimal VRAM use (supports color, masked-color XOR, and monochrome cursors).
- **Accurate BT.709 color & stretched 4:3 support** — embeds ISO BMFF `colr` (`nclx` BT.709) + Media Foundation VUI color metadata, and keeps stretched fullscreen resolutions (e.g. 1280×960 stretched) at native aspect ratio without resetting the replay buffer on Alt+Tab.
- **Exact MP4 A/V sync (`edts`/`elst`) & upgraded pure-Rust Lossless Trim** — aligns video and audio timelines sample-accurately via ISO BMFF `edts`/`elst` edit lists, and includes an instant (~10 ms) zero-re-encode **Lossless Trim** window (`src/trim.rs`) with a keyboard-navigable timeline, **keyframe ticks** & snapped start readout, **exact GOP byte estimator**, 1-click **Fit < 10 MB** for Discord, live Discord size badge (10 MB / 50 MB / 500 MB), and **Save As…**.
- **Zero-copy `Arc` ring snapshots, atomic saves & competitive thread priority** — 1 MiB `Arc<Vec<u8>>` ring chunks stream straight into `.mp4.tmp` then atomically rename to `.mp4` with **zero RAM spike**; video and EcoQoS save threads run at `BELOW_NORMAL` priority so games are never preempted, while audio stays `NORMAL` for glitch-free capture.
- **Extra global hotkeys & Short Clip bookmark** — in addition to `Alt+F10` (full replay), bind optional global hotkeys for **Short Clip** (`5–120s`, default `30s`), **Toggle Mic Mute**, and **Toggle Pause / Resume**.
- **VFR / Idle Frame Skipping, Auto-Pause & upgraded Games Only** — skips static frames, auto-pauses cleanly on `Win+L` / Sleep, optional *Games Only* mode (15s Alt+Tab grace period, **UWP / Xbox Game Pass** `ApplicationFrameHost` resolution, plus `games_include` / `games_exclude` lists in `config.toml`), manual **Pause** releasing 100% GPU & ring RAM (~5–10 MB idle, 0% GPU), and automatic primary-monitor tracking (`WM_DISPLAYCHANGE`) + drift-free 96-DPI scaling (`WM_DPICHANGED`).
- **Event-driven WASAPI audio + Hermite PI drift-locked resampler & Mic DSP** — follows default output/mic device changes (`IMMNotificationClient`) without emptying the buffer, uses a **cubic Hermite resampler with PI clock-drift tracking** for rock-solid A/V sync, records separate tracks (Mix / System / Mic), and applies a local `f32` **80 Hz Butterworth high-pass filter**, smooth **Noise Gate with hysteresis** (live 20 Hz VU threshold marker), and optional **Auto-Ducking** (attenuates system audio while speaking).
- **Live telemetry banner & bilingual FR/EN Windows 11 UI** — displays real-time actual FPS, real Mbps, and buffer RAM vs ceiling in a modular Settings UI (`src/settings/`), alongside dynamic System/Dark/Light theme switching, embedded `.ico` & `VERSIONINFO`, optional clipboard copy (`CF_HDROP`), smart game/Bureau folder detection, and 0 MB UI RAM when closed.

## Default Settings

| Setting | Default |
| --- | --- |
| Save replay hotkey | `Alt+F10` (+ optional Short Clip, Mic Mute, Pause hotkeys) |
| Replay / Short Clip length | `2m30` (`150s`) / Short Clip `30s` (`5–120s`) |
| Monitor | Auto-follow primary monitor |
| Codec | `Auto` (`HEVC` → fallback `H.264`, 8-bit) |
| Rate control | `VBR` (`12 Mbps`, GOP `2s`, `Balanced` quality) |
| Frame rate / Resolution | `60 fps` / `1080p` (up to `4K 2160p` / `Native`) |
| Mouse cursor | Enabled |
| Idle frame skip (VFR) | Enabled |
| Audio | System audio + Microphone (`AAC-LC` 48 kHz, 192 kbps) + separate tracks (Mix, System, Mic) |
| Microphone DSP | 80 Hz high-pass enabled, Noise Gate off (`-60 dBFS`), Auto-Ducking off |
| Output folder | `Videos\altf10\<Game or Bureau>\` (configurable in Settings) |
| Config & Logs | `%APPDATA%\altf10\config.toml` & `altf10.log` (or next to `.exe` in portable mode) |

## Building

### On Windows 10/11 (MSVC)
```powershell
cargo test
cargo build --release
```
The release binary is produced at `target\release\altf10.exe`.

### On macOS / Linux (Unit Tests & Windows Type-Checking)
Core modules (`audio_dsp`, `clock`, `config`, `logging`, `mux`, `nal`, `ring`, `trim`, `types`, `util_pure`) are platform-independent and tested natively:
```bash
cargo test
cargo check --all-targets --target x86_64-pc-windows-msvc
```

### CI Build
Push to GitHub to automatically run Clippy, unit tests, and build `altf10.exe` via [`.github/workflows/build.yml`](.github/workflows/build.yml).

## Project Architecture

```text
src/
├── main.rs            # Single-instance mutex, CLI flags (--save/--paused/--open-settings/--portable), PerMonitorV2 DPI
├── lib.rs             # Library root separating cross-platform & Windows modules
├── app.rs             # Win32 tray icon, global hotkeys, live tooltip, async EcoQoS clip save
├── settings/          # Modular Win32 settings (tabs, i18n, hotkey capture, 96-DPI layout) & lossless trim UI
├── pipeline.rs        # Video & audio worker thread lifecycle
├── capture.rs         # DXGI (primary, zero-CopyResource, GPU prio -7) + WGC fallback, VFR
├── cursor_gpu.rs      # Precompiled DXBC D3D11 cursor overlay with 64×64 patch backing (color, masked, monochrome XOR)
├── cursor_shader.hlsl # HLSL cursor quad shader compiled to DXBC at build time
├── encoder.rs         # Non-blocking async MF hardware MFT (4-slot NV12/P010 pool, AV1/HEVC/H.264, wall-clock VFR GOP)
├── audio.rs           # Event-driven WASAPI loopback + mic & AAC-LC MFT wiring
├── audio_dsp.rs       # Cross-platform Hermite resampler, PI drift controller, 80 Hz HPF, Noise Gate, Auto-Ducking
├── ring.rs            # Chunked 1 MiB slab ring buffer, GOP trimming, RAM cap
├── nal.rs             # Annex-B / OBU parser for H.264, HEVC & AV1
├── mux.rs             # Zero-dep ISO BMFF MP4 muxer (av01/hvc1/avc1/mp4a, edts/elst sync, faststart)
├── trim.rs            # Pure-Rust lossless MP4 trimmer & exact GOP byte estimator (zero re-encoding, edts/elst sync)
├── config.rs          # Zero-dep atomic TOML configuration, portable mode & RAM estimator
├── clock.rs           # Unified QPC 100-ns monotonic clock
├── types.rs           # Shared contracts across modules
├── util.rs            # Win32 tray icon renderer, autostart, UWP Games-Only detection, SHA-256 updater, Explorer reveal
├── util_pure.rs       # Cross-platform SHA-256, JSON/checksum parsing, chime WAV synth, path/title sanitization
└── logging.rs         # Lightweight local-time rotating file logger (.log -> .log.old)
```

## License

MIT
