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
- **Silent Hands-Free Voice Mode (`src/voice.rs`):** WASAPI microphone capture via `cpal` with adaptive noise-floor VAD (no TTS output; visual HUD feedback only) plus concurrent mid-task barge-in so the user can interrupt with a new command.
- **Festive Pill HUD (`src/overlay.rs`):** Always-on-top, `WDA_EXCLUDEFROMCAPTURE`-protected pill overlay with dynamic border colors (Cyan = Listening, Gold = Thinking, Emerald = Executing, Mint = Done, Red = Error) and an expandable **`O` Settings** drawer to hot-swap local Ollama, Gemini, OpenAI, or WebSocket endpoints live.
- **Persistent Settings (`src/config.rs`):** Clicking **Apply & Connect** saves endpoint, model, API key, transport, and stream mode to `%APPDATA%\commet\config.json`, so restarting keeps your setup. CLI flags / env vars override saved values.
- **Live Change-Gated Stream (`src/capture.rs`):** Optional continuous mode captures up to 8 fps, publishes only changed frames (plus a 1.5 s heartbeat), and streams them to WebSocket sessions while tasks run.
- **Verified Completion & Safety Gate (`src/agent.rs`, `src/vision.rs`):** Refusal/excuse `done` summaries are rejected, non-refusal completions are checked against a fresh screenshot, and destructive OS-level shell commands are blocked before execution. See [`docs/SKYDIVE_ALIGNMENT.md`](docs/SKYDIVE_ALIGNMENT.md) for the Skydive architecture mapping and realtime transport plan.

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
Click **`O`** on the HUD pill to select your provider (Local Ollama, Gemini, OpenAI, or WebSocket), paste an API key if needed, then click **Apply & Connect**. Settings are persisted so later launches restore them; use the **Stream** dropdown to choose **Per-Step Snapshot** or **Continuous Stream (Live)**.

### 2. Single-Goal CLI Mode (Local Ollama)
```powershell
.\target\release\commet.exe --model qwen2.5vl:3b --goal "Open Notepad and type hello"
```

### 3. Single-Goal CLI Mode (Gemini OpenAI-Compatible Endpoint)
```powershell
$env:COMMET_API_KEY = "YOUR_GEMINI_KEY"
.\target\release\commet.exe --transport http --api-url "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions" --model "gemini-3.5-flash-lite" --goal "Open YouTube on Chrome"
```

### 4. Gemini Voice Mode with Continuous Live Stream
```powershell
.\target\release\commet.exe --voice --transport http --api-url "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions" --model "gemini-3.5-flash-lite" --stream-mode continuous
```
On the first launch run, enter the API key in the HUD **`O`** drawer and click **Apply & Connect** once; later launches reuse the saved key, endpoint, model, and stream mode.

## Settings, Privacy & Repository Hygiene
- Settings (endpoint URL, model, API key, transport, stream mode) are saved locally at `%APPDATA%\commet\config.json` and are **not** part of this repository.
- `.env`, `.env.*` (except `.env.example`), `*.log`, local `config.json` / `commet-config.json`, and `*.pem` / `*.key` files are gitignored. Never commit real API keys, private logs, or local config.
- Screen frames stay in RAM only; no screenshots or video are written to disk.

## License
Licensed under the [Apache License, Version 2.0](LICENSE).
