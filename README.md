# altf10

A lightweight, always-on replay buffer for **Windows 10 / 11** written in **Rust**.
Press **Alt+F10** at any time to save the last **2m30 (150 seconds)** of your screen and audio to an MP4 in milliseconds — without an in-game overlay, background bloat, or FFmpeg.

Inspired by [veyzyn/bufferless](https://github.com/veyzyn/bufferless), redesigned with a focus on minimizing **GPU, CPU, and RAM** usage over longer replay windows (2m30+).

## Key Optimizations

- **Hardware AV1, HEVC (H.265) & H.264 encoding** via Windows Media Foundation MFT (NVENC, AMD AMF, Intel QuickSync) — `Auto` picks HEVC with H.264 fallback, and `AV1` unlocks 8th-gen hardware AV1 (RTX 40/50, RX 7000, Intel Arc) for ~25–30% less RAM than HEVC.
- **Zero-copy GPU pipeline & zero-readback GPU cursor** — captured frames stay on the GPU through `ID3D11VideoProcessor` (BGRA → NV12 BT.709 & downscaling) and a 100% GPU HLSL cursor quad with dirty-rect 32×32 restoration (zero `Map(READ)` stalls).
- **Zero-copy `Arc` ring snapshots & streaming MP4 muxer** — 1 MiB `Arc<Vec<u8>>` ring chunks are shared directly with the save thread, and Annex-B / AV1 OBUs stream straight into `mdat` with **zero RAM spike** on `Alt+F10`.
- **VFR / Idle Frame Skipping & Pause mode** — event-driven capture skips static frames (1 s keepalive heartbeat), and **Pause replay buffer** releases 100% of GPU/encoder/ring RAM (~5–10 MB idle, 0% GPU).
- **VBR / Quality (CQP) / CBR, Quality Level & GOP controls** — tune codec, bitrate, quality level, GOP interval, max FPS, resolution, and encoding quality directly from the settings window with a live RAM estimate and live pipeline status banner.
- **DXGI Desktop Duplication first + WGC fallback** — preserves MPO/VRR in games and hardware cursor separation for remote streaming tools (Rubylight/Nightjar/Sunshine), with automatic WGC fallback.
- **Event-driven WASAPI audio + AAC-LC + instant Mic Mute** — system audio loopback + microphone mixed on a shared QPC clock with soft clipping, separate audio tracks (Mix / System / Mic), and instant hot-mute in clips without touching Windows mic volume.
- **Custom faststart MP4 muxer** — supports **AV1 (`av01`/`av1C`)**, **HEVC (`hvc1`/`hvcC`)**, and **H.264 (`avc1`/`avcC`)**, true VFR sample durations (`stts`), 64-bit offsets (`co64`), and `moov`-before-`mdat` faststart.
- **Native Windows 11 Win32 UI created on demand** — true dark mode (`SetWindowTheme`), rounded Win11 corners, tray quick actions (`Pause/Resume`, `Mute mic`, `Open last clip`), created only when opened and destroyed on close (0 MB UI RAM in background).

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
