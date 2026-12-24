# Commet

**Commet** is a low-latency Windows computer-use agent written in Rust, inspired by real-time desktop agents like OpenAI Skydive. It sees your primary screen, understands a natural-language goal, and controls the desktop through real Windows mouse, keyboard, app-launch, UI Automation, and optional shell actions. It runs either as a compact always-on-top HUD with hands-free voice commands or as a single-goal command-line task runner.

Commet works with **local Ollama** vision models, **OpenAI-compatible HTTP endpoints** (Gemini, OpenAI, vLLM, etc.), and a **WebSocket** transport.

## Table of Contents

- [What Commet Is](#what-commet-is)
- [What Commet Can Do](#what-commet-can-do)
- [What Commet Cannot Do (and Limitations)](#what-commet-cannot-do-and-limitations)
- [How Commet Works](#how-commet-works)
- [How Commet Controls the PC](#how-commet-controls-the-pc)
- [Requirements](#requirements)
- [Installation](#installation)
  - [Option 1: Use Prebuilt Release Executable](#option-1-use-prebuilt-release-executable)
  - [Option 2: Build from Source](#option-2-build-from-source)
  - [Create a Desktop / Start Menu Shortcut](#create-a-desktop--start-menu-shortcut)
- [Quick Start](#quick-start)
  - [Launch the HUD (GUI + Voice Mode)](#launch-the-hud-gui--voice-mode)
  - [Run a Single Goal from the CLI](#run-a-single-goal-from-the-cli)
- [Connecting to AI Models](#connecting-to-ai-models)
  - [Local Ollama Endpoint](#local-ollama-endpoint)
  - [Gemini (OpenAI-Compatible Endpoint)](#gemini-openai-compatible-endpoint)
  - [OpenAI / vLLM / Other OpenAI-Compatible APIs](#openai--vllm--other-openai-compatible-apis)
  - [WebSocket Transport](#websocket-transport)
  - [Using the HUD Connection Drawer](#using-the-hud-connection-drawer)
  - [Settings Persistence and Precedence](#settings-persistence-and-precedence)
  - [Snapshot vs Continuous Stream](#snapshot-vs-continuous-stream)
- [Voice Mode](#voice-mode)
- [HUD and Tray Controls](#hud-and-tray-controls)
- [CLI Reference](#cli-reference)
- [Safety, Scope, and Privacy](#safety-scope-and-privacy)
- [Troubleshooting](#troubleshooting)
- [Development and Testing](#development-and-testing)
- [Project Structure](#project-structure)
- [Additional Documentation](#additional-documentation)
- [License](#license)

## What Commet Is

Commet is a **computer-use agent** for Windows. You give it a goal such as:

- "Open Notepad and type hello"
- "Draw a simple house in MS Paint"
- "Open YouTube in Chrome"
- "Draft an email in Gmail"
- "Show me where the Send button is"

Commet captures the current screen, sends the screen image plus visible UI Automation elements and a ground-truth task record to a vision-capable model, receives structured JSON actions, executes them with real Win32 input, waits for the UI to settle, and repeats until the goal is visibly complete or the step limit is reached.

It is **not** an RPA macro recorder and it is **not** a sandboxed virtual machine. It operates your real desktop.

## What Commet Can Do

- **Understand desktop screenshots** using a vision-capable model over an OpenAI-compatible HTTP endpoint, local Ollama, or WebSocket.
- **Click, double-click, right-click, move, drag, scroll, and draw strokes** with smooth, eased pointer motion and realistic press/hold/release timing.
- **Type text and press hotkeys** through Win32 `SendInput`, including Unicode text, Enter, Tab, and multi-key shortcuts.
- **Launch apps and folders** such as Notepad, Paint, Chrome, Edge, Calculator, Explorer, Downloads, Documents, Music, and Settings.
- **Reuse existing app windows** instead of spawning duplicate windows (with Store/MSIX execution-alias resolution and a recent-launch cooldown).
- **Read UI Automation elements** for the foreground window, including exact normalized coordinates and the currently keyboard-focused control (`FOCUSED` / `FocusedElement:`).
- **Show drawings and annotations on screen** with a transparent click-through overlay (arrows, circles, rectangles, text callouts).
- **Run safe PowerShell commands** when needed, hidden without a console window flash.
- **Keep a task record** of the user request, each executed/skipped/blocked action, and current window/focus observations, so the agent does not lose context or claim unperformed work.
- **Plan briefly** with a concise model-generated `thought` before each batch of actions.
- **Verify completion** by rejecting refusals/excuses and inspecting a fresh post-completion screenshot before reporting `DONE`.
- **Accept hands-free voice commands** through microphone VAD with optional wake word and mid-task barge-in.
- **Run as a compact HUD** with a system tray icon, settings drawer, live endpoint switching, and persistent saved settings.
- **Stop safely** with `F12` or `Ctrl+Alt+X` at any time.

## What Commet Cannot Do (and Limitations)

- **Windows only.** It relies on Win32, DXGI Desktop Duplication, UI Automation, and Windows input APIs.
- **Requires a vision-capable model.** The selected model must accept images and return the JSON action format Commet requests. A text-only model will not work for desktop control.
- **Voice mode requires an audio-capable endpoint/model.** Voice transcription sends `input_audio` to the configured endpoint; local text/vision-only Ollama models may not support it. Gemini or another audio-capable OpenAI-compatible endpoint is recommended for voice.
- **Primary display only.** Screen capture targets the primary DXGI output.
- **Cannot capture or control secure desktops.** UAC prompts, lock/login screens, Ctrl+Alt+Del, and other secure desktops may appear black or reject input. Elevated apps may not accept input unless Commet is also elevated.
- **DRM/protected content may capture black** because of Windows display protection.
- **Canvas-heavy or custom-rendered apps** may not expose useful UI Automation elements; the agent then relies on the screenshot and pixel coordinates.
- **Not a full security sandbox.** Shell commands have a safety gate and app launches have a scope guard, but Commet can still perform risky actions if a model emits them. Review tasks and supervise high-impact work.
- **No TTS/audio output.** Voice mode is silent; feedback is visual in the HUD.
- **No installer/MSI yet.** Installation is the release executable plus an optional shortcut (or building from source).
- **Model reliability varies.** Commet adds scope, typing, timing, focus, loop, and completion safeguards, but the underlying model can still misread a screen or choose a wrong target. Use `F12` / `Ctrl+Alt+X` to abort.

## How Commet Works

```text
Windows Display (primary monitor)
        |
        v
DXGI Desktop Duplication (src/capture.rs)       [in-memory frames, no disk writes]
        |
        v
SIMD downscale + JPEG (default 1280x720, Q80)
        |
        v
Vision Client (src/vision.rs)
  - HTTP/2 OpenAI-compatible chat completions
  - or WebSocket transport
        |
        v
Agent Loop (src/agent.rs)
  - captures fresh frame after action settle delay
  - snapshots foreground UI Automation tree (src/uia.rs)
  - updates ground-truth task record
  - sends goal + task record + recent actions + UI tree + screenshot
  - receives { thought, actions: [...] }
  - executes actions with Win32 SendInput / ShellExecuteW / hidden PowerShell
        |
        v
HUD / Tray (src/hud/) + optional annotations (src/canvas.rs)
```

The loop is stateful per task:

1. **Capture** a fresh screenshot after the previous action has had time to render.
2. **Observe** the foreground UI Automation tree and record the active window and focused element.
3. **Plan** with the model, which returns a concise `thought` and 1-4 actions.
4. **Execute** actions one by one with result classification (`EXECUTED`, `SKIPPED`, `BLOCKED`).
5. **Settle** for an action-specific minimum delay before the next capture.
6. **Repeat** until `done` is verified, the loop breaker stops repeated no-progress actions, the step limit is reached, or the user aborts.

### Ground-truth task record

For every task, Commet records:

- the original user request,
- every action actually executed, skipped, or blocked,
- the model's latest plan/thought,
- current `ActiveWindow` and `FocusedElement` observations,
- rejected completion attempts and final status.

The record is shown back to the model, passed to the completion verifier, and written as `task` events to the local diagnostics log. This prevents the agent from losing track of what was asked versus what actually happened.

### Safety and reliability safeguards

- **Scope guard:** blocks app launches that the user did not request. For example, "type hello" cannot open Notepad on its own.
- **Typing deduplication:** suppresses repeated or stale partial type actions, preventing errors such as typing `llo` after `hello` and producing `hellollo`.
- **Post-action settle waits:** typing, clicks, drags, hotkeys, navigation, and launches wait briefly before the next screenshot so delayed UI is visible.
- **UI focus tracking:** marks focused controls with `FOCUSED` and stops repeated clicking/retyping loops on the same field.
- **Duplicate launch suppression:** focuses existing app windows and skips repeated launches while an app is starting.
- **Verified completion:** rejects refusal/excuse `done` responses and checks non-refusal completions against a fresh screenshot and task record.
- **Shell safety gate:** blocks clearly destructive OS-level commands such as disk formatting/wiping, recursive system deletion, shutdown/restart, and security-disabling commands.
- **Kill switch:** `F12` or `Ctrl+Alt+X` releases held input and shuts down gracefully.

## How Commet Controls the PC

Commet controls the real Windows desktop through several layers:

### Screen capture

- Uses **DXGI Desktop Duplication** for GPU-backed frame capture.
- Frames are resized with SIMD (`fast_image_resize`) and JPEG-encoded in RAM.
- Optional continuous mode captures up to 8 fps, publishes changed frames, and keeps a heartbeat.
- Screenshots and recordings are not written to disk.

### Mouse control (`src/input.rs`)

- Per-monitor V2 DPI-aware normalized coordinates (`0..1000`) converted to physical screen pixels.
- Eased intermediate pointer motion instead of teleporting.
- Hover settle before clicks; realistic press/hold/release timing.
- Drag and multi-point stroke paths for sliders, selections, and Paint drawing.
- Cursor-targeted stepped mouse-wheel scrolling.
- Cursor position restored after remote actuation where appropriate.

### Keyboard control

- Unicode text injection through `SendInput` with one keydown/keyup pair per character.
- Hotkey combinations with paced keydown/keyup events.
- Enter and Tab handled inside typed text.

### App launching

- `ShellExecuteW` launch path with Store/MSIX execution-alias resolution (for example the packaged Notepad alias).
- Reuses an already-open app window instead of spawning duplicates.
- Known app aliases for Paint, Chrome, Edge, Firefox, Explorer, Explorer shell folders, Calculator, Settings, command-line tools, and others.
- Simple shell app launches such as `Start-Process notepad` or `notepad` are routed through the same duplicate-safe launch path.

### UI Automation and focus

- Reads the foreground window's UI Automation tree with a hard timeout.
- Provides normalized coordinates for visible controls.
- Identifies and marks the focused control, helping forms like Gmail compose move from field to field instead of repeatedly clicking one input.

### Shell commands

- Runs PowerShell with `CREATE_NO_WINDOW`, avoiding console flashes.
- Blocks obviously destructive commands before execution.
- Applies recency cooldowns to avoid repeating identical shell commands.

### Overlay and HUD

- The HUD is a compact dark-glass pill that expands into a settings drawer.
- The overlay (`src/canvas.rs`) draws temporary annotations and is click-through.
- Both are excluded from screen capture via `WDA_EXCLUDEFROMCAPTURE`, so the agent does not see its own HUD.

## Requirements

- **Windows 10 or Windows 11**
- **Rust toolchain** for building from source:
  - Install Rust with `winget install Rustlang.Rustup` or from <https://rustup.rs/>
  - Install Visual Studio C++ Build Tools (Desktop development with C++)
- **Microphone** only if using voice mode
- **A vision-capable model endpoint:**
  - Local Ollama, or
  - Any OpenAI-compatible HTTP endpoint with image input, or
  - A compatible WebSocket vision server

## Installation

### Option 1: Use Prebuilt Release Executable

There is currently no installer package. The release build is a self-contained GUI executable:

1. Download or build `commet.exe` from `target\release\commet.exe` (after running a release build) or from the repository's release artifact if provided.
2. Place `commet.exe` in a permanent folder, for example:
   ```powershell
   New-Item -ItemType Directory -Force "$env:LOCALAPPDATA\Commet" | Out-Null
   Copy-Item ".\target\release\commet.exe" "$env:LOCALAPPDATA\Commet\commet.exe"
   ```
3. Double-click `commet.exe`. With no arguments, Commet opens the HUD directly in voice mode. Release builds use the Windows GUI subsystem, so no console window appears.

### Option 2: Build from Source

1. Install Rust and the Visual Studio C++ Build Tools.
2. Clone the repository:
   ```powershell
   git clone https://github.com/abhishek-lore/commet.git
   cd commet
   ```
3. Build the optimized release binary:
   ```powershell
   cargo build --release
   ```
4. The executable is at:
   ```text
   target\release\commet.exe
   ```
5. Run it directly:
   ```powershell
   .\target\release\commet.exe
   ```
   Or run from Cargo:
   ```powershell
   cargo run --release
   ```

To run a specific CLI goal from source:

```powershell
cargo run --release -- --model qwen2.5vl:3b --goal "Open Notepad and type hello"
```

### Create a Desktop / Start Menu Shortcut

After placing `commet.exe` somewhere permanent, create a shortcut:

```powershell
$exe = "$env:LOCALAPPDATA\Commet\commet.exe"
$shell = New-Object -ComObject WScript.Shell

$desktop = [Environment]::GetFolderPath("Desktop")
$lnk = $shell.CreateShortcut("$desktop\Commet.lnk")
$lnk.TargetPath = $exe
$lnk.Arguments = "--voice"
$lnk.WorkingDirectory = Split-Path $exe
$lnk.IconLocation = "$exe,0"
$lnk.Save()

$startMenu = [Environment]::GetFolderPath("Programs")
$lnk2 = $shell.CreateShortcut("$startMenu\Commet.lnk")
$lnk2.TargetPath = $exe
$lnk2.Arguments = "--voice"
$lnk2.WorkingDirectory = Split-Path $exe
$lnk2.IconLocation = "$exe,0"
$lnk2.Save()
```

Because no-argument launch already defaults to GUI/voice mode, `--voice` in the shortcut is optional and explicit.

## Quick Start

### Launch the HUD (GUI + Voice Mode)

```powershell
.\target\release\commet.exe
```

Or explicitly:

```powershell
.\target\release\commet.exe --voice
```

On first use:

1. Click the **Settings / sliders** icon on the HUD pill to open the Connection drawer.
2. Pick a provider preset: **Ollama**, **Gemini**, **OpenAI**, or **WebSocket**.
3. Enter the endpoint URL and model name.
4. Enter an API key if the provider requires one.
5. Choose **Snapshot** or **Live stream** mode.
6. Click **Apply & Connect** (or press `Enter`). Settings are saved for future launches.

Then speak a command. If a wake word is configured, start with it; otherwise speak the command directly. Say `exit commet` to close, or press `F12` / `Ctrl+Alt+X`.

### Run a Single Goal from the CLI

Local Ollama example:

```powershell
.\target\release\commet.exe --model qwen2.5vl:3b --goal "Open Notepad and type hello"
```

Gemini example:

```powershell
$env:COMMET_API_KEY = "YOUR_GEMINI_API_KEY"
.\target\release\commet.exe `
  --transport http `
  --api-url "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions" `
  --model "gemini-3.5-flash-lite" `
  --goal "Open YouTube on Chrome"
```

OpenAI example:

```powershell
$env:COMMET_API_KEY = "YOUR_OPENAI_API_KEY"
.\target\release\commet.exe `
  --transport http `
  --api-url "https://api.openai.com/v1/chat/completions" `
  --model "gpt-4o" `
  --goal "Open Calculator and calculate 12 * 8"
```

## Connecting to AI Models

Commet sends a screenshot, UI Automation tree, recent actions, and the task record to an OpenAI-compatible chat completions endpoint and expects JSON in return. The endpoint must support vision/image input for desktop tasks.

### Local Ollama Endpoint

Start Ollama locally and make sure a vision-capable model is available:

```powershell
ollama serve
ollama pull qwen2.5vl:3b
```

Default local endpoint:

```text
http://localhost:11434/v1/chat/completions
```

Use it from CLI:

```powershell
.\target\release\commet.exe `
  --transport http `
  --api-url "http://localhost:11434/v1/chat/completions" `
  --model "qwen2.5vl:3b" `
  --goal "Open Notepad and type hello"
```

Notes:

- No API key is required for a local Ollama endpoint.
- Use a model that supports image input and reliably follows JSON instructions.
- Voice transcription requires `input_audio` support on the configured endpoint/model; many local vision-only models do not provide that.

### Gemini (OpenAI-Compatible Endpoint)

Endpoint:

```text
https://generativelanguage.googleapis.com/v1beta/openai/chat/completions
```

Model example:

```text
gemini-3.5-flash-lite
```

PowerShell:

```powershell
$env:COMMET_API_KEY = "YOUR_GEMINI_API_KEY"

.\target\release\commet.exe `
  --transport http `
  --api-url "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions" `
  --model "gemini-3.5-flash-lite" `
  --goal "Open Notepad and type hello"
```

Gemini is also suitable for voice mode because the same endpoint accepts audio input for transcription. Commet uses low reasoning effort for planning on Gemini to keep latency down.

### OpenAI / vLLM / Other OpenAI-Compatible APIs

Any endpoint implementing `POST` chat completions with image content URLs and JSON responses can work:

```powershell
$env:COMMET_API_KEY = "YOUR_API_KEY"

.\target\release\commet.exe `
  --transport http `
  --api-url "https://api.openai.com/v1/chat/completions" `
  --model "gpt-4o" `
  --goal "Open Calculator"
```

For a local vLLM or LM Studio style server, point `--api-url` at its OpenAI-compatible chat completions route and provide a vision-capable model.

### WebSocket Transport

Commet also supports a persistent bidirectional WebSocket connection:

```powershell
.\target\release\commet.exe `
  --transport ws `
  --ws-url "ws://127.0.0.1:8080/ws" `
  --model "your-model" `
  --goal "Open Notepad and type hello"
```

The WebSocket server is expected to implement Commet's `vision_step` message protocol (goal, UI tree, recent actions, task record, JPEG base64) and return JSON actions. See [`docs/SKYDIVE_ALIGNMENT.md`](docs/SKYDIVE_ALIGNMENT.md) for architecture details.

### Using the HUD Connection Drawer

Click the **Settings** icon on the HUD pill. The Connection drawer provides:

- Provider chips: **Ollama**, **Gemini**, **OpenAI**, **WebSocket**
- Endpoint URL field
- Model field
- API key field
- **Snapshot** / **Live stream** mode chips
- **Apply & Connect** button
- `Enter` applies, `Esc` collapses

Changes are applied live without restarting Commet where possible.

### Settings Persistence and Precedence

Saved settings live in:

```text
%APPDATA%\commet\config.json
```

They include endpoint, model, API key, transport mode, and stream mode. Writes are atomic. Override the path with `COMMET_CONFIG_PATH`.

Precedence:

1. Explicit CLI flags / environment variables
2. Saved settings from the HUD
3. Built-in defaults

Built-in defaults:

| Setting | Default |
|---|---|
| Transport | `http` |
| HTTP URL | `http://localhost:11434/v1/chat/completions` |
| WebSocket URL | `ws://127.0.0.1:8080/ws` |
| Model | `llama3.2-vision` |
| Stream mode | `snapshot` |
| Capture size | `1280x720` |
| JPEG quality | `80` |
| Max steps | `30` |
| Voice VAD threshold | `0.018` |

### Snapshot vs Continuous Stream

| Mode | Behavior | Best for |
|---|---|---|
| `snapshot` | Captures one fresh DXGI JPEG right before each step | Lowest token usage and simplest setup |
| `continuous` | Captures up to 8 fps, publishes changed frames plus a 1.5 s heartbeat, and waits for a post-action frame | Live WebSocket sessions and lower perceived latency |

Set via CLI `--stream-mode continuous`, the HUD chip, or `COMMET_STREAM_MODE=continuous`.

## Voice Mode

Voice mode is silent (no TTS) and hands-free:

- Captures microphone audio through WASAPI via `cpal`.
- Applies adaptive noise-floor voice activity detection.
- Buffers pre-roll so the start of speech is not clipped.
- Sends utterances to the configured model endpoint as `input_audio`.
- Supports mid-task barge-in: an actionable new command can interrupt the current task.
- Optional wake word: `--wake-word commet` or `COMMET_WAKE_WORD=commet`. When set, commands must begin with the wake word; background chatter/music is ignored.
- Spoken control commands include:
  - `exit commet` / `close commet` / `quit` / `exit`
  - `clear screen` / `clear drawings`
  - `stop` / `cancel` / `abort`

Because transcription uses the active chat endpoint, voice mode needs an endpoint/model that accepts audio input (for example Gemini or another audio-capable OpenAI-compatible API).

## HUD and Tray Controls

- **Pill HUD:** compact status, current goal/action, step count, and latency.
- **Drawer:** settings, provider presets, endpoint/model/API key fields, stream mode, and Apply & Connect.
- **Hide button / Tray:** hiding minimizes to the system tray.
- **Left-click tray icon:** reopen the HUD.
- **Right-click tray icon:** `Show HUD`, `Settings...`, `Hide HUD to Tray`, `Exit Commet`.
- **Tray recovery:** re-registers after Explorer restarts.
- **Kill switch:** `F12` or `Ctrl+Alt+X` releases held inputs and shuts down gracefully.
- **Capture exclusion:** HUD and overlays use `WDA_EXCLUDEFROMCAPTURE` so the agent does not see them in screenshots.

## CLI Reference

```text
commet [OPTIONS]
```

| Flag | Env var | Default | Description |
|---|---|---|---|
| `--goal <TEXT>` | — | none | Natural-language desktop goal. If omitted, GUI/voice mode starts. |
| `--voice` | — | `false` | Enable silent hands-free voice command mode. |
| `--stream-mode <snapshot\|continuous>` | `COMMET_STREAM_MODE` | saved / `snapshot` | Per-step snapshot or continuous change-gated capture. |
| `--vad-threshold <FLOAT>` | — | `0.018` | Voice activity RMS threshold (`0.005` - `0.1`). |
| `--wake-word <WORD>` | `COMMET_WAKE_WORD` | none | Optional wake word prefix for voice mode. |
| `--transport <http\|ws>` | `COMMET_TRANSPORT` | saved / `http` | HTTP chat completions or WebSocket transport. |
| `--api-url <URL>` | `COMMET_API_URL` | saved / local Ollama | OpenAI-compatible HTTP endpoint. |
| `--ws-url <URL>` | `COMMET_WS_URL` | saved / `ws://127.0.0.1:8080/ws` | WebSocket endpoint. |
| `--api-key <KEY>` | `COMMET_API_KEY` | saved / empty | API key; optional for local Ollama. |
| `--model <NAME>` | `COMMET_MODEL` | saved / `llama3.2-vision` | Vision model identifier. |
| `--target-width <PX>` | `COMMET_TARGET_WIDTH` | `1280` | Downscaled image width sent to the model. |
| `--target-height <PX>` | `COMMET_TARGET_HEIGHT` | `720` | Downscaled image height sent to the model. |
| `--jpeg-quality <1-100>` | `COMMET_JPEG_QUALITY` | `80` | JPEG quality. |
| `--max-steps <N>` | — | `30` | Maximum vision-action steps per task. |
| `--settle-ms <MS>` | — | `80` | Base wait after input; Commet also enforces action-specific minimum settle floors. |

Show built-in help:

```powershell
.\target\release\commet.exe --help
```

## Safety, Scope, and Privacy

### Scope and action safety

- Only launch apps the user asked for. Unrequested launches are blocked and recorded.
- Shell app-launch attempts for unrequested apps are blocked.
- Destructive shell commands are blocked before execution.
- Duplicate launches are prevented; existing app windows are focused instead.
- Repeated no-progress actions are stopped by the loop breaker.
- `done` claims are verified against a fresh screenshot and task record; refusals are rejected.
- `F12` / `Ctrl+Alt+X` aborts at any time.

### Privacy and local data

- **Screen frames stay in memory.** No screenshots or video clips are written to disk by Commet.
- **Settings** including API keys are stored locally at `%APPDATA%\commet\config.json` (override with `COMMET_CONFIG_PATH`) and are not part of the repository.
- **Diagnostics** are stored locally at `%APPDATA%\commet\crash.log` (override with `COMMET_CRASH_LOG`). They contain lifecycle events, task status, and action record entries—not screenshots.
- **Voice audio** is captured and sent in memory to your configured transcription endpoint; it is not written to disk.
- Git ignores `.env`, `.env.*` (except `.env.example`), `*.log`, local config files, `crash.log`, `*.pem`, `*.key`, and `target/`. Never commit real API keys or private logs.

## Troubleshooting

| Symptom | Things to check |
|---|---|
| Local Ollama request fails | Is `ollama serve` running? Is the model pulled? Does the model support images? |
| Model returns invalid JSON or no actions | Use a stronger vision/JSON-following model; verify the endpoint speaks OpenAI-compatible chat completions with image input. |
| Gemini returns 401/403 | Check the API key and that the URL is `https://generativelanguage.googleapis.com/v1beta/openai/chat/completions`. |
| Voice ignores commands | Use an audio-capable endpoint/model; check microphone permissions; lower or raise `--vad-threshold`; verify wake word if configured. |
| Screenshot is black | The app may be protected/DRM content, or your desktop may be on the secure desktop. Make sure the target is on the primary display. |
| Click misses a control | Model may be using stale coordinates or a canvas app without UIA elements; retry with a clearer goal or check the selected model. |
| App opens twice | Duplicate launch suppression uses recent-launch cooldowns; report the exact app so its identity aliases can be extended. |
| HUD hidden and no tray icon | Run Commet again or check `crash.log`; tray registration is retried and recovered after Explorer restarts. |
| Settings didn't persist | Check `%APPDATA%\commet\config.json` existence/permissions; click **Apply & Connect**. |
| Need diagnostics | Check `%APPDATA%\commet\crash.log` or set `COMMET_CRASH_LOG` to a custom path. |

Logging level can be increased with `RUST_LOG=debug` when running from a terminal.

## Development and Testing

Standard build and test commands:

```powershell
cargo fmt --all -- --check
cargo check
cargo test --quiet -- --skip first_capture_skips_black_frame --skip bench_capture_resolutions
cargo build --release
```

The skipped tests are manual/benchmark capture tests. An ignored live Notepad reuse test can be run explicitly:

```powershell
cargo test live_notepad_launch_reuses_existing_window -- --ignored --nocapture --test-threads=1
```

Live GUI verification is manual: run the release executable and exercise the HUD, tray, voice, or a test goal such as "Open Notepad and type hello".

## Project Structure

```text
src/
  main.rs          CLI parsing, GUI/voice mode loop, single-goal mode
  agent.rs         task loop, task record, scope guard, action dispatch,
                   typing dedupe, settle timing, loop breaker, completion checks
  vision.rs        model prompts, JSON parsing, HTTP/WebSocket clients,
                   planner/action schema, completion verifier
  input.rs         Win32 pointer/keyboard/hotkey/scroll/stroke/lock helpers,
                   app launch and focus logic, hidden PowerShell shell runner
  capture.rs       DXGI Desktop Duplication, SIMD resize, JPEG encoding,
                   continuous change-gated frame stream
  uia.rs           foreground Windows UI Automation tree snapshot
  canvas.rs        click-through transparent annotation overlay
  voice.rs         WASAPI microphone capture, adaptive VAD, audio transcription
  config.rs        persistent settings under %APPDATA%\commet\config.json
  diagnostics.rs   panic hook and timestamped event log
  hud/
    state.rs       HUD/endpoint state, presets, validation
    layout.rs      DPI-scaled geometry and hit testing
    render.rs      double-buffered GDI renderer
    tray.rs        system tray icon and menu
    window.rs      Win32 HUD window, drawer controls, message pump
    mod.rs         HudHandle lifecycle and shutdown
assets/
  commet.ico            application/tray icon
  commet.exe.manifest   Per-Monitor V2 DPI awareness manifest
docs/
  SKYDIVE_ALIGNMENT.md  architecture mapping and implementation notes
```

## Additional Documentation

- [`docs/SKYDIVE_ALIGNMENT.md`](docs/SKYDIVE_ALIGNMENT.md) — detailed architecture mapping to real-time desktop agents, transport modes, reliability fixes, and implementation notes.

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
