# NulKast (`nulkast.exe`)

A lean, zero-bloat, zero-copy native Windows game streamer for **Twitch (RTMPS)** and custom RTMP(S) servers — compiled to a **single ~5.7 MB standalone `.exe`** with zero external DLLs, zero Electron/Chromium, and **zero CUDA context** so 3D games and local LLMs keep 100% of your GPU's CUDA/Tensor Cores and VRAM.

> **Typical 1080p60 live footprint:** ~178 MB RAM, ~0.8–1.2% CPU, 0 dropped frames on NVIDIA NVENC D3D11.

---

## Highlights

- **Zero-Copy GPU Video Pipeline:** `Windows.Graphics.Capture (WGC)` → `Direct3D 11 VideoProcessorBlt` (GPU scaling + Full-Range sRGB → BT.709 NV12) → **Native NVIDIA NVENC D3D11** (`nvEncodeAPI64.dll` loaded dynamically: Preset P5 HQ, Spatial AQ, 2-Pass Quarter-Res CBR, CABAC, 0 B-frames, 0 lookahead, 0 CUDA context). Automatically falls back to Windows Media Foundation H.264 MFT on AMD/Intel GPUs.
- **Tearing-Free Adaptive Bitrate (AIMD):** Dynamically adjusts encoder bitrate on Wi-Fi/ISP congestion via `nvEncReconfigureEncoder` and protects against corrupted P-frame smearing with an H.264 `drop_until_keyframe` gate and 3-frame WGC hold.
- **Animated Standby ("Vibing") & Auto-Reattach:** Watch for any game window title before the game is running — NulKast streams an animated standby screen, auto-attaches within 500 ms when the window appears, and seamlessly falls back to standby if the game closes or restarts.
- **Native WASAPI + AAC-LC Audio:** Desktop loopback + Microphone mixer with live-adjustable volume, mute, noise gate, and soft-clip limiter → 48 kHz stereo 160 kbps Windows Media Foundation AAC-LC.
- **Built-In Twitch Integration:** One-click **Sign in with Twitch** (OAuth Device Code flow — no backend server needed) to sync your Stream Key and update Stream Title, Category, Tags, Language, Viewer Count, and VOD Stream Markers while live.
- **Self-Contained Diagnostics:** `--diag` pre-flight CLI, header **Copy Diag** / **Open Log** buttons, 8 MB rotating log with named worker threads, and 30-second `Video` (including hardware NVENC QP), `Net`, `Audio`, and `Sys` heartbeats — with all secrets strictly redacted.

---

## Requirements

- **OS:** Windows 10 (version 1903+) or Windows 11 (`x86_64`)
- **GPU:** Direct3D 11 GPU — NVIDIA GTX/RTX (driver providing `nvEncodeAPI64.dll`) recommended for native zero-copy NVENC; AMD/Intel GPUs automatically use Windows Media Foundation H.264 MFT.
- **Runtime dependencies:** None (single self-contained `.exe`).

---

## Quick Start (Pre-Built Release — 60 Seconds)

1. **Download:** Grab `nulkast-v0.1.0-windows-x86_64.zip` (or `nulkast.exe`) from **GitHub Releases**, extract it anywhere, and launch `nulkast.exe`.
2. **Connect Twitch:**
   - **Recommended:** In **Card 4 (Twitch Channel)**, click **Sign in with Twitch**, approve the code in your browser, and NulKast automatically syncs and encrypts your Stream Key locally with Windows DPAPI.
   - **Manual / Custom RTMP(S):** In **Card 3 (Twitch Ingest & NVENC Settings)**, pick an ingest server (or enter a custom `rtmps://` / `rtmp://` URL) and paste your Stream Key.
3. **Choose What to Capture (Card 1):**
   - Pick an open game window or `[Display]` monitor from the dropdown, **or**
   - Type a window title substring into **Watch Window** (e.g. `MyGame`) and click **Wait (Vibing)** so NulKast streams standby until the game launches and auto-attaches automatically.
4. **Configure Audio & Quality (Cards 2 & 3):**
   - Select a preset (`1080p 60 FPS`, `936p 60 FPS`, `1080p 30 FPS`, `720p 60 FPS`, or `720p 30 FPS`) and target CBR bitrate (`2000–8000 kbps`).
   - Adjust **Game / Desktop** and **Microphone** sliders, mute toggles, and the **Mic Noise Gate** — all audio controls work live while streaming.
5. **Test or Go Live:**
   - Check **Dry Run / Local GPU Benchmark** to verify WGC + NVENC + WASAPI locally without uploading, or uncheck it and click **GO LIVE**.

---

## CLI Reference (Automation & Headless)

`nulkast.exe` supports command-line flags for scripts, shortcuts, and pre-flight checks:

| Flag | Description |
| --- | --- |
| `--diag` | Run pre-flight diagnostics (OS/cores, config, capture sources, RAM/handles, and ingest TCP latency probe), write to `nulkast.log`, and exit. Secrets are never logged. |
| `--list-sources` | Log all detected capture windows and displays, then exit. |
| `--window <Title>` | Pre-select a matching window title substring (or start in **Vibing** standby waiting for it to appear). |
| `--auto-start` | Start streaming immediately on launch. |
| `--live` / `--dry-run` | Override the saved Dry Run setting for this launch. |
| `--headless <seconds>` | Run without opening the UI for `<seconds>` seconds, log summary telemetry, and exit. |
| `--update-channel` | Update your signed-in Twitch channel metadata via Helix API and exit. Combine with `--title`, `--category`, `--tags` (comma-separated), and `--lang` (e.g. `en`). |

### PowerShell Examples

```powershell
# Run pre-flight diagnostics (results written to %APPDATA%\NulKast\nulkast.log)
.\nulkast.exe --diag

# Launch watching for "MyGame", streaming Vibing standby until it opens, then auto-attaching live
.\nulkast.exe --window MyGame --live --auto-start

# Run a 15-second local GPU + NVENC dry-run benchmark without uploading
.\nulkast.exe --window MyGame --dry-run --headless 15

# Update Twitch stream title, category, tags, and language from the command line
.\nulkast.exe --update-channel --title "Dev Stream" --category "Software and Game Development" --tags "GameDev,Rust,Coding" --lang en
```

---

## Check Out & Build From Source

### Option A — Reproducible Docker Build (Linux / WSL2 / macOS — Recommended)

Zero Rust or MinGW toolchains required on your host machine; everything compiles inside the `Dockerfile.build` container.

```bash
git clone https://github.com/XAGV1YBGAdk34WDPVVLn/nulkast-stream.git
cd nulkast-stream

# Run all 28 unit tests inside Docker
make test

# Cross-compile standalone Windows binary -> dist/nulkast.exe
make build-win

# Build complete release artifacts -> dist/nulkast.exe, dist/nulkast-vX.Y.Z-windows-x86_64.zip, dist/SHA256SUMS.txt
make release

# (WSL2 only) Build & install to %LOCALAPPDATA%\Programs\NulKast\nulkast.exe + Start Menu shortcut
make install-win
```

### Option B — Native Windows Build (Rust / Cargo)

Requires the [Rust toolchain](https://rustup.rs/) (`stable` MSVC or GNU target):

```powershell
git clone https://github.com/XAGV1YBGAdk34WDPVVLn/nulkast-stream.git
cd nulkast-stream

cargo test
cargo build --release
# Output binary: target\release\nulkast.exe
```

---

## Configuration, Logs & Security

- **Config file:** `%APPDATA%\NulKast\config.toml`
  - `stream_key`, `twitch_access_token`, and `twitch_refresh_token` are automatically encrypted at rest on Windows using **Windows DPAPI (`CryptProtectData`)** tied to your Windows user profile (stored with a `dpapi:` prefix).
  - You can optionally set your own Twitch Developer Console public Device-Code Client ID via `twitch_client_id` in `config.toml`.
- **Log file:** `%APPDATA%\NulKast\nulkast.log`
  - Automatically rotates at 8 MB (`.log.1`, `.log.2`).
  - Set `RUST_LOG=nulkast=debug` for verbose protocol tracing.
  - Use the **Copy Diag** button in the app header to copy a secret-redacted telemetry snapshot + last 25 log lines to your clipboard, or **Open Log** to open the log file directly.

---

## Architecture & Source Layout

```text
src/
├── main.rs                    # Entrypoint, CLI parser, --diag, log rotation & panic hook
├── config.rs                  # TOML config, video presets, Windows DPAPI secret protection
├── pipeline.rs                # Lock-free multi-threaded Video/Audio/Network orchestration + heartbeats
├── abr.rs                     # AIMD dynamic adaptive bitrate controller
├── standby.rs                 # Pure-Rust animated 640x360 "Vibing" standby renderer
├── stats.rs                   # Lock-free atomic telemetry shared between pipeline & UI
├── diag.rs                    # Win32 process CPU/RAM/handle sampler & redacted report builder
├── twitch.rs                  # Twitch OAuth Device Code Grant + Helix API client
├── audio/mixer.rs             # PCM decoding, 48 kHz resampling, gain/mute/noise-gate/soft-clip
├── protocol/
│   ├── flv.rs                 # Single-pass Annex-B -> FLV AVC / AAC muxer
│   └── rtmp.rs                # Pure-Rust RTMP / RTMPS (Schannel TLS) publisher
├── platform/windows/
│   ├── capture_wgc.rs         # Zero-copy WGC + D3D11 VideoProcessor (BGRA8 -> BT.709 NV12)
│   ├── encoder.rs             # Unified encoder selector (NVENC D3D11 -> Media Foundation MFT)
│   ├── encoder_nvenc.rs       # Native zero-copy NVIDIA NVENC D3D11 backend (0 CUDA)
│   ├── nvenc_ffi.rs           # Standalone MIT NVENC 12.1 ABI definitions
│   ├── encoder_h264.rs        # Media Foundation H.264 MFT fallback
│   ├── audio_wasapi.rs        # WASAPI Desktop Loopback + Microphone capture
│   ├── encoder_aac.rs         # Media Foundation AAC-LC 160 kbps encoder
│   └── sources.rs             # Win32 window & monitor enumeration
└── ui/
    ├── mod.rs                 # Native egui desktop UI + adaptive repaint throttling
    └── twitch_panel.rs        # Twitch sign-in & live channel management card
```

---

## License

Released under the [MIT License](LICENSE).
