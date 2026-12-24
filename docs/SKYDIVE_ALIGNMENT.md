# Skydive ↔ Commet Alignment

Research date: 2026-12-22. Goal: make Commet's desktop agent behave like OpenAI
Skydive (launched Dec 14, 2026; Windows Dec 18, 2026) within Commet's
Rust/Windows stack, while keeping the existing HTTP endpoint and HUD settings
workflow.

## 1. How Skydive works (research summary)

Skydive is **not a new model** — it is powered by `GPT-6.1 Terra` with a rebuilt
realtime inference stack and client. The important architectural differences
from classic screenshot-per-step agents:

| Capability | Classic turn-based agent (old Commet) | OpenAI Skydive |
| --- | --- | --- |
| Screen input | One screenshot per step | Continuous live desktop video stream, including while actions run |
| Voice input | Local VAD → STT transcript → text prompt | Continuous audio tokens straight into the model (no transcript hop) |
| Modalities | Text + image per turn | Video, audio, reasoning, and tool calls interleaved in one stream |
| Latency | Wait for full utterance, then think, then act | Often starts acting while the user is still speaking; watches effects while acting |
| Turn taking | Task blocks until finished | User input wins: moving mouse / typing pauses or takes control |
| Output overlay | Minimal status | Can show text, drawings, and annotations (e.g. circle a target) in custom colors |
| Safety | None / post-hoc | Synchronous first-tier probe before actions, escalates flagged items to a reasoning check; separate review pause for sensitive actions |
| Performance | ~11 min OSWorld 2.1 task | ~2 min (~5x), perceive-to-click up to 17x–26x faster |

Third-party inspections (unconfirmed by OpenAI) observed ~30 fps capture,
H.264/WebRTC transport, ~1024×664 frames, short text commands over a data
channel, reasoning steps around a quarter second, 3–5 visual updates/sec, and
visual-change → first-action latency under 500 ms. Open-source Freefall takes a
different approach (change-gated screenshots, STT transcripts, a fast decision
model plus planner, rule-based safety gate). Commet currently follows the
Freefall-style hybrid path with direct HTTP models, and can add a true realtime
transport next.

Privacy note: OpenAI states Skydive does not store, retain, or train on screen
video or microphone audio; it may retain transcript, text screen summary, and
action records if safety-flagged. Commet keeps capture purely in memory.

## 2. What Commet implements now

| Skydive principle | Commet implementation |
| --- | --- |
| Continuous desktop awareness | `capture::ContinuousFrameStream` captures up to 8 fps via DXGI, publishes **change-gated** frames (JPEG hash dedup) with a 1.5 s heartbeat and timestamps. Live frames are pushed to WebSocket sessions both while idle and while a task executes; `agent` waits for frames captured *after* the previous action so it never reasons about a stale screen. |
| Annotations on screen | `AgentAction::Annotate` + `canvas.rs` transparent, click-through, capture-excluded overlay draws arrows, circles, rects, and text with custom colors; visible in the foreground. |
| User input wins / barge-in | Background VAD + concurrent STT while a task runs; verified wake-word barge-in cancels the current task and starts the new command. `F12` / `Ctrl+Alt+X` triggers a cooperative shutdown instead of an abrupt `process::exit`. |
| Start acting promptly | Fast cancel-on-barge-in, 200 ms stream pump, low settle delay, UIA snapshot capped at 900 ms, persistent DXGI capturer, HTTP/2 keep-alive. |
| Synchronous safety probe | `agent::unsafe_shell_reason` blocks destructive OS-level shell commands before execution; `agent::looks_like_refusal` rejects excuse/refusal `done` summaries; `vision::verify_done` re-inspects a fresh post-completion screenshot and rejects false completion (up to 3 retries). |
| Honest completion | A task is only logged `Goal complete` after passing refusal detection and visual verification; otherwise it is retried or reported `FAILED` / `NOT DONE`. |
| Credential continuity | HUD Connection drawer **Apply & Connect** persists endpoint, model, API key, transport, and stream mode to `%APPDATA%\commet\config.json` (atomic write); startup restores them, CLI flags/env still override. |
| Recoverable HUD / clean lifecycle | Dark-glass HUD (`src/hud/`) runs on one GUI thread with a tray icon, `PerMonitorV2` manifest + `WM_DPICHANGED` handling, graceful `WM_CLOSE` → `DestroyWindow` → `WM_QUIT`, panic guards, and `%APPDATA%\commet\crash.log` diagnostics. |

### Mona Lisa false-done diagnosis

Live log `commet-voice.log` showed the model receiving “draw a Mona Lisa
painting on MS Paint” five times and answering with a `done` action and excuses
(“beyond the capability of simple automated mouse/keyboard actions”, “beyond
feasible scope”, “left the canvas ready for your creative touch”), never
issuing a draw/launch/shell action. Old `agent.rs` logged every `Done` as
`Goal complete`. Fixes:

1. Refusal/excuse summaries are rejected before claiming completion.
2. Non-refusal `done` is verified against a fresh screenshot; missing artwork
   is rejected with the verifier's reason fed back as history.
3. System prompt forbids refusing/giving up and gives a concrete working recipe:
   download a reference image and open it in MS Paint (or draw with
   click/drag/canvas tools), then confirm it is visible on the canvas.
4. After 3 rejected/failed attempts the task ends as `FAILED` (not `Goal
   complete`).

## 3. Next phase: true realtime audio+video transport

The remaining gap to Skydive is the transport: Commet still captures voice as
VAD utterances → WAV → STT endpoint, then sends text+screenshot per step.
Adding a `live` transport would stream PCM audio and JPEG frames directly into
one bidirectional session and receive tool calls back.

Verified protocol notes (from Antigravity research, Dec 22 2026):

### Gemini Live (`BidiGenerateContent` WebSocket)

- Endpoint: `wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key=KEY`
  (or `x-goog-api-key` header).
- Live audio+vision models: `models/gemini-3.1-flash-live-preview`,
  `models/gemini-2.5-flash-native-audio-latest`.
- Handshake `{"setup": {...}}`, wait for `{"setupComplete": {}}` before media.
- Send `realtimeInput.mediaChunks` containing base64 `image/jpeg` and/or
  `audio/pcm;rate=16000` (PCM16 LE mono) chunks — one top-level key per message.
- Tool calls arrive as `toolCall.functionCalls`; respond with `toolResponse`.
- Gotchas: native-audio Live models reject `responseModalities: ["TEXT"]` with
  WS close `1007`; use `["AUDIO"]` + `outputAudioTranscription` + function
  declarations for a silent HUD. `AQ.`-style keys may need header auth instead
  of `?key=`; free-tier quota applies.

### OpenAI Realtime (alternative)

- `wss://api.openai.com/v1/realtime?model=<id>`; audio+vision models include
  `gpt-realtime-2.1` / `gpt-realtime-2.1-mini` (`GPT-Live-1.2` for full-duplex
  voice+live video).
- Audio: `input_audio_buffer.append` (24 kHz PCM16 mono base64).
- Video: `conversation.item.create` with `input_image` data URL, followed by
  `response.create`.

Implementation plan for phase 2:

1. Add `voice::spawn_pcm_stream` (16 kHz mono PCM16 chunks from cpal, reusing
   the existing band-pass/resampler).
2. Add `vision::LiveClient` speaking Gemini Live `setup` / `realtimeInput` /
   `toolCall`; map declarations to existing `AgentAction`s.
3. Replace snapshot calls in `agent` with event-driven `next_actions` fed by
   the change-gated frame stream; allow early speculative actions.
4. Optional: local wake-word/VAD gate before upstream audio to save quota.
5. User-takeover detection (pause when the user moves the mouse or types) needs
   injected-input tagging; defer until transport is live-tested.

## 4. HUD, tray, and lifecycle hardening (2026-12-23)

### What looked like a crash
The live log for the last session ended cleanly at `05:46:44Z` with exit code 0
after the voice phrase "close yourself". No panic, WER dump, or crash log
existed. The real failures were lifecycle and visibility bugs:

- Closing the HUD via its `X` button, tray Exit, or the `F12` hook called
  `std::process::exit(0)` (or dropped the window through an incomplete
  `WM_CLOSE` path), bypassing cleanup and sometimes terminating mid-work.
- If the tray icon was missing or Explorer restarted, a hidden HUD could never
  be reopened because there was no `TaskbarCreated` handling.
- A closed audio channel broke the voice loop instead of reporting an error and
  exiting cleanly.

### Replacement architecture
- `src/hud/{state,layout,render,tray,window,mod}.rs` replaces the monolithic
  `src/overlay.rs`. One GUI thread owns every window, GDI handle, and tray call;
  agent threads only update mutex-guarded `HudState` and post `WM_APP_UPDATE`.
- **Dark-glass Skydive-style pill/drawer** with cached GDI resources and a
  compatible-bitmap back buffer; animated waveform/status badge; provider and
  stream chips; native EDIT fields with dark theming; hover/press/focus states;
  DPI-scaled geometry with `WM_DPICHANGED`.
- **Tray integration:** left-click shows/reopens; right-click offers Show HUD /
  Settings... / Hide HUD to Tray / Exit Commet. Hiding is refused unless the tray
  icon is actually registered; `TaskbarCreated` re-adds the icon after an
  Explorer restart; a 2 s watchdog retries registration while hidden; a one-time
  balloon explains how to reopen.
- **Cooperative shutdown:** tray Exit sets the watch channel and posts
  `WM_CLOSE`; `F12`/`Ctrl+Alt+X` only sets the request after releasing held
  inputs. Main/agent loops select on `hud.wait_for_exit()`, HUD `WM_CLOSE`
  destroys the window, `WM_DESTROY` removes the tray icon, and the HUD thread is
  joined before exit. The GUI thread and window procedure are panic-guarded.
- **Installable DPI/awareness:** `assets/commet.exe.manifest` embeds
  `PerMonitorV2` (`dpiAwareness`) plus `dpiAware true/pm` fallback, long-path
  awareness, and `asInvoker`; `enable_per_monitor_dpi()` verifies/changes the
  effective context at startup.
- **Diagnostics:** `src/diagnostics.rs` installs a panic hook and writes
  timestamped lifecycle/tray/settings/exit events to `%APPDATA%\commet\crash.log`
  (`COMMET_CRASH_LOG` override); local logs/config remain gitignored.
- **Retries:** `src/vision.rs` adds bounded exponential backoff (4 attempts,
  honoring numeric `Retry-After`) for transient 429/5xx/transport failures.
- **Settings persistence:** `config::persist_endpoint(...) -> Result<()>` is now
  surfaced in the HUD error footer if saving fails, instead of being silently
  logged and ignored.

## 5. Smooth pointer control, drawing, and compact HUD (2026-12-24)

- **Pointer actuation (`src/input.rs`):** every click/double/right click eases to
  its target in small `SendInput` absolute moves, pauses for hover/focus to
  settle, then holds the button for 38–60 ms before release. Drag presses at the
  exact start, holds, traces an eased pixel path, and releases at the end so
  Paint strokes, sliders, and selections receive the full movement rather than
  two teleport jumps.
- **Freehand `stroke` action:** `{"action":"stroke","points":[[x,y],...]}` (2–96
  points, prompt recommends 2–48) is converted into a Catmull-Rom curve and
  traced at steady speed (~11 ms per move), giving smooth brush/pencil strokes.
  `move` now moves the real cursor, not only the annotation overlay.
- **Scrolling:** `scroll` accepts optional `x`,`y`; the pointer glides over that
  pane, emits wheel notches one at a time, then restores the user's cursor.
  Legacy `{action:"scroll",delta}` payloads still work and scroll at the current
  cursor (or the last pointer target) — the old jump-to-screen-center hack is
  gone.
- **No duplicate launches, no console flashes:** `launch_target` first
  enumerates visible top-level windows (excluding Commet itself), matches
  process executable names first, and only falls back to whole-app title
  suffixes (never loose substrings, so a tab titled "How to paint..." is not
  mistaken for Paint). For argument-less launches of an already-open app
  (Paint, Notepad, Chrome, Explorer, etc.) it restores and foregrounds the
  existing window instead of spawning another; explicit args still launch
  normally. Store/MSIX targets such as Notepad are resolved through their
  `%LOCALAPPDATA%\Microsoft\WindowsApps\<stem>.exe` execution alias before
  `ShellExecuteW` so they activate inside their package instead of failing on
  missing package runtime DLLs. The agent additionally enforces a recent-launch
  cooldown (12 s) and routes simple shell app launches (`Start-Process notepad`,
  `start notepad`, `cmd /c start notepad`, bare `notepad.exe`) through the same
  `launch_target` path, including repeated-launch prompt warnings and loop
  detection. General shell commands run through `powershell.exe` with
  `CREATE_NO_WINDOW` (no PowerShell/cmd console flash) and short cooldown
  suppression for identical commands.
- **Drawing prompt:** the system prompt no longer suggests downloading a
  reference image for drawing tasks. It now requires native Paint strokes/drags
  built in layers and forbids image download/import unless the user explicitly
  asks to import one. Planning `max_tokens` is raised to 1024 for stroke batches.
- **Compact HUD:** pill reduced to 360×68 logical px (was 560×90), expanded
  drawer to 360×360 logical px (was 560×432): 450×85 / 450×450 physical at 125%
  DPI. Type scale, badge, buttons, fields, chips, and spacing were tightened
  together; the compact pill's step readout shows only its leading segment
  (e.g. `Step 3/30`) so status and progress never collide.
- **Focused form fields / Gmail compose:** the UIA tree marks the
  keyboard-focused element with `FOCUSED` and emits a first-class
  `FocusedElement:` line even when Gmail/Chrome's focused compose field falls
  past the first-300-element walk. The user prompt highlights that focused
  control, instructs the model to type into focused fields instead of clicking
  them again, and warns on repeated clicks (including slight coordinate
  jitter) and repeated click→type cycles. The agent stuck-loop breaker uses the
  same semantic checks so repeated Subject/To/Body clicks cannot loop forever.
- **Ground-truth task record, scope, exact typing, settle timing, and
  planning:** each task records the user request plus every
  executed/skipped/blocked action and current ActiveWindow/FocusedElement
  observation (`TaskRecord`), surfaces the latest entries to the model and
  verifier, and mirrors them as `task` events in the diagnostics log. Launch
  and shell app-launch actions are rejected unless the goal names or clearly
  implies that app, so "type hello" cannot open Notepad. Long/partial type
  retries are deduplicated against text already injected into the focused
  field (preventing `hellollo`), and `type_text` is verified to emit exactly
  one keydown/keyup pair per character. Action-specific settle floors
  (type 450 ms, click 260 ms, drag/scroll ~220 ms, hotkey 350 ms, navigation
  900 ms, launch 1200 ms) gate the next screenshot/stream frame. The model
  returns a concise `thought` plan with its actions, Gemini uses low
  reasoning effort, and the previous thought is carried into the task record.

## Sources

- OpenAI — Meet Skydive: `https://openai.com/index/meet-skydive/`
- OpenAI Help — Using Skydive on Mac and Windows:
  `https://help.openai.com/en/articles/20001745-using-skydive-on-mac-and-windows`
- OpenAI Deployment Safety — GPT-6.1 Terra / Skydive:
  `https://deploymentsafety.openai.com/gpt-6-1-terra/skydive`
- Third-party architecture inspection:
  `https://www.its-tahir.com/blog/how-openai-skydive-works`
- Freefall deep dive:
  `https://cuizhanming.com/freefall-deep-dive-skydive-capabilities-and-how-freefall-builds-a-similar-agent`
- Google AI for Developers — Gemini Live API (`BidiGenerateContent`):
  `https://ai.google.dev/`
- OpenAI Platform — Realtime API: `https://platform.openai.com/docs/guides/realtime`
