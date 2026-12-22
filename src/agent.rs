use crate::canvas::CanvasHandle;
use crate::capture::{ContinuousFrameStream, DxgiCapturer};
use crate::input;
use crate::overlay::HudHandle;
use crate::uia;
use crate::vision::{AgentAction, VisionClient};
use anyhow::{bail, Result};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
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

pub async fn run_loop(
    cfg: AgentConfig,
    vision: &VisionClient,
    hud: &HudHandle,
    canvas: &CanvasHandle,
    stream: Option<&ContinuousFrameStream>,
) -> Result<()> {
    run_loop_with_capturer(cfg, vision, hud, canvas, stream, None).await
}

pub async fn run_loop_with_capturer(
    cfg: AgentConfig,
    vision: &VisionClient,
    hud: &HudHandle,
    canvas: &CanvasHandle,
    stream: Option<&ContinuousFrameStream>,
    mut capturer_slot: Option<&mut Option<DxgiCapturer>>,
) -> Result<()> {
    input::enable_per_monitor_dpi();

    let mut local_capturer: Option<DxgiCapturer> = None;
    if stream.is_none() {
        if let Some(slot) = capturer_slot.as_deref_mut() {
            if slot.is_none() {
                *slot = Some(DxgiCapturer::new(
                    cfg.target_width,
                    cfg.target_height,
                    cfg.jpeg_quality,
                )?);
            }
        } else {
            local_capturer = Some(DxgiCapturer::new(
                cfg.target_width,
                cfg.target_height,
                cfg.jpeg_quality,
            )?);
        }
    }
    const MAX_DONE_REJECTIONS: usize = 3;
    let mut history: Vec<String> = Vec::new();
    let mut last_jpeg: Option<Vec<u8>> = None;
    let mut prev_frame_hash: Option<u64> = None;
    let mut last_step_had_action = false;
    let mut last_action_at: Option<Instant> = None;
    let mut done_rejections = 0usize;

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
        let jpeg_bytes = if let Some(s) = stream {
            // In live-stream mode, wait for a frame captured AFTER the previous
            // action so the model never reasons about a stale pre-click screen.
            if let Some(buf) = fresh_stream_frame(s, last_action_at, Duration::from_millis(1500)).await {
                last_jpeg = Some(buf.clone());
                buf
            } else if let Some(buf) = last_jpeg.clone() {
                buf
            } else {
                bail!("No desktop frame available from continuous capture stream");
            }
        } else {
            let cap = if let Some(slot) = capturer_slot.as_deref_mut() {
                slot.as_mut()
                    .expect("capturer must be initialized when stream is none")
            } else {
                local_capturer
                    .as_mut()
                    .expect("local capturer must be initialized when stream is none")
            };
            // Retry within the same step while the desktop is idle or DXGI is recovering.
            let deadline = Instant::now() + Duration::from_millis(1500);
            let mut fresh: Option<Vec<u8>> = None;
            let mut cap_err: Option<anyhow::Error> = None;
            loop {
                match cap.capture_jpeg(150) {
                    Ok(Some(f)) => {
                        fresh = Some(f.jpeg_bytes);
                        break;
                    }
                    Ok(None) => {}
                    Err(err) => cap_err = Some(err),
                }
                if Instant::now() >= deadline {
                    break;
                }
                sleep(Duration::from_millis(40)).await;
            }
            if let Some(buf) = fresh {
                last_jpeg = Some(buf.clone());
                buf
            } else if let Some(err) = cap_err {
                return Err(err.context("Desktop capture failed"));
            } else if let Some(buf) = last_jpeg.clone() {
                buf
            } else {
                bail!("No desktop frame captured within 1.5s (screen idle or secure desktop active)");
            }
        };
        let cap_ms = t0.elapsed().as_millis();

        let current_hash = compute_frame_hash(&jpeg_bytes);
        let screen_unchanged = prev_frame_hash == Some(current_hash) && last_step_had_action;
        prev_frame_hash = Some(current_hash);

        // Extract foreground Windows UI Automation tree off-thread with a hard deadline.
        let ui_tree = match tokio::time::timeout(
            Duration::from_millis(900),
            tokio::task::spawn_blocking(|| uia::snapshot_foreground_ui(75)),
        )
        .await
        {
            Ok(Ok(tree)) => tree,
            Ok(Err(err)) => {
                warn!("UI Automation snapshot task failed: {err}");
                String::new()
            }
            Err(_) => {
                warn!("UI Automation snapshot timed out; continuing with screenshot only");
                String::new()
            }
        };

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
            .next_actions(&cfg.goal, &jpeg_bytes, &ui_tree, &history, screen_unchanged)
            .await?;
        let infer_ms = t1.elapsed().as_millis();

        let mut finished = false;
        let mut done_rejected_this_step = false;
        let mut last_action_was_batch_end = ActionKind::Other;
        let mut step_acted = false;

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
                screen_unchanged,
                ?action,
                "Step executed"
            );

            match action {
                AgentAction::Click { x, y } => {
                    let saved = input::get_cursor_pos();
                    canvas.set_cursor(*x, *y, true);
                    input::left_click(*x, *y)?;
                    input::restore_cursor_pos(saved);
                    last_action_was_batch_end = ActionKind::Other;
                }
                AgentAction::DoubleClick { x, y } => {
                    let saved = input::get_cursor_pos();
                    canvas.set_cursor(*x, *y, true);
                    input::double_click(*x, *y)?;
                    input::restore_cursor_pos(saved);
                    last_action_was_batch_end = ActionKind::Launch;
                }
                AgentAction::RightClick { x, y } => {
                    let saved = input::get_cursor_pos();
                    canvas.set_cursor(*x, *y, true);
                    input::right_click(*x, *y)?;
                    input::restore_cursor_pos(saved);
                    last_action_was_batch_end = ActionKind::Other;
                }
                AgentAction::Drag { x1, y1, x2, y2 } => {
                    let saved = input::get_cursor_pos();
                    canvas.set_cursor(*x2, *y2, true);
                    input::drag(*x1, *y1, *x2, *y2)?;
                    input::restore_cursor_pos(saved);
                    last_action_was_batch_end = ActionKind::Other;
                }
                AgentAction::Move { x, y } => {
                    canvas.set_cursor(*x, *y, false);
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
                AgentAction::Shell { command } => {
                    if let Some(reason) = unsafe_shell_reason(command) {
                        // Synchronous safety gate (mirrors Skydive's pre-action probe):
                        // never execute obviously destructive system-level commands.
                        warn!(%command, reason, "Blocked unsafe shell command");
                        hud.update(
                            "BLOCKED",
                            &format!("Unsafe shell command blocked: {reason}"),
                            "Ask the user before running destructive actions",
                        );
                        history.push(format!(
                            "BLOCKED shell command ({reason}): {command}. Do not retry destructive system commands."
                        ));
                        last_action_was_batch_end = ActionKind::Other;
                    } else {
                        input::run_shell(command).await?;
                        last_action_was_batch_end = ActionKind::Launch;
                    }
                }
                AgentAction::Minimize => {
                    input::minimize_foreground()?;
                    last_action_was_batch_end = ActionKind::Launch;
                }
                AgentAction::Wait { ms } => {
                    let clamped = (*ms).min(10_000);
                    if *ms > clamped {
                        warn!("Clamping model wait action from {ms}ms to {clamped}ms");
                    }
                    sleep(Duration::from_millis(clamped)).await;
                    last_action_was_batch_end = ActionKind::Other;
                }
                AgentAction::Annotate {
                    annotations,
                    summary,
                } => {
                    info!("Showing {} annotation(s): {summary}", annotations.len());
                    canvas.set_annotations(annotations.clone());
                    hud.update("SHOWING", summary, "Say 'clear screen' or next command");
                    finished = true;
                    break;
                }
                AgentAction::Done { summary } => {
                    // Never trust a bare "done": reject refusals/excuses and verify
                    // against a fresh screenshot before telling the user it finished.
                    let mut reject_reason: Option<String> = None;
                    if looks_like_refusal(summary) {
                        reject_reason = Some(
                            "Agent returned 'done' with a refusal/excuse instead of doing the task."
                                .to_string(),
                        );
                    } else {
                        hud.update(
                            "VERIFYING...",
                            summary,
                            "Checking the screen before finishing",
                        );
                        let verify_jpeg = if let Some(s) = stream {
                            fresh_stream_frame(
                                s,
                                Some(Instant::now()),
                                Duration::from_millis(700),
                            )
                            .await
                            .unwrap_or_else(|| jpeg_bytes.clone())
                        } else if let Some(slot) = capturer_slot.as_deref_mut() {
                            if let Some(cap) = slot.as_mut() {
                                let mut best = None;
                                for _ in 0..8 {
                                    match cap.capture_jpeg(60) {
                                        Ok(Some(f)) => {
                                            best = Some(f.jpeg_bytes);
                                            break;
                                        }
                                        Ok(None) => {}
                                        Err(err) => {
                                            warn!("Verification capture failed: {err}");
                                            break;
                                        }
                                    }
                                    sleep(Duration::from_millis(35)).await;
                                }
                                best.unwrap_or_else(|| jpeg_bytes.clone())
                            } else {
                                jpeg_bytes.clone()
                            }
                        } else if let Some(cap) = local_capturer.as_mut() {
                            let mut best = None;
                            for _ in 0..8 {
                                match cap.capture_jpeg(60) {
                                    Ok(Some(f)) => {
                                        best = Some(f.jpeg_bytes);
                                        break;
                                    }
                                    Ok(None) => {}
                                    Err(err) => {
                                        warn!("Verification capture failed: {err}");
                                        break;
                                    }
                                }
                                sleep(Duration::from_millis(35)).await;
                            }
                            best.unwrap_or_else(|| jpeg_bytes.clone())
                        } else {
                            jpeg_bytes.clone()
                        };

                        match vision
                            .verify_done(&cfg.goal, &verify_jpeg, &history, summary)
                            .await
                        {
                            Ok(Some(v)) if !v.complete => {
                                let reason = v.reason.trim();
                                reject_reason = Some(if reason.is_empty() {
                                    "Goal is not visibly complete in the current screenshot."
                                        .to_string()
                                } else {
                                    reason.to_string()
                                });
                            }
                            Ok(Some(_)) => {}
                            Ok(None) => {}
                            Err(err) => {
                                warn!(
                                    "Done verification request failed ({err:#}); accepting non-refusal summary."
                                );
                            }
                        }
                    }

                    if let Some(reason) = reject_reason {
                        done_rejections += 1;
                        warn!(
                            step,
                            attempt = done_rejections,
                            %reason,
                            %summary,
                            "Rejected premature or refusal 'done'"
                        );
                        hud.update(
                            "NOT DONE",
                            &format!("Retrying: {}", truncate_chars(&reason, 90)),
                            &format!("Done rejected {done_rejections}/{MAX_DONE_REJECTIONS}"),
                        );
                        history.push(format!(
                            "REJECTED done attempt {done_rejections}: {reason} You have NOT completed the goal yet. Take real actions now (click, drag, type, hotkey, shell, launch) to actually finish the task. Never return done with an excuse or refusal; only return done once the result is visibly on screen."
                        ));
                        if done_rejections >= MAX_DONE_REJECTIONS {
                            warn!(
                                "Task NOT completed: model kept returning refused/unverified done after {done_rejections} attempts."
                            );
                            hud.update(
                                "FAILED",
                                "Task not completed or could not be verified",
                                "Task NOT marked done - rephrase or retry",
                            );
                            sleep(Duration::from_millis(1000)).await;
                            finished = true;
                        } else {
                            done_rejected_this_step = true;
                        }
                        break;
                    } else {
                        info!("Goal complete: {summary}");
                        hud.update("DONE", summary, &format!("Finished in {step} steps"));
                        sleep(Duration::from_millis(1200)).await;
                        finished = true;
                        break;
                    }
                }
            }

            if !matches!(action, AgentAction::Wait { .. }) {
                step_acted = true;
            }
            history.push(serde_json::to_string(action)?);
            if actions.len() > 1 {
                sleep(Duration::from_millis(80)).await;
            }
        }

        if finished {
            break;
        }
        if done_rejected_this_step {
            // The model claimed done too early; immediately loop for a corrective step
            // instead of waiting the full settle delay.
            last_step_had_action = false;
            last_action_at = Some(Instant::now());
            sleep(Duration::from_millis(150)).await;
            continue;
        }
        last_step_had_action = step_acted;
        if step_acted {
            last_action_at = Some(Instant::now());
        }

        // Stuck-loop breaker: stop cleanly if the exact same action repeats 3 times
        // or the same action category (e.g., Shell/Launch) repeats 3 times in a row.
        let same_exact = history.len() >= 3
            && history[history.len() - 1] == history[history.len() - 2]
            && history[history.len() - 2] == history[history.len() - 3];
        let same_shell_or_launch = history.len() >= 3
            && history[history.len() - 3..]
                .iter()
                .all(|h| h.contains("\"action\":\"shell\"") || h.contains("\"action\":\"launch\""));

        if same_exact || same_shell_or_launch {
            warn!("Action repeated 3 times with no progress; stopping loop.");
            hud.update(
                "STOPPED",
                "Action repeated 3x without progress",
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

/// Returns the latest streamed frame captured at or after `after` (if given),
/// polling until `timeout`. Falls back to the newest available frame on timeout.
async fn fresh_stream_frame(
    stream: &ContinuousFrameStream,
    after: Option<Instant>,
    timeout: Duration,
) -> Option<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(frame) = stream.latest_frame() {
            if after.map_or(true, |t| frame.captured_at >= t) {
                return Some(frame.jpeg_bytes);
            }
        }
        if Instant::now() >= deadline {
            return stream.latest_jpeg();
        }
        sleep(Duration::from_millis(40)).await;
    }
}

fn compute_frame_hash(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Detects a `done` summary that is actually a refusal/excuse (e.g. "drawing the
/// Mona Lisa is beyond the capability of simple automated actions").
fn looks_like_refusal(summary: &str) -> bool {
    let lower = summary.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "beyond the capability",
        "beyond capability",
        "beyond my capabilit",
        "beyond the scope",
        "beyond scope",
        "beyond feasible",
        "beyond what i can",
        "not capable",
        "incapable",
        "unable to",
        "not able to",
        "cannot draw",
        "can't draw",
        "cannot paint",
        "can't paint",
        "cannot complete",
        "can't complete",
        "cannot do that",
        "can't do that",
        "not possible",
        "impossible",
        "left the canvas",
        "left it ready",
        "ready for your creative",
        "your creative touch",
        "not something i can",
        "not feasible",
        "i cannot",
        "i can't",
        "i am unable",
        "i'm unable",
        "unfortunately",
        "as an ai",
    ];
    MARKERS.iter().any(|marker| lower.contains(marker))
}

/// Synchronous first-tier safety check for shell commands. Blocks clearly
/// destructive OS-level actions while allowing normal app/file workflows.
fn unsafe_shell_reason(command: &str) -> Option<&'static str> {
    let lower = command.to_ascii_lowercase();
    const BLOCKED: &[(&str, &str)] = &[
        ("format ", "disk format command"),
        ("format-volume", "disk format command"),
        ("clear-disk", "disk wipe command"),
        ("initialize-disk", "disk wipe command"),
        ("diskpart", "disk partition tool"),
        ("cipher /w", "disk wipe command"),
        ("remove-item -recurse", "recursive delete"),
        ("remove-item -r ", "recursive delete"),
        ("rm -rf /", "recursive root delete"),
        ("rd /s /q c:\\", "recursive system drive delete"),
        ("del /f /s /q c:\\", "recursive system drive delete"),
        ("shutdown /s", "system shutdown"),
        ("shutdown /r", "system restart"),
        ("stop-computer", "system shutdown"),
        ("restart-computer", "system restart"),
        ("reg delete hklm", "system registry deletion"),
        ("reg delete hkcu\\software\\microsoft\\windows\\currentversion\\run", "startup registry deletion"),
        ("bcdedit", "boot configuration change"),
        ("vssadmin delete", "shadow copy deletion"),
        ("takeown /f c:\\windows", "system ownership change"),
        ("icacls c:\\windows", "system permission change"),
        ("disable-windowsoptionalfeature", "Windows feature removal"),
        ("set-mppreference -disable", "security disabling"),
        ("add-mppreference -exclusion", "security exclusion"),
    ];
    BLOCKED
        .iter()
        .find(|(pattern, _)| lower.contains(pattern))
        .map(|(_, reason)| *reason)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(3)).collect();
    out.push_str("...");
    out
}

fn describe_action(action: &AgentAction) -> String {
    match action {
        AgentAction::Click { x, y } => format!("Click at ({x:.0}, {y:.0})"),
        AgentAction::DoubleClick { x, y } => format!("Double-click at ({x:.0}, {y:.0})"),
        AgentAction::RightClick { x, y } => format!("Right-click at ({x:.0}, {y:.0})"),
        AgentAction::Drag { x1, y1, x2, y2 } => format!("Drag ({x1:.0},{y1:.0})->({x2:.0},{y2:.0})"),
        AgentAction::Move { x, y } => format!("Move cursor to ({x:.0}, {y:.0})"),
        AgentAction::Scroll { delta } => format!("Scroll ({delta})"),
        AgentAction::Type { text } => format!("Type: \"{text}\""),
        AgentAction::Hotkey { keys } => format!("Hotkey: {}", keys.join("+")),
        AgentAction::Launch { target, .. } => format!("Launch: {target}"),
        AgentAction::Shell { command } => format!("Shell: {command}"),
        AgentAction::Minimize => "Minimize window".to_string(),
        AgentAction::Wait { ms } => format!("Wait {ms}ms"),
        AgentAction::Annotate { summary, .. } => format!("Show: {summary}"),
        AgentAction::Done { summary } => format!("Done: {summary}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_refusal_done_summaries_from_live_log() {
        assert!(looks_like_refusal(
            "Drawing a detailed Mona Lisa painting in MS Paint is beyond the capability of simple automated mouse/keyboard actions."
        ));
        assert!(looks_like_refusal(
            "Drawing complex masterpieces like the Mona Lisa in MS Paint is beyond direct programmatic automation via simple drawing tools. I've left the canvas ready for your creative touch!"
        ));
        assert!(looks_like_refusal(
            "Drawing a complex masterpiece like the Mona Lisa in MS Paint via raw coordinate dragging is beyond feasible scope, but Paint is open and ready."
        ));
        assert!(!looks_like_refusal("MS Paint is successfully open."));
        assert!(!looks_like_refusal("Both windows have been minimized as requested."));
        assert!(!looks_like_refusal("The Music folder is already open."));
    }

    #[test]
    fn safety_gate_blocks_destructive_but_allows_normal_commands() {
        assert!(unsafe_shell_reason("Remove-Item -Recurse -Force C:\\Windows").is_some());
        assert!(unsafe_shell_reason("shutdown /s /t 0").is_some());
        assert!(unsafe_shell_reason("diskpart").is_some());
        assert!(unsafe_shell_reason("reg delete HKLM\\SOFTWARE\\Test /f").is_some());
        assert!(unsafe_shell_reason(
            "Invoke-WebRequest -UseBasicParsing -Uri 'https://commons.wikimedia.org/wiki/Special:FilePath/Mona_Lisa.jpg?width=800' -OutFile '$env:TEMP\\mona.jpg'"
        )
        .is_none());
        assert!(unsafe_shell_reason("Start-Process mspaint -ArgumentList 'C:\\temp\\mona.jpg'").is_none());
        assert!(unsafe_shell_reason("mkdir C:\\Users\\Example\\Documents\\notes").is_none());
    }

    #[test]
    fn truncates_long_status_text() {
        assert_eq!(truncate_chars("short", 10), "short");
        assert_eq!(truncate_chars("abcdefghijklmnop", 10).chars().count(), 10);
    }
}
