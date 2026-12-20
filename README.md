# Commet

A low-latency Windows computer-use engine written in Rust—inspired by real-time desktop agents like OpenAI Skydive.

Commet streams your desktop purely in memory via **DXGI Desktop Duplication**, downscales frames with SIMD (`fast_image_resize`), drives the OS via **Win32 `SendInput`**, and displays a non-intrusive **Winter/Santa-hat pill HUD** with dynamic state border colors and live endpoint hot-swapping.

## Architecture

```text
Windows Display (Native 1080p/4K)
  └─> DXGI Desktop Duplication (src/capture.rs)  [~20-40 ms, zero disk writes]
        └─> SIMD Bilinear Downscale + JPEG (Vec<u8> in RAM)
              └─> Dual Transport (src/vision.rs): HTTP/2 (Ollama/Gemini/OpenAI) | WebSocket (ws:// / wss://)
                    └─> Normalized [0..1000] Coords -> Per-Monitor DPI -> Win32 SendInput (src/input.rs)
```

### Key Features
- **Zero-Disk In-Memory Streaming (`src/capture.rs`):** Pre-allocated DXGI staging, RGB, resize, and JPEG buffers—no screenshots or video clips are ever written to disk.
- **Direct OS Actuation & Kill-Switch (`src/input.rs`):** Per-monitor DPI-aware `SendInput` mouse/keyboard control plus a dedicated `WH_KEYBOARD_LL` global hook (`F12` or `Ctrl+Alt+X`) for instant termination regardless of window focus.
- **Silent Hands-Free Voice Mode (`src/voice.rs`):** WASAPI microphone capture via `cpal` with adaptive noise-floor VAD (no TTS output; visual HUD feedback only).
- **Festive Pill HUD (`src/overlay.rs`):** Always-on-top, `WDA_EXCLUDEFROMCAPTURE`-protected pill overlay with dynamic border colors (Cyan = Listening, Gold = Thinking, Emerald = Executing, Mint = Done, Red = Error) and an expandable **`O` Settings** drawer to hot-swap local Ollama, Gemini, OpenAI, or WebSocket endpoints live.

## Prerequisites
- **Windows 10/11**
- **Rust toolchain** (`winget install Rustlang.Rustup`) + Visual Studio C++ Build Tools

## Build & Test
```powershell
cargo build --release
cargo test --release -- --nocapture
```

## Usage

### 1. Silent Voice Mode + Interactive HUD
```powershell
.\target\release\commet.exe --voice --target-width 1280 --target-height 720
```
Click **`O`** on the HUD pill to select your provider (Local Ollama, Gemini, OpenAI, or WebSocket) and paste an API key if needed.

### 2. Single-Goal CLI Mode (Local Ollama)
```powershell
.\target\release\commet.exe --model qwen2.5vl:3b --goal "Open Notepad and type hello"
```

### 3. Single-Goal CLI Mode (Gemini OpenAI-Compatible Endpoint)
```powershell
$env:COMMET_API_KEY = "YOUR_GEMINI_KEY"
.\target\release\commet.exe --transport http --api-url "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions" --model "gemini-3.5-flash-lite" --goal "Open YouTube on Chrome"
```

## License
Licensed under the [Apache License, Version 2.0](LICENSE).
