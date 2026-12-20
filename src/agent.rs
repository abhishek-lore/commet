use crate::capture::DxgiCapturer;
use crate::input;
use crate::overlay::HudHandle;
use crate::uia;
use crate::vision::{AgentAction, VisionClient};
use anyhow::Result;
use std::time::{Duration, Instant};
use tokio::time::sleep;
use tracing::{info, warn};

pub struct AgentConfig {
    pub goal: String,
    pub max_steps: usize,
    pub settle_ms: u64,
    pub target_width: u32,
    pub target_height: u32,
    pub jpeg_quality: u8,
}

pub async fn run_loop(cfg: AgentConfig, vision: &VisionClient, hud: &HudHandle) -> Result<()> {
    input::enable_per_monitor_dpi();

    let mut capturer =
        DxgiCapturer::new(cfg.target_width, cfg.target_height, cfg.jpeg_quality)?;
    let mut history: Vec<String> = Vec::new();
    let mut last_jpeg: Option<Vec<u8>> = None;
    let mut idle_misses = 0u32;

    info!(
        "Engine ready ({}x{} JPEG Q{}). Press F12 anytime to abort.",
        cfg.target_width, cfg.target_height, cfg.jpeg_quality
    );

    for step in 1..=cfg.max_steps {
        if input::is_kill_switch_pressed() {
            warn!("Kill-switch (F12) pressed. Stopping immediately.");
            hud.update("ABORTED", "Kill-switch (F12) pressed", "Stopping engine");
            sleep(Duration::from_millis(800)).await;
            break;
        }

        let t0 = Instant::now();
        let jpeg_bytes = match capturer.capture_jpeg(150)? {
            Some(f) => {
                idle_misses = 0;
                last_jpeg = Some(f.jpeg_bytes.clone());
                f.jpeg_bytes
            }
            None => {
                idle_misses += 1;
                if idle_misses < 2 || last_jpeg.is_none() {
                    sleep(Duration::from_millis(20)).await;
                    continue;
                }
                idle_misses = 0;
                last_jpeg.clone().unwrap_or_default()
            }
        };
        let cap_ms = t0.elapsed().as_millis();

        // Extract foreground Windows UI Automation tree in parallel/off-thread (<5ms).
        let ui_tree = tokio::task::spawn_blocking(|| uia::snapshot_foreground_ui(40))
            .await
            .unwrap_or_default();

        hud.update(
            "THINKING...",
            &cfg.goal,
            &format!(
                "Step {step}/{} | Capture {cap_ms}ms | Press F12 to stop",
                cfg.max_steps
            ),
        );

        let t1 = Instant::now();
        let actions = vision
            .next_actions(&cfg.goal, &jpeg_bytes, &ui_tree, &history)
            .await?;
        let infer_ms = t1.elapsed().as_millis();

        let mut finished = false;
        let mut last_action_was_batch_end = ActionKind::Other;

        for action in &actions {
            if input::is_kill_switch_pressed() {
                finished = true;
                break;
            }

            let action_label = describe_action(action);
            hud.update(
                "EXECUTING",
                &action_label,
                &format!(
                    "Step {step}/{} | Infer {infer_ms}ms | {} KB",
                    cfg.max_steps,
                    jpeg_bytes.len() / 1024
                ),
            );

            info!(
                step,
                cap_ms,
                infer_ms,
                payload_kb = jpeg_bytes.len() / 1024,
                ?action,
                "Step executed"
            );

            match action {
                AgentAction::Click { x, y } => {
                    input::left_click(*x, *y)?;
                    last_action_was_batch_end = ActionKind::Other;
                }
                AgentAction::DoubleClick { x, y } => {
                    input::double_click(*x, *y)?;
                    last_action_was_batch_end = ActionKind::Launch;
                }
                AgentAction::RightClick { x, y } => {
                    input::right_click(*x, *y)?;
                    last_action_was_batch_end = ActionKind::Other;
                }
                AgentAction::Move { x, y } => {
                    input::move_mouse(*x, *y)?;
                    last_action_was_batch_end = ActionKind::Other;
                }
                AgentAction::Scroll { delta } => {
                    input::scroll(*delta)?;
                    last_action_was_batch_end = ActionKind::Other;
                }
                AgentAction::Type { text } => {
                    input::type_text(text)?;
                    last_action_was_batch_end = if text.contains('\n') {
                        ActionKind::Navigate
                    } else {
                        ActionKind::Other
                    };
                }
                AgentAction::Hotkey { keys } => {
                    input::hotkey(keys)?;
                    last_action_was_batch_end = if keys.iter().any(|k| {
                        let l = k.to_ascii_lowercase();
                        l == "enter" || l == "return"
                    }) {
                        ActionKind::Navigate
                    } else if keys.iter().any(|k| k.eq_ignore_ascii_case("r")) {
                        ActionKind::Launch
                    } else {
                        ActionKind::Other
                    };
                }
                AgentAction::Launch { target, args } => {
                    input::launch_target(target, args.as_deref())?;
                    last_action_was_batch_end = ActionKind::Navigate;
                }
                AgentAction::Wait { ms } => {
                    sleep(Duration::from_millis(*ms)).await;
                    last_action_was_batch_end = ActionKind::Other;
                }
                AgentAction::Done { summary } => {
                    info!("Goal complete: {summary}");
                    hud.update("DONE", summary, &format!("Finished in {step} steps"));
                    sleep(Duration::from_millis(1200)).await;
                    finished = true;
                    break;
                }
            }

            history.push(serde_json::to_string(action)?);
            if actions.len() > 1 {
                sleep(Duration::from_millis(80)).await;
            }
        }

        if finished {
            break;
        }

        // Stuck-loop breaker: stop cleanly if the exact same action repeats 4 times.
        if history.len() >= 4
            && history[history.len() - 1] == history[history.len() - 2]
            && history[history.len() - 2] == history[history.len() - 3]
            && history[history.len() - 3] == history[history.len() - 4]
        {
            warn!("Action repeated 4 times with no progress; stopping loop.");
            hud.update(
                "STOPPED",
                "Action repeated 4x without progress",
                "Ready for next command",
            );
            sleep(Duration::from_millis(1000)).await;
            break;
        }

        let settle = match last_action_was_batch_end {
            ActionKind::Navigate => cfg.settle_ms.max(1200),
            ActionKind::Launch => cfg.settle_ms.max(500),
            ActionKind::Other => cfg.settle_ms,
        };
        sleep(Duration::from_millis(settle)).await;
    }

    Ok(())
}

enum ActionKind {
    Launch,
    Navigate,
    Other,
}

fn describe_action(action: &AgentAction) -> String {
    match action {
        AgentAction::Click { x, y } => format!("Click at ({x:.0}, {y:.0})"),
        AgentAction::DoubleClick { x, y } => format!("Double-click at ({x:.0}, {y:.0})"),
        AgentAction::RightClick { x, y } => format!("Right-click at ({x:.0}, {y:.0})"),
        AgentAction::Move { x, y } => format!("Move cursor to ({x:.0}, {y:.0})"),
        AgentAction::Scroll { delta } => format!("Scroll ({delta})"),
        AgentAction::Type { text } => format!("Type: \"{text}\""),
        AgentAction::Hotkey { keys } => format!("Hotkey: {}", keys.join("+")),
        AgentAction::Launch { target, .. } => format!("Launch: {target}"),
        AgentAction::Wait { ms } => format!("Wait {ms}ms"),
        AgentAction::Done { summary } => format!("Done: {summary}"),
    }
}
