# NulKast (`nulkast.exe`)

Lean, zero-bloat, zero-copy native Windows NVIDIA game streamer for Twitch (RTMPS) and custom RTMP(S) servers.

## Architecture
- **Zero-Copy GPU Video Pipeline:** `Windows.Graphics.Capture (WGC)` → `Direct3D 11 VideoProcessorBlt` (GPU scaling + Full-Range sRGB → BT.709 NV12) → **NVIDIA H.264 NVENC Hardware MFT** (`IMFDXGIDeviceManager`, Async MFT unlocked, CBR, 2-second keyframe interval, High profile, low latency).
- **Zero-Bloat Audio Pipeline:** Native Windows `WASAPI` Desktop Loopback + Microphone → 48 kHz stereo mixer with live volume/mute/noise gate/soft-clip limiter → Native Windows Media Foundation AAC-LC 160 kbps encoder.
- **Encrypted Streaming:** Pure-Rust FLV muxer + RTMPS (Windows Schannel TLS) with keyframe-gated reconnect and server ping/ack handling.
- **Native UI:** Lightweight `egui` desktop window (~5 MB single standalone `.exe`, zero Electron/Chromium, zero external DLLs).
- **Hardware Targets:** Designed for `i7-9700 + RTX 2080 (8 GB)` minimum and tested on `Core Ultra 9 275HX + RTX 5080 Laptop (16 GB)`.

## Build & Install (100% Dockerized)
```bash
# Run unit tests inside Docker
make test

# Cross-compile standalone Windows release binary -> dist/nulkast.exe
make build-win

# Build + install to %LOCALAPPDATA%\Programs\NulKast\nulkast.exe + Windows Start Menu shortcut
make install-win
```
