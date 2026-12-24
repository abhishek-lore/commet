#![cfg_attr(all(not(debug_assertions), not(test)), windows_subsystem = "windows")]

mod agent;
mod canvas;
mod capture;
mod config;
mod diagnostics;
mod hud;
mod input;
mod uia;
mod vision;
mod voice;

use anyhow::Result;
use canvas::CanvasHandle;
use capture::{ContinuousFrameStream, DxgiCapturer};
use clap::{Parser, ValueEnum};
use hud::{EndpointConfig, HudHandle};
use reqwest::Client;
use std::time::Duration;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use vision::VisionClient;

#[derive(Debug, Clone, ValueEnum)]
enum TransportMode {
    /// Local or remote OpenAI-compatible HTTP/2 endpoint (e.g. Ollama, vLLM, OpenAI).
    Http,
    /// Persistent bidirectional WebSocket stream (ws:// or wss://).
    Ws,
}

#[derive(Debug, Clone, ValueEnum)]
enum StreamMode {
    /// Capture one fresh DXGI JPEG right before each step (lowest token cost).
    Snapshot,
    /// Continuous change-gated capture in RAM, streamed over WebSocket/live transport.
    Continuous,
}

#[derive(Parser, Debug)]
#[command(name = "commet", about = "Low-latency Windows computer-use agent")]
struct Cli {
    /// Natural-language task for the agent to execute on your desktop.
    #[arg(long)]
    goal: Option<String>,

    /// Enable silent hands-free voice command mode (cpal + adaptive VAD, no TTS).
    #[arg(long, default_value_t = false)]
    voice: bool,

    /// Screen capture mode: `snapshot` (per-step) or `continuous` (live change-gated stream).
    #[arg(long, value_enum, env = "COMMET_STREAM_MODE")]
    stream_mode: Option<StreamMode>,

    /// Minimum RMS energy threshold for voice activity detection (0.005 - 0.1).
    #[arg(long, default_value_t = 0.018)]
    vad_threshold: f32,

    /// Optional wake word prefix (e.g. "commet") to ignore music/background chatter.
    #[arg(long, env = "COMMET_WAKE_WORD")]
    wake_word: Option<String>,

    /// Transport mode: `http` (local Ollama / OpenAI HTTP) or `ws` (WebSocket streaming).
    #[arg(long, value_enum, env = "COMMET_TRANSPORT")]
    transport: Option<TransportMode>,

    /// OpenAI-compatible Chat Completions endpoint (used when `--transport http`).
    #[arg(long, env = "COMMET_API_URL")]
    api_url: Option<String>,

    /// WebSocket endpoint (used when `--transport ws`).
    #[arg(long, env = "COMMET_WS_URL")]
    ws_url: Option<String>,

    /// API key for the vision model (optional for local Ollama endpoints).
    /// Falls back to the API key saved from the HUD when omitted.
    #[arg(long, env = "COMMET_API_KEY", default_value = "")]
    api_key: String,

    /// Vision model identifier. Falls back to the saved HUD model when omitted.
    #[arg(long, env = "COMMET_MODEL")]
    model: Option<String>,

    /// Downscaled width sent to the vision model.
    #[arg(long, env = "COMMET_TARGET_WIDTH", default_value_t = 1280)]
    target_width: u32,

    /// Downscaled height sent to the vision model.
    #[arg(long, env = "COMMET_TARGET_HEIGHT", default_value_t = 720)]
    target_height: u32,

    /// JPEG quality (10-100).
    #[arg(long, env = "COMMET_JPEG_QUALITY", default_value_t = 80)]
    jpeg_quality: u8,

    /// Maximum vision-action steps before stopping.
    #[arg(long, default_value_t = 30)]
    max_steps: usize,

    /// Milliseconds to wait after each input before capturing next frame.
    #[arg(long, default_value_t = 80)]
    settle_ms: u64,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    // Enable per-monitor DPI awareness before creating any window (the HUD
    // queries DPI during creation and handles WM_DPICHANGED afterwards).
    let dpi_aware = input::enable_per_monitor_dpi();
    diagnostics::install_panic_hook();
    diagnostics::append_event(
        "app",
        &format!(
            "startup pid={} dpi_awareness_v2={dpi_aware} system_dpi={}",
            std::process::id(),
            unsafe { windows::Win32::UI::HiDpi::GetDpiForSystem() }
        ),
    );

    let cli = Cli::parse();
    input::spawn_kill_switch_hook();
    // Double-clicking the release executable (or launching it with no
    // arguments) opens the GUI HUD directly in voice mode instead of failing.
    let voice_mode = cli.voice || cli.goal.is_none();

    // Restore previously saved HUD settings (endpoint, model, stream mode, API key).
    // Explicit CLI flags / env vars always override the saved values.
    let saved = config::load().unwrap_or_default();
    let is_ws = match cli.transport {
        Some(TransportMode::Ws) => true,
        Some(TransportMode::Http) => false,
        None if cli.api_url.is_some() && cli.ws_url.is_none() => false,
        None if cli.ws_url.is_some() && cli.api_url.is_none() => true,
        None => saved.is_ws,
    };
    let continuous_stream = match cli.stream_mode {
        Some(StreamMode::Continuous) => true,
        Some(StreamMode::Snapshot) => false,
        None => saved.continuous_stream,
    };
    let active_url = if is_ws {
        cli.ws_url
            .or_else(|| {
                if saved.is_ws {
                    Some(saved.url.clone())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| config::DEFAULT_WS_URL.to_string())
    } else {
        cli.api_url
            .or_else(|| {
                if !saved.is_ws {
                    Some(saved.url.clone())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| config::DEFAULT_API_URL.to_string())
    };
    let active_model = cli
        .model
        .or_else(|| {
            if saved.model.trim().is_empty() {
                None
            } else {
                Some(saved.model.clone())
            }
        })
        .unwrap_or_else(|| config::DEFAULT_MODEL.to_string());
    let active_key = if cli.api_key.is_empty() {
        saved.api_key.clone()
    } else {
        cli.api_key.clone()
    };
    if !active_key.is_empty() {
        info!(
            config = %config::config_path().display(),
            "Restored saved settings (API key loaded from disk)"
        );
    }

    let initial_cfg = EndpointConfig {
        is_ws,
        continuous_stream,
        url: active_url.clone(),
        model: active_model.clone(),
        api_key: active_key.clone(),
    };

    // Live change-gated capture thread (8 FPS internal, duplicates dropped + heartbeat).
    const LIVE_STREAM_FPS: u64 = 8;
    let mut active_stream: Option<ContinuousFrameStream> = if initial_cfg.continuous_stream {
        Some(ContinuousFrameStream::start(
            cli.target_width,
            cli.target_height,
            cli.jpeg_quality,
            LIVE_STREAM_FPS,
        ))
    } else {
        None
    };

    let mut active_url = active_url;
    let mut active_model = active_model;
    let mut active_key = active_key;

    let mut vision = if is_ws {
        VisionClient::new_ws(active_url.clone(), active_key.clone(), active_model.clone()).await?
    } else {
        VisionClient::new_http(active_url.clone(), active_key.clone(), active_model.clone())?
    };

    if voice_mode {
        let (hud, mut cfg_rx) = HudHandle::spawn("Listening for voice command...", initial_cfg);
        let canvas = CanvasHandle::spawn();
        let mut rx = voice::spawn_vad_listener(cli.vad_threshold)?;
        let stt_http = Client::builder().timeout(Duration::from_secs(20)).build()?;
        diagnostics::append_event("app", "voice mode started");

        info!("Silent voice mode active (no TTS). Speak a command or press F12 to quit.");
        let mut pending_wav: Option<Vec<u8>> = None;
        let mut pending_goal: Option<String> = None;
        let mut frame_capturer: Option<DxgiCapturer> = None;
        let mut last_pushed_seq: u64 = 0;
        'voice: loop {
            if input::is_kill_switch_pressed() || hud.exit_requested() {
                info!("Shutdown requested while waiting for voice command.");
                diagnostics::append_event("exit", "voice loop exit requested while idle");
                hud.update("CLOSING", "Shutting down", "Goodbye");
                tokio::time::sleep(Duration::from_millis(350)).await;
                break 'voice;
            }

            let transcribe_result = if let Some(goal) = pending_goal.take() {
                Ok(goal)
            } else {
                let wav = if let Some(w) = pending_wav.take() {
                    w
                } else {
                    tokio::select! {
                        _ = hud.wait_for_exit() => {
                            info!("Shutdown requested while waiting for voice command.");
                            diagnostics::append_event("exit", "exit requested in voice idle select");
                            hud.update("CLOSING", "Shutting down", "Goodbye");
                            tokio::time::sleep(Duration::from_millis(350)).await;
                            break 'voice;
                        }
                        Some(new_cfg) = cfg_rx.recv() => {
                            info!(url = %new_cfg.url, model = %new_cfg.model, is_ws = new_cfg.is_ws, "Applying live HUD endpoint");
                            let rebuilt = if new_cfg.is_ws {
                                VisionClient::new_ws(new_cfg.url.clone(), new_cfg.api_key.clone(), new_cfg.model.clone()).await
                            } else {
                                VisionClient::new_http(new_cfg.url.clone(), new_cfg.api_key.clone(), new_cfg.model.clone())
                            };
                            match rebuilt {
                                Ok(client) => {
                                    vision = client;
                                    active_url = new_cfg.url;
                                    active_model = new_cfg.model;
                                    active_key = new_cfg.api_key;
                                    if new_cfg.continuous_stream && active_stream.is_none() {
                                        frame_capturer = None;
                                        last_pushed_seq = 0;
                                        active_stream = Some(ContinuousFrameStream::start(
                                            cli.target_width,
                                            cli.target_height,
                                            cli.jpeg_quality,
                                            LIVE_STREAM_FPS,
                                        ));
                                    } else if !new_cfg.continuous_stream {
                                        active_stream = None;
                                        last_pushed_seq = 0;
                                    }
                                    hud.update("CONNECTED", &format!("Switched to {active_model}"), "Listening for voice command...");
                                }
                                Err(err) => {
                                    warn!("Failed to connect new endpoint: {err:#}");
                                    hud.update("CONNECT ERROR", &err.to_string(), "Check endpoint/key in Settings");
                                }
                            }
                            continue;
                        }
                        maybe_wav = rx.recv() => {
                            match maybe_wav {
                                Some(w) => w,
                                None => {
                                    error!("Voice audio input channel closed; exiting voice mode.");
                                    diagnostics::append_event("voice", "audio input channel closed");
                                    hud.update("ERROR", "Microphone stream ended", "Exiting voice mode");
                                    tokio::time::sleep(Duration::from_millis(350)).await;
                                    break 'voice;
                                }
                            }
                        }
                        _ = tokio::time::sleep(Duration::from_millis(200)) => {
                            // Stream only newly changed frames (plus heartbeat) to live sessions.
                            if let Some(stream) = &active_stream {
                                let seq = stream.latest_seq();
                                if seq != 0 && seq != last_pushed_seq {
                                    if let Some(jpeg) = stream.latest_jpeg() {
                                        last_pushed_seq = seq;
                                        let _ = vision.push_stream_frame(&jpeg).await;
                                    }
                                }
                            }
                            continue;
                        }
                    }
                };

                hud.update(
                    "TRANSCRIBING...",
                    "Processing spoken command",
                    "Silent mode (no TTS)",
                );
                let maybe_res = {
                    let fut = voice::transcribe_wav(
                        &stt_http,
                        &active_url,
                        &active_key,
                        &active_model,
                        &wav,
                    );
                    tokio::pin!(fut);
                    tokio::select! {
                        res = &mut fut => Some(res),
                        _ = hud.wait_for_exit() => {
                            info!("Shutdown requested during transcription.");
                            diagnostics::append_event("exit", "exit requested during transcription");
                            hud.update("CLOSING", "Shutting down", "Goodbye");
                            tokio::time::sleep(Duration::from_millis(350)).await;
                            break 'voice;
                        }
                        Some(next_wav) = rx.recv() => {
                            warn!("Voice barge-in during transcription; switching to new utterance.");
                            pending_wav = Some(next_wav);
                            None
                        }
                    }
                };
                let Some(res) = maybe_res else {
                    continue;
                };
                match res {
                    Ok(raw_goal) => match apply_wake_word(&raw_goal, cli.wake_word.as_deref()) {
                        Some(cmd) => Ok(cmd),
                        None => {
                            info!(%raw_goal, "Ignored audio (missing wake word)");
                            hud.update(
                                "LISTENING...",
                                "Say wake word + command",
                                "Press F12 or say 'exit commet'",
                            );
                            continue;
                        }
                    },
                    Err(err) => Err(err),
                }
            };

            match transcribe_result {
                Ok(goal) => {
                    let lower = goal.trim().trim_end_matches('.').to_ascii_lowercase();
                    if matches!(
                        lower.as_str(),
                        "exit"
                            | "quit"
                            | "exit commet"
                            | "exit comment"
                            | "close commet"
                            | "close comment"
                            | "stop listening"
                            | "close yourself"
                    ) {
                        info!(%goal, "Voice exit command received; closing.");
                        diagnostics::append_event("exit", &format!("voice command: {goal}"));
                        hud.update("CLOSING", "Exiting voice mode", "Goodbye");
                        tokio::time::sleep(Duration::from_millis(600)).await;
                        break 'voice;
                    }
                    if matches!(
                        lower.as_str(),
                        "clear" | "clear screen" | "clear drawings" | "clear overlay"
                    ) {
                        canvas.clear();
                        hud.update(
                            "LISTENING...",
                            "Screen cleared",
                            "Press F12 or say 'exit commet'",
                        );
                        continue;
                    }
                    if matches!(lower.as_str(), "stop" | "cancel" | "abort") {
                        hud.update("LISTENING...", "Stopped", "Ready for next command");
                        continue;
                    }

                    canvas.clear();
                    info!(%goal, "Voice command recognized");
                    hud.update("GOAL", &goal, "Starting desktop execution...");
                    let cfg = agent::AgentConfig {
                        goal,
                        max_steps: cli.max_steps,
                        settle_ms: cli.settle_ms,
                        target_width: cli.target_width,
                        target_height: cli.target_height,
                        jpeg_quality: cli.jpeg_quality,
                    };

                    // Run the task with verified voice barge-in: candidate audio is
                    // transcribed in the background while the task keeps running, so
                    // ambient noise never stalls execution. Only an actionable utterance
                    // cancels the current task.
                    let run_fut = agent::run_loop_with_capturer(
                        cfg,
                        &vision,
                        &hud,
                        &canvas,
                        active_stream.as_ref(),
                        Some(&mut frame_capturer),
                    );
                    tokio::pin!(run_fut);
                    let (barge_tx, mut barge_rx) =
                        tokio::sync::mpsc::unbounded_channel::<Result<String>>();
                    let mut barge_in_flight = false;
                    loop {
                        tokio::select! {
                            _ = hud.wait_for_exit() => {
                                warn!("Shutdown requested while task is running; interrupting.");
                                diagnostics::append_event("exit", "interrupted running task");
                                hud.update("ABORTED", "Shutdown requested", "Stopping engine");
                                tokio::time::sleep(Duration::from_millis(350)).await;
                                break 'voice;
                            }
                            res = &mut run_fut => {
                                if let Err(err) = res {
                                    warn!("Execution error: {err:#}");
                                    hud.update("ERROR", &err.to_string(), "Listening again...");
                                } else {
                                    hud.update("LISTENING...", "Waiting for next voice command", "Press F12 or say 'exit commet'");
                                }
                                break;
                            }
                            Some(next_wav) = rx.recv() => {
                                if !barge_in_flight {
                                    barge_in_flight = true;
                                    let http = stt_http.clone();
                                    let url = active_url.clone();
                                    let key = active_key.clone();
                                    let model = active_model.clone();
                                    let btx = barge_tx.clone();
                                    tokio::spawn(async move {
                                        let res = voice::transcribe_wav(&http, &url, &key, &model, &next_wav).await;
                                        let _ = btx.send(res);
                                    });
                                }
                                // Drop extra audio captured while a barge-in check is already running.
                            }
                            Some(res) = barge_rx.recv() => {
                                barge_in_flight = false;
                                match res {
                                    Ok(raw_goal) => {
                                        if let Some(cmd) = apply_wake_word(&raw_goal, cli.wake_word.as_deref()) {
                                            warn!(%cmd, "Actionable voice barge-in detected; interrupting current task.");
                                            pending_goal = Some(cmd);
                                            break;
                                        }
                                        info!(%raw_goal, "Ignored mid-task audio (missing wake word); resuming task.");
                                    }
                                    Err(err) => {
                                        info!("Ignored mid-task audio ({err:#}); resuming task.");
                                    }
                                }
                            }
                            _ = tokio::time::sleep(Duration::from_millis(250)) => {
                                // Keep streaming live screen updates into the model while the task runs.
                                if let Some(stream) = &active_stream {
                                    let seq = stream.latest_seq();
                                    if seq != 0 && seq != last_pushed_seq {
                                        if let Some(jpeg) = stream.latest_jpeg() {
                                            last_pushed_seq = seq;
                                            let _ = vision.push_stream_frame(&jpeg).await;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    info!("Ignored audio ({err:#})");
                    hud.update(
                        "LISTENING...",
                        "Waiting for voice command...",
                        "Press F12 or say 'exit commet'",
                    );
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
        diagnostics::append_event("app", "voice mode exiting");
        canvas.close();
        hud.close();
        diagnostics::append_event("app", "shutdown complete");
        return Ok(());
    }

    let goal = cli.goal.unwrap_or_default();
    let (hud, _cfg_rx) = HudHandle::spawn(&goal, initial_cfg);
    let canvas = CanvasHandle::spawn();
    let cfg = agent::AgentConfig {
        goal,
        max_steps: cli.max_steps,
        settle_ms: cli.settle_ms,
        target_width: cli.target_width,
        target_height: cli.target_height,
        jpeg_quality: cli.jpeg_quality,
    };
    diagnostics::append_event("app", "goal mode started");

    let res = tokio::select! {
        res = agent::run_loop(cfg, &vision, &hud, &canvas, active_stream.as_ref()) => res,
        _ = hud.wait_for_exit() => {
            warn!("Shutdown requested while task is running; interrupting.");
            diagnostics::append_event("exit", "interrupted headless goal");
            hud.update("ABORTED", "Shutdown requested", "Stopping engine");
            tokio::time::sleep(Duration::from_millis(350)).await;
            Ok(())
        }
    };
    canvas.close();
    hud.close();
    diagnostics::append_event("app", "shutdown complete");
    res
}

fn apply_wake_word(goal: &str, wake_word: Option<&str>) -> Option<String> {
    let Some(wake) = wake_word else {
        return Some(goal.to_string());
    };
    let w_low = wake.trim().to_ascii_lowercase();
    let g_low = goal.to_ascii_lowercase();
    let pos = g_low.find(&w_low)?;
    let after = goal[pos + w_low.len()..]
        .trim_start_matches(|c: char| c.is_whitespace() || c == ',' || c == ':');
    if after.is_empty() {
        None
    } else {
        Some(after.to_string())
    }
}
