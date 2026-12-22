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
| User input wins / barge-in | Background VAD + concurrent STT while a task runs; verified wake-word barge-in cancels the current task and starts the new command. `F12` / `Ctrl+Alt+X` kill-switch. |
| Start acting promptly | Fast cancel-on-barge-in, 200 ms stream pump, low settle delay, UIA snapshot capped at 900 ms, persistent DXGI capturer, HTTP/2 keep-alive. |
| Synchronous safety probe | `agent::unsafe_shell_reason` blocks destructive OS-level shell commands before execution; `agent::looks_like_refusal` rejects excuse/refusal `done` summaries; `vision::verify_done` re-inspects a fresh post-completion screenshot and rejects false completion (up to 3 retries). |
| Honest completion | A task is only logged `Goal complete` after passing refusal detection and visual verification; otherwise it is retried or reported `FAILED` / `NOT DONE`. |
| Credential continuity | HUD **Apply & Connect** persists endpoint, model, API key, transport, and stream mode to `%APPDATA%\commet\config.json` (atomic write); startup restores them, CLI flags/env still override. |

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
