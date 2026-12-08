# altf10

A lightweight, always-on replay buffer for **Windows 10 / 11** written in **Rust**.
Press **Alt+F10** at any time to save the last **2m30 (150 seconds)** of your screen and audio to an MP4 in milliseconds — without an in-game overlay, background bloat, or FFmpeg.

Inspired by [veyzyn/bufferless](https://github.com/veyzyn/bufferless), redesigned with a focus on minimizing **GPU, CPU, and RAM** usage over longer replay windows (2m30+).

## Quick Install

- **1-click download:** [**`altf10.exe` (latest Windows x64)**](https://github.com/gabbackx/altf10/releases/download/latest/altf10.exe)
- Portable single `.exe` — no installer, no FFmpeg, no in-game overlay, and a built-in 1-click GitHub updater in the tray/Settings.

## Key Features & Optimizations

- **Hardware AV1, HEVC (H.265) & H.264 encoding + optional 10-bit (P010)** via Windows Media Foundation MFT (NVENC, AMD AMF, Intel QuickSync) — `Auto` picks HEVC with H.264 fallback, `AV1` unlocks 8th-gen hardware AV1 (RTX 40/50, RX 7000, Intel Arc), and optional 10-bit P010 eliminates color banding (with automatic 8-bit fallback).
- **Zero-`CopyResource` DXGI capture & GPU thread priority `-7`** — skips the extra GPU copy when the cursor is hidden, performs lazy VRAM cleanup, and lowers capture/encode D3D11 GPU priority (`-7`) to preserve **Hardware: Independent Flip** and **VRR / G-Sync** in games.
- **Precompiled DXBC GPU cursor shader** — HLSL cursor quad (`cursor_shader.hlsl`) compiled at build time into DXBC with zero runtime `d3dcompiler_47.dll` dependency and zero `Map(READ)` CPU readback stalls (supports color, masked-color XOR, and monochrome cursors).
- **Accurate BT.709 color & stretched 4:3 support** — embeds ISO BMFF `colr` (`nclx` BT.709) + Media Foundation VUI color metadata, and keeps stretched fullscreen resolutions (e.g. 1280×960 stretched) at native aspect ratio without resetting the replay buffer on Alt+Tab.
- **Exact MP4 A/V sync (`edts`/`elst`) & pure-Rust Lossless Trim** — aligns video and audio timelines sample-accurately via ISO BMFF `edts`/`elst` edit lists, and includes an instant (~10 ms) zero-re-encode **Lossless Trim** window (`src/trim.rs`) with keyframe-snapped interactive timeline and live Discord file-size badge (10 MB / 50 MB / 500 MB).
- **Zero-copy `Arc` ring snapshots, atomic saves & competitive thread priority** — 1 MiB `Arc<Vec<u8>>` ring chunks stream straight into `.mp4.tmp` then atomically rename to `.mp4` with **zero RAM spike**; video and save threads run at `BELOW_NORMAL` priority so games are never preempted, while audio stays `NORMAL` for glitch-free capture.
- **VFR / Idle Frame Skipping, Auto-Pause & Auto-Follow Primary Monitor** — skips static frames, auto-pauses cleanly on `Win+L` / Sleep, optional *Games Only* mode (15s Alt+Tab grace period), manual **Pause** releasing 100% GPU & ring RAM (~5–10 MB idle, 0% GPU), and automatic primary-monitor tracking (`WM_DISPLAYCHANGE`) + Per-Monitor DPI (`WM_DPICHANGED`).
- **Event-driven WASAPI audio + local `f32` Mic DSP** — follows default output/mic device changes (`IMMNotificationClient`) without emptying the buffer, records separate tracks (Mix / System / Mic), and applies a local `f32` **80 Hz Butterworth high-pass filter** + smooth **Noise Gate with hysteresis** and live 20 Hz VU threshold marker in Settings.
- **Live telemetry banner & bilingual FR/EN Windows 11 UI** — displays real-time actual FPS, real Mbps, and buffer RAM vs ceiling in Settings, alongside dynamic System/Dark/Light theme switching, embedded `.ico` & `VERSIONINFO`, optional clipboard copy (`CF_HDROP`), smart game/Bureau folder detection, and 0 MB UI RAM when closed.

## Default Settings

| Setting | Default |
| --- | --- |
| Save replay hotkey | `Alt+F10` |
| Replay length | `2m30` (`150` seconds) |
| Monitor | Auto-follow primary monitor |
| Codec | `Auto` (`HEVC` → fallback `H.264`, 8-bit) |
| Rate control | `VBR` (`12 Mbps`, GOP `2s`, `Balanced` quality) |
| Frame rate / Resolution | `60 fps` / `1080p` |
| Mouse cursor | Enabled |
| Idle frame skip (VFR) | Enabled |
| Audio | System audio + Microphone (`AAC-LC` 48 kHz, 192 kbps) + separate tracks (Mix, System, Mic) |
| Microphone DSP | 80 Hz high-pass enabled, Noise Gate off (`-60 dBFS`) |
| Output folder | `Videos\altf10\<Game or Bureau>\` (configurable in Settings) |
| Config & Logs | `%APPDATA%\altf10\config.toml` & `altf10.log` (rotates to `altf10.log.old`) |

## Building

### On Windows 10/11 (MSVC)
```powershell
cargo test
cargo build --release
```
The release binary is produced at `target\release\altf10.exe`.

### On macOS / Linux (Unit Tests & Windows Type-Checking)
Core modules (`clock`, `config`, `logging`, `mux`, `nal`, `ring`, `trim`, `types`) are platform-independent and tested natively:
```bash
cargo test
cargo check --all-targets --target x86_64-pc-windows-msvc
```

### CI Build
Push to GitHub to automatically run Clippy, unit tests, and build `altf10.exe` via [`.github/workflows/build.yml`](.github/workflows/build.yml).

## Project Architecture

```text
src/
├── main.rs            # Single-instance mutex, PerMonitorV2 DPI, COM/MF lifecycle
├── lib.rs             # Library root separating cross-platform & Windows modules
├── app.rs             # Win32 tray icon, global hotkey, live tooltip, async clip save
├── settings/          # On-demand Win32 settings & lossless trim UI (dark/light, telemetry, VU)
├── pipeline.rs        # Video & audio worker thread lifecycle
├── capture.rs         # DXGI (primary, zero-CopyResource, GPU prio -7) + WGC fallback, VFR
├── cursor_gpu.rs      # Precompiled DXBC D3D11 cursor overlay (color, masked, monochrome XOR)
├── cursor_shader.hlsl # HLSL cursor quad shader compiled to DXBC at build time
├── encoder.rs         # Async Media Foundation hardware MFT (AV1 / HEVC / H.264, optional 10-bit P010)
├── audio.rs           # Event-driven WASAPI loopback + mic, f32 80 Hz HPF + Noise Gate, AAC-LC MFT
├── ring.rs            # Chunked 1 MiB slab ring buffer, GOP trimming, RAM cap
├── nal.rs             # Annex-B / OBU parser for H.264, HEVC & AV1
├── mux.rs             # Zero-dep ISO BMFF MP4 muxer (av01/hvc1/avc1/mp4a, edts/elst sync, faststart)
├── trim.rs            # Pure-Rust lossless MP4 trimmer (zero re-encoding, faststart, edts/elst sync)
├── config.rs          # Zero-dep atomic TOML configuration & RAM estimator
├── clock.rs           # Unified QPC 100-ns monotonic clock
├── types.rs           # Shared contracts across modules
├── util.rs            # Tray icon renderer, chime WAV synth, autostart, Explorer reveal
└── logging.rs         # Lightweight local-time rotating file logger (.log -> .log.old)
```

## License

MIT
