mod agent;
mod capture;
mod input;
mod overlay;
mod uia;
mod vision;
mod voice;

use anyhow::{bail, Result};
use clap::{Parser, ValueEnum};
use overlay::{EndpointConfig, HudHandle};
use reqwest::Client;
use std::time::Duration;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use vision::VisionClient;

#[derive(Debug, Clone, ValueEnum)]
enum TransportMode {
    /// Local or remote OpenAI-compatible HTTP/2 endpoint (e.g. Ollama, vLLM, OpenAI).
    Http,
    /// Persistent bidirectional WebSocket stream (ws:// or wss://).
    Ws,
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

    /// Minimum RMS energy threshold for voice activity detection (0.005 - 0.1).
    #[arg(long, default_value_t = 0.018)]
    vad_threshold: f32,

    /// Transport mode: `http` (local Ollama / OpenAI HTTP) or `ws` (WebSocket streaming).
    #[arg(long, value_enum, env = "COMMET_TRANSPORT", default_value_t = TransportMode::Http)]
    transport: TransportMode,

    /// OpenAI-compatible Chat Completions endpoint (used when `--transport http`).
    #[arg(
        long,
        env = "COMMET_API_URL",
        default_value = "http://localhost:11434/v1/chat/completions"
    )]
    api_url: String,

    /// WebSocket endpoint (used when `--transport ws`).
    #[arg(
        long,
        env = "COMMET_WS_URL",
        default_value = "ws://127.0.0.1:8080/ws"
    )]
    ws_url: String,

    /// API key for the vision model (optional for local Ollama endpoints).
    #[arg(long, env = "COMMET_API_KEY", default_value = "")]
    api_key: String,

    /// Vision model identifier.
    #[arg(long, env = "COMMET_MODEL", default_value = "llama3.2-vision")]
    model: String,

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

    let cli = Cli::parse();
    input::spawn_kill_switch_hook();
    if !cli.voice && cli.goal.is_none() {
        bail!("Provide --goal \"...\" or enable --voice mode");
    }

    let initial_cfg = EndpointConfig {
        is_ws: matches!(cli.transport, TransportMode::Ws),
        url: match cli.transport {
            TransportMode::Http => cli.api_url.clone(),
            TransportMode::Ws => cli.ws_url.clone(),
        },
        model: cli.model.clone(),
        api_key: cli.api_key.clone(),
    };

    let mut active_url = initial_cfg.url.clone();
    let mut active_model = initial_cfg.model.clone();
    let mut active_key = initial_cfg.api_key.clone();

    let mut vision = match cli.transport {
        TransportMode::Http => {
            VisionClient::new_http(active_url.clone(), active_key.clone(), active_model.clone())?
        }
        TransportMode::Ws => {
            VisionClient::new_ws(active_url.clone(), active_key.clone(), active_model.clone())
                .await?
        }
    };

    if cli.voice {
        let (hud, mut cfg_rx) = HudHandle::spawn("Listening for voice command...", initial_cfg);
        let mut rx = voice::spawn_vad_listener(cli.vad_threshold)?;
        let stt_http = Client::builder()
            .timeout(Duration::from_secs(20))
            .build()?;

        info!("Silent voice mode active (no TTS). Speak a command or press F12 to quit.");
        loop {
            if input::is_kill_switch_pressed() {
                warn!("Kill-switch (F12) pressed. Exiting voice mode.");
                break;
            }

            tokio::select! {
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
                            hud.update("CONNECTED", &format!("Switched to {active_model}"), "Listening for voice command...");
                        }
                        Err(err) => {
                            warn!("Failed to connect new endpoint: {err}");
                            hud.update("CONNECT ERROR", &err.to_string(), "Check endpoint/key in Settings");
                        }
                    }
                }
                maybe_wav = rx.recv() => {
                    let Some(wav) = maybe_wav else { break; };
                    hud.update("TRANSCRIBING...", "Processing spoken command", "Silent mode (no TTS)");
                    match voice::transcribe_wav(&stt_http, &active_url, &active_key, &active_model, &wav).await {
                        Ok(goal) => {
                            let lower = goal.trim().trim_end_matches('.').to_ascii_lowercase();
                            if matches!(
                                lower.as_str(),
                                "exit" | "quit" | "exit commet" | "stop listening" | "close yourself"
                            ) {
                                info!(%goal, "Voice exit command received; closing.");
                                hud.update("CLOSING", "Exiting voice mode", "Goodbye");
                                tokio::time::sleep(Duration::from_millis(600)).await;
                                break;
                            }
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
                            if let Err(err) = agent::run_loop(cfg, &vision, &hud).await {
                                warn!("Execution error: {err}");
                                hud.update("ERROR", &err.to_string(), "Listening again...");
                            } else {
                                hud.update("LISTENING...", "Waiting for next voice command", "Press F12 or say 'exit commet'");
                            }
                        }
                        Err(err) => {
                            info!("Ignored audio ({err})");
                            hud.update("LISTENING...", "Waiting for voice command...", "Press F12 or say 'exit commet'");
                            tokio::time::sleep(Duration::from_millis(750)).await;
                        }
                    }
                }
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
        }
        hud.close();
        return Ok(());
    }

    let goal = cli.goal.unwrap_or_default();
    let (hud, _cfg_rx) = HudHandle::spawn(&goal, initial_cfg);
    let cfg = agent::AgentConfig {
        goal,
        max_steps: cli.max_steps,
        settle_ms: cli.settle_ms,
        target_width: cli.target_width,
        target_height: cli.target_height,
        jpeg_quality: cli.jpeg_quality,
    };

    let res = agent::run_loop(cfg, &vision, &hud).await;
    hud.close();
    res
}
