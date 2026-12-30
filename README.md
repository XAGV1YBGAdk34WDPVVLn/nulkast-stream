# NulKast (`nulkast.exe`)

A lean, zero-bloat, zero-copy native Windows game streamer for **Twitch (RTMPS)** and custom RTMP(S) servers — compiled to a **single ~5.9 MB standalone `.exe`** with zero external DLLs, zero Electron/Chromium, and **zero CUDA context** so 3D games and local LLMs keep 100% of your GPU's CUDA/Tensor Cores and VRAM.

> **Typical 1080p60 live footprint:** ~180–188 MB RAM (~0.25–0.35% CPU on 24-thread laptop), 0 dropped frames on NVIDIA NVENC D3D11. Add `--no-ui` to skip the GUI OpenGL driver completely for even lower RAM in headless/background streaming.

---

## Highlights

- **Zero-Copy Multi-Vendor GPU Pipeline:** `Windows.Graphics.Capture (WGC)` (with `MinUpdateInterval` FPS cap so 144/240 Hz monitors don't waste VRAM bandwidth) → `Direct3D 11 VideoProcessorBlt` (GPU scaling + Full-Range sRGB → BT.709 NV12) →
  - **NVIDIA RTX 2000 / 3000 / 4000 / 5000:** Native zero-copy **NVENC D3D11** (`nvEncodeAPI64.dll`, dynamic SDK `11.0`–`12.1` ABI negotiation, Preset P5 HQ with automatic `P5 → P4` overload guard for older single-engine GPUs, Spatial AQ=8, 2-Pass Quarter-Res CBR, CABAC, 0 B-frames, 0 lookahead, **0 CUDA context**).
  - **AMD Radeon RX 6000 / 7000 / 9000:** Native zero-copy **AMD AMF D3D11** (`amfrt64.dll`, Quality preset, VBAQ, High-Motion Quality Boost, CABAC, 0 B-frames, hardware QP telemetry, **0 OpenCL context**), plus `AmdPowerXpressRequestHighPerformance` and VRAM-aware discrete GPU selection.
  - **Intel Arc / Universal Fallback:** Zero-churn **Windows Media Foundation Hardware H.264 MFT** (reusable COM buffers + blocking async events).
- **Ultra-Low CPU & Allocation Footprint:** Windows 10/11 high-resolution kernel waitable timers (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`) with Windows 11 EcoQoS timer-throttling protection, event-driven WASAPI (`AUDCLNT_STREAMFLAGS_EVENTCALLBACK`) feeding a pre-allocated ring buffer (0 audio heap allocations/sec), and zero-copy locked bitstream → FLV muxing.
- **Tearing-Free Adaptive Bitrate (AIMD):** Dynamically adjusts encoder bitrate on Wi-Fi/ISP congestion via `nvEncReconfigureEncoder` / AMF `SetProperty` / MFT `ICodecAPI` and prevents P-frame smearing with an H.264 `drop_until_keyframe` gate and 3-frame WGC hold.
- **Animated Standby ("Vibing") & Auto-Reattach:** Watch for any game window title before the game is running — NulKast streams an animated standby screen (releasing pixel buffers while attached), auto-attaches within 500 ms when the window appears, and seamlessly falls back to standby if the game closes or restarts.
- **Native WASAPI + AAC-LC Audio:** Desktop loopback + Microphone mixer with live-adjustable volume, mute, noise gate, and soft-clip limiter → 48 kHz stereo 160 kbps Windows Media Foundation AAC-LC.
- **Built-In Twitch Integration:** One-click **Sign in with Twitch** (OAuth Device Code flow — no backend server needed) to sync your Stream Key and update Stream Title, Category, Tags, Language, Viewer Count, and VOD Stream Markers while live.
- **Self-Contained Diagnostics:** `--diag` pre-flight CLI, header **Copy Diag** / **Open Log** buttons, 8 MB rotating log with named worker threads, and 30-second `Video` (including hardware QP), `Net`, `Audio`, and `Sys` heartbeats — with all secrets strictly redacted.

---

## Requirements

- **OS:** Windows 10 (version 1903+) or Windows 11 (`x86_64`)
- **GPU:** Direct3D 11 GPU:
  - **NVIDIA:** RTX 2000 / 3000 / 4000 / 5000 (driver with NVENC API `11.0+` / `nvEncodeAPI64.dll`)
  - **AMD:** Radeon RX 6000 / 7000 / 9000 (Adrenalin driver with `amfrt64.dll`)
  - **Intel / Other:** Any Direct3D 11 GPU via Windows Media Foundation H.264 MFT fallback
- **Runtime dependencies:** None (single self-contained `.exe`).

---

## Hardware Support & Testing Status

To be completely transparent about what has been verified on physical silicon versus emulation:

| Hardware / Encoder Path | Verification Method | Status |
| --- | --- | --- |
| **NVIDIA GeForce RTX 5080 Laptop GPU (`NVENC 12.1` D3D11)** | **Physical hardware — live Twitch RTMPS streaming** (1080p60 6000 kbps, ~0.25–0.35% CPU, ~180–188 MB RAM, 0 dropped frames) | Live-tested on physical GPU |
| **Intel Integrated Graphics (`0x8086`) + Media Foundation MFT** | **Physical silicon — local `--dry-run --headless` test** on the same hybrid laptop (`NULKAST_ADAPTER=intel NULKAST_ENCODER=mft`) | Local dry-run tested on physical GPU |
| **NVIDIA RTX 2000 / 3000 / 4000 Legacy Drivers (`NVENC 11.0–12.0`)** | **Real-driver ABI emulation** (`NULKAST_MAX_NVENC_API=11.0` against NVIDIA's real `nvEncodeAPI64.dll` on Windows: 60.1 FPS, 0 dropped) + **in-process C-ABI mock NVENC driver** in `cargo test` validating strict `11.0`–`12.1` struct headers, ABR reconfigure, and `P5 → P4` overload guard | Emulated (real driver ABI + C-ABI mock; physical RTX 3000 test pending) |
| **AMD Radeon RX 6000 / 7000 / 9000 (`amfrt64.dll` AMF D3D11)** | **In-process Win64 C-ABI vtable mock `amfrt64` driver emulator** + **multi-GPU DXGI topology matrix** in `cargo test` (verifying `InitDX11`, `AMFVideoEncoderVCE_AVC`, Quality + VBAQ + High-Motion Boost, `ExtraData` SPS/PPS, ABR, and hardware QP) | **Emulated only — not yet tested on physical AMD hardware** |

> Only the **NVIDIA GPU in the development laptop** has been tested end-to-end on live Twitch streams so far. Community feedback and `--diag` / `nulkast.log` reports from physical RTX 3000/4000 and AMD Radeon RX 6000/7000 systems are welcome!

### Optional Hardware / Testing Overrides

Environment variables can force a specific GPU adapter, encoder backend, or NVENC ABI version for troubleshooting or testing:

- `NULKAST_ADAPTER=nvidia|amd|intel|<dxgi_index>` — Override automatic discrete-GPU selection.
- `NULKAST_ENCODER=nvenc|amf|mft` — Force a specific H.264 encoder backend.
- `NULKAST_MAX_NVENC_API=11.0|11.1|12.0|12.1` — Cap negotiated NVENC SDK struct version (useful for testing legacy driver ABI paths).

---

## Quick Start (Pre-Built Release — 60 Seconds)

1. **Download:** Grab `nulkast-v0.2.0-windows-x86_64.zip` (or `nulkast.exe`) from **GitHub Releases**, extract it anywhere, and launch `nulkast.exe`.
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
| `--no-ui` | Stream continuously without opening the GUI window (skips OpenGL driver initialization for lowest possible RAM footprint). |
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
git clone https://github.com/XAGV1YBGAdk34WDPVVLn/nulkast-streamer.git
cd nulkast-streamer

# Run all 35 unit tests & C-ABI GPU driver emulation tests inside Docker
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
git clone https://github.com/XAGV1YBGAdk34WDPVVLn/nulkast-streamer.git
cd nulkast-streamer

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
├── icon.rs                    # Embedded 64x64 RGBA runtime window/taskbar icon
├── config.rs                  # TOML config, video presets, Windows DPAPI secret protection
├── pipeline.rs                # Lock-free multi-threaded Video/Audio/Network orchestration + heartbeats
├── abr.rs                     # AIMD dynamic adaptive bitrate controller
├── standby.rs                 # Pure-Rust animated 640x360 "Vibing" standby renderer
├── stats.rs                   # Lock-free atomic telemetry shared between pipeline & UI
├── diag.rs                    # Win32 process CPU/RAM/handle sampler & redacted report builder
├── twitch.rs                  # Twitch OAuth Device Code Grant + Helix API client
├── audio/mixer.rs             # PCM decoding, 48 kHz resampling, zero-alloc AudioRingBuffer, mixer
├── protocol/
│   ├── flv.rs                 # Zero-alloc single-pass Annex-B -> FLV AVC / AAC muxer
│   └── rtmp.rs                # Pure-Rust RTMP / RTMPS (Schannel TLS) publisher
├── platform/
│   ├── mod.rs                 # Multi-GPU discrete adapter ranking, Win11 power-throttling guard
│   ├── nvenc_abi.rs           # NVENC SDK 11.0-12.1 negotiation, overload guard & mock driver emulator
│   ├── nvenc_ffi.rs           # Standalone MIT NVENC C-ABI definitions
│   ├── amf_ffi.rs             # Standalone MIT AMD AMF Win64 C-ABI bindings & mock RX 6000 emulator
│   └── windows/
│       ├── capture_wgc.rs     # Zero-copy WGC (MinUpdateInterval) + D3D11 VideoProcessor NV12
│       ├── encoder.rs         # Unified encoder selector (NVENC D3D11 / AMF D3D11 / MFT)
│       ├── encoder_nvenc.rs   # Native zero-copy NVIDIA NVENC D3D11 backend (0 CUDA)
│       ├── encoder_amf.rs     # Native zero-copy AMD AMF D3D11 backend (0 OpenCL, VBAQ)
│       ├── encoder_h264.rs    # Zero-churn Media Foundation H.264 MFT fallback
│       ├── audio_wasapi.rs    # Event-driven WASAPI Desktop Loopback + Microphone capture
│       ├── encoder_aac.rs     # Media Foundation AAC-LC 160 kbps encoder
│       └── sources.rs         # Win32 window & monitor enumeration
└── ui/
    ├── mod.rs                 # Native egui desktop UI + adaptive repaint throttling
    └── twitch_panel.rs        # Twitch sign-in & live channel management card
```

---

## License

Released under the [MIT License](LICENSE).
