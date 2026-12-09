# altf10

A lightweight, always-on replay buffer for **Windows 10 / 11** written in **Rust**.
Press **Alt+F10** at any time to save the last **2m30 (150 seconds)** of your screen and audio to an MP4 in milliseconds — without an in-game overlay, background bloat, or FFmpeg.

Inspired by [veyzyn/bufferless](https://github.com/veyzyn/bufferless), redesigned from the ground up to keep **GPU, CPU, and RAM** usage minimal over longer replay windows (2m30+) without affecting in-game performance or input lag.

## Quick Install

- **1-click download:** [**`altf10.exe` (latest Windows x64)**](https://github.com/gabbackx/altf10/releases/download/latest/altf10.exe)
- **Single portable executable:** no installer, no FFmpeg, no in-game overlay, and a built-in 1-click GitHub updater in the tray/Settings that verifies the downloaded `.exe` with a **SHA-256 checksum** before replacing it.
- **Portable mode & CLI automation:** place a `portable`, `portable.txt`, or `config.toml` file next to `altf10.exe` (or run with `--portable`) to store all settings and logs beside the executable instead of `%APPDATA%`. Supports `--save` (triggers an instant save on the already-running instance — great for Stream Deck or mouse macros), `--paused` (starts paused), and `--open-settings`.

## Key Features & Optimizations

- **Non-Blocking Async Hardware Encoding (AV1 / HEVC / H.264, Optional 10-bit P010, up to 4K `2160p`)**
  Uses your GPU's dedicated hardware video encoder (NVENC, AMD AMF, Intel QuickSync) with a 4-slot surface pool and no per-frame waiting loop, so high-refresh capture (120/240 fps) stays smooth without stalling your game. `Auto` picks HEVC (smaller files, better quality) with automatic H.264 fallback; `AV1` unlocks next-gen compression on RTX 40/50, RX 7000, and Intel Arc; optional 10-bit P010 reduces color banding in dark scenes and gradients.
- **Zero-`CopyResource` DXGI Capture & GPU Priority `-7` (`Hardware: Independent Flip` / VRR / G-Sync)**
  Captures directly from Windows without injecting an overlay, skips extra full-screen GPU copies whenever the mouse cursor is hidden (releasing unused VRAM after 5 seconds), and runs at the lowest GPU priority (`-7`) so your games keep full FPS, **Hardware: Independent Flip**, **G-Sync / FreeSync**, and zero added input lag.
- **Precompiled DXBC GPU Cursor Shader with 64×64 Patch Backing**
  Draws the mouse cursor directly on the GPU using a precompiled shader (no `d3dcompiler_47.dll` loaded in RAM and no CPU readback stalls). Instead of keeping a second full-screen copy of your monitor in VRAM just to erase and redraw the cursor, it only backs up a tiny 64×64 patch under the cursor — cutting cursor compositing VRAM and memory bandwidth roughly in half.
- **Accurate BT.709 Color & Stretched 4:3 Fullscreen Support**
  Embeds standard BT.709 color metadata so clips look identical to your screen instead of washed out, and preserves stretched competitive resolutions (such as 1280×960 stretched to 16:9) without resetting the replay buffer when you Alt+Tab.
- **Exact MP4 A/V Sync (`edts`/`elst`) & Pure-Rust Lossless Trim (`Fit < 10 MB` for Discord)**
  Keeps video and audio locked together down to the sample (even across multi-track clips and external B-frame MP4s) and includes a built-in **Lossless Trim** editor that cuts clips in ~10 ms with zero quality loss. Features a keyboard-controlled timeline (`←`/`→`, `Shift`/`Ctrl`, `Home`/`End`, `[`/`]`), visible keyframe markers with exact snap readout, exact GOP-level file-size calculation, a 1-click **Fit < 10 MB** button for Discord Free, and **Save As…**.
- **Zero-Copy `Arc` Ring Snapshots, Atomic Saves & EcoQoS Background I/O**
  Stores compressed video and audio in compact 512 KiB chunks that stream directly to disk (`.mp4.tmp` → atomic rename to `.mp4`) when you save, with zero RAM spike and zero risk of corrupt half-written files. Video and disk-save threads run at `BELOW_NORMAL` / Windows 11 **EcoQoS** (efficiency cores + low I/O priority) so saving a clip never causes an in-game stutter.
- **Extra Global Hotkeys & Short Clip Bookmark**
  In addition to `Alt+F10` for the full replay buffer, you can bind optional global shortcuts for **Short Clip** (instantly saves only the last `5–120s`, default `30s`, without shortening your full 2m30 buffer), **Toggle Mic Mute**, and **Toggle Pause / Resume**.
- **VFR Idle Frame Skipping, Auto-Pause & UWP-Aware Games Only Mode**
  Skips encoding static frames when nothing moves on screen (while still placing regular keyframes on wall-clock intervals so clips seek and trim cleanly), auto-pauses on `Win+L` / Sleep, and offers a **Games Only** mode (with a 15-second Alt+Tab grace period, **Microsoft Store / Xbox Game Pass** detection, fullscreen video-player exclusions, and custom `games_include` / `games_exclude` lists in `config.toml`). Manual **Pause** frees 100% of GPU and ring RAM (~5–10 MB idle, 0% GPU).
- **Event-Driven WASAPI Audio, Hermite PI Drift-Locked Resampler & Local Mic DSP**
  Automatically follows Windows default speaker/mic changes without dropping the buffer and uses a smooth 4-tap cubic Hermite resampler with anti-aliasing (for 96/192 kHz devices) and continuous PI clock-drift tracking — preventing audio clicks, pops, or gradual desync on USB mics. Records separate tracks (Mix / System / Mic) and includes lightweight local `f32` mic processing: **80 Hz Butterworth high-pass filter** (removes desk rumble/plosives before gain), **Noise Gate with hysteresis** (with live threshold marker on the VU meter), and optional **Auto-Ducking** (gently lowers game audio while you speak).
- **Modular Bilingual (FR/EN) Windows 11 UI & Live Telemetry**
  Clean native Win32 Settings window (`0 MB` UI RAM when closed) showing live encoded FPS, real Mbps, and buffer RAM usage, with automatic Dark/Light theme switching, drift-free Per-Monitor DPI scaling, automatic primary monitor tracking (`WM_DISPLAYCHANGE`), optional instant clipboard copy (`Ctrl+V` straight into Discord), and automatic per-game folder sorting.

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
| Output folder | `Videos\altf10\<Game or Bureau/Desktop>\` (configurable in Settings) |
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
Push to GitHub to automatically run Clippy, unit tests, build `altf10.exe`, and generate `altf10.exe.sha256` via [`.github/workflows/build.yml`](.github/workflows/build.yml).

## Project Architecture

```text
src/
├── main.rs            # Single-instance mutex, CLI flags (--save/--paused/--open-settings/--portable), PerMonitorV2 DPI
├── lib.rs             # Library root separating cross-platform & Windows modules
├── app.rs             # Win32 tray icon, global hotkeys, UIPI-safe CLI IPC, live tooltip, async EcoQoS clip save
├── settings/          # Modular Win32 settings (tabs, i18n, hotkey capture, 96-DPI layout) & lossless trim UI
├── pipeline.rs        # Video & audio worker thread lifecycle
├── capture.rs         # DXGI (primary, zero-CopyResource, GPU prio -7) + WGC fallback, VFR
├── cursor_gpu.rs      # Precompiled DXBC D3D11 cursor overlay with 64×64 patch backing (color, masked, monochrome XOR)
├── cursor_shader.hlsl # HLSL cursor quad shader compiled to DXBC at build time
├── encoder.rs         # Non-blocking async MF hardware MFT (4-slot NV12/P010 pool, AV1/HEVC/H.264, wall-clock VFR GOP)
├── audio.rs           # Event-driven WASAPI loopback + mic & AAC-LC MFT wiring
├── audio_dsp.rs       # Cross-platform Hermite resampler, PI drift controller, 80 Hz HPF, Noise Gate, Auto-Ducking
├── ring.rs            # Chunked 512 KiB slab ring buffer, GOP trimming, RAM cap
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
