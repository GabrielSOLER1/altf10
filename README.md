# altf10

A lightweight, always-on replay buffer for **Windows 10 / 11** written in **Rust**.
Press **Alt+F10** at any time to save the last **2m30 (150 seconds)** of your screen and audio to an MP4 in milliseconds — without an in-game overlay, background bloat, or FFmpeg.

Inspired by [veyzyn/bufferless](https://github.com/veyzyn/bufferless), redesigned with a focus on minimizing **GPU, CPU, and RAM** usage over longer replay windows (2m30+).

## Key Optimizations

- **HEVC (H.265) hardware encoding with automatic H.264 fallback** via Windows Media Foundation MFT (NVENC, AMD AMF, Intel QuickSync) — ~35–45% less RAM than H.264 at equivalent visual quality.
- **Zero-copy GPU pipeline** — captured frames stay on the GPU through `ID3D11VideoProcessor` (fixed-function BGRA → NV12 BT.709 & downscaling, zero 3D shader impact) straight into the hardware encoder via `IMFDXGIDeviceManager`.
- **VFR / Idle Frame Skipping** — event-driven capture skips re-encoding static frames when the screen hasn't changed (with a 1-second keepalive heartbeat), keeping idle CPU/GPU near 0% and drastically reducing RAM usage on menus/desktop.
- **VBR / Quality / CBR & Quality Preset controls** — tune codec, bitrate (Mbps), max FPS, resolution, rate control mode, and encoding quality (`Performance` / `Balanced` / `Quality`) directly from the settings window with a live RAM estimate.
- **Chunked Ring Buffer (`1 MiB` arenas)** — eliminates thousands of rotating per-frame heap allocations over 2m30, keeping memory flat and reclaiming chunks promptly during quiet scenes.
- **DXGI Desktop Duplication first + WGC fallback** — direct GPU desktop surface capture with lightweight out-of-band cursor compositing (preserves MPO/VRR in games and hardware cursor separation for remote streaming tools like Rubylight/Nightjar/Sunshine), with automatic fallback to Windows.Graphics.Capture (WGC).
- **Event-driven WASAPI audio + AAC-LC** — system audio loopback + optional microphone mixed on a shared QPC clock with soft clipping, plus optional separate audio tracks (Track 1 = full mix for players/Discord; extra tracks for Premiere/DaVinci Resolve).
- **Custom faststart MP4 muxer** — supports both H.265 (`hvc1`/`hvcC`) and H.264 (`avc1`/`avcC`), true VFR sample durations (`stts`), 64-bit offsets (`co64`), and `moov`-before-`mdat` faststart. Saving takes milliseconds with zero re-encoding.
- **Native Win32 UI created on demand** — sits quietly in the system tray; the settings window is created only when opened and destroyed on close (0 MB UI RAM in background).

## Default Settings

| Setting | Default |
| --- | --- |
| Save replay hotkey | `Alt+F10` |
| Replay length | `2m30` (`150` seconds) |
| Codec | `Auto` (`HEVC` → fallback `H.264`) |
| Rate control | `VBR` (`12 Mbps`, GOP `2s`, `Balanced` quality) |
| Frame rate / Resolution | `60 fps` / `1080p` |
| Mouse cursor | Enabled |
| Idle frame skip (VFR) | Enabled |
| Audio | System audio + Microphone (`AAC-LC` 48 kHz, 192 kbps) + separate tracks (Mix, System, Mic) |
| Output folder | `Videos\altf10\<Game or Bureau>\` (configurable in Settings) |
| Config & Logs | `%APPDATA%\altf10\config.toml` & `altf10.log` |

## Building

### On Windows 10/11 (MSVC)
```powershell
cargo test
cargo build --release
```
The release binary is produced at `target\release\altf10.exe`.

### On macOS / Linux (Unit Tests & Windows Type-Checking)
Core modules (`ring`, `nal`, `mux`, `config`) are platform-independent and tested natively:
```bash
cargo test
cargo check --all-targets --target x86_64-pc-windows-msvc
```

### CI Build
Push to GitHub to automatically run tests and build `altf10.exe` via [`.github/workflows/build.yml`](.github/workflows/build.yml).

## Project Architecture

```text
src/
├── main.rs      # Single-instance mutex, PerMonitorV2 DPI, COM/MF lifecycle
├── app.rs       # Win32 tray icon, global hotkey, live tooltip, async clip save
├── settings.rs  # On-demand Win32 settings window (dark/light, live RAM estimate)
├── pipeline.rs  # Video & audio worker thread lifecycle
├── capture.rs    # DXGI (primary) + WGC (fallback) capture, D3D11 VideoProcessor, VFR
├── cursor_gpu.rs # Zero-CPU-readback D3D11 HLSL cursor overlay (color, masked, monochrome XOR)
├── encoder.rs   # Async Media Foundation hardware MFT (HEVC / H.264)
├── audio.rs     # Event-driven WASAPI loopback + mic, QPC mixer, AAC-LC MFT
├── ring.rs      # Chunked 1 MiB slab ring buffer, GOP trimming, RAM cap
├── nal.rs       # Annex-B parser for H.264 & HEVC (VPS/SPS/PPS + RBSP bit reader)
├── mux.rs       # Zero-dep ISO BMFF MP4 muxer (hvc1/avc1/mp4a, VFR stts, faststart)
├── config.rs    # Zero-dep TOML configuration & RAM estimator
├── clock.rs     # Unified QPC 100-ns monotonic clock
├── types.rs     # Shared contracts across modules
├── util.rs      # Tray icon renderer, chime WAV synth, autostart, Explorer reveal
└── logging.rs   # Lightweight rotating file logger
```

## License

MIT
