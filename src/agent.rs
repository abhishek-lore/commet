use crate::canvas::CanvasHandle;
use crate::capture::{ContinuousFrameStream, DxgiCapturer};
use crate::diagnostics;
use crate::hud::HudHandle;
use crate::input;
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActionKind {
    Type,
    Click,
    DoubleClick,
    Drag,
    Scroll,
    Hotkey,
    Launch,
    Navigate,
    Shell,
    Minimize,
    Other,
}

/// Minimum time to let an action take effect before capturing the next
/// observation screenshot. This is what prevents checking (and reacting to)
/// a half-rendered result such as partially typed text.
fn action_settle(kind: ActionKind, base_ms: u64) -> Duration {
    let floor_ms = match kind {
        ActionKind::Type => 450,
        ActionKind::Click => 260,
        ActionKind::DoubleClick => 450,
        ActionKind::Drag => 220,
        ActionKind::Scroll => 240,
        ActionKind::Hotkey => 350,
        ActionKind::Navigate => 900,
        ActionKind::Launch => 1200,
        ActionKind::Shell => 650,
        ActionKind::Minimize => 450,
        ActionKind::Other => 80,
    };
    Duration::from_millis(base_ms.max(floor_ms))
}

const TYPING_DEDUPE_WINDOW: Duration = Duration::from_secs(8);

struct TypingState {
    text: String,
    at: Instant,
}

#[derive(Debug, PartialEq, Eq)]
enum TypingDecision {
    Type { text: String, combined: String },
    Skip(String),
}

/// Prevents `hellollo`-style duplication when the model misreads a stale
/// screenshot after typing. `previous` is the text already injected into the
/// currently focused field since the last focus-changing action.
fn plan_typing(previous: Option<&str>, requested: &str) -> TypingDecision {
    if requested.is_empty() {
        return TypingDecision::Skip("empty text".to_string());
    }
    let Some(prev) = previous.filter(|p| !p.is_empty()) else {
        return TypingDecision::Type {
            text: requested.to_string(),
            combined: requested.to_string(),
        };
    };
    if requested == prev {
        return TypingDecision::Skip(format!("already typed \"{prev}\""));
    }
    if prev.ends_with(requested) {
        return TypingDecision::Skip(format!(
            "suffix \"{requested}\" is already part of typed text \"{prev}\""
        ));
    }
    if prev.starts_with(requested) {
        return TypingDecision::Skip(format!(
            "stale partial retype \"{requested}\" of already typed \"{prev}\""
        ));
    }
    if requested.starts_with(prev) {
        let remainder = requested[prev.len()..].to_string();
        if remainder.is_empty() {
            return TypingDecision::Skip(format!("already typed \"{prev}\""));
        }
        return TypingDecision::Type {
            text: remainder,
            combined: requested.to_string(),
        };
    }
    TypingDecision::Type {
        text: requested.to_string(),
        combined: format!("{prev}{requested}"),
    }
}

struct TaskRecord {
    goal: String,
    entries: Vec<String>,
}

impl TaskRecord {
    fn new(goal: &str) -> Self {
        Self {
            goal: goal.to_string(),
            entries: Vec::new(),
        }
    }

    fn record(&mut self, status: &str, detail: &str, step: usize) {
        self.entries.push(format!(
            "Step {step} [{status}] {}",
            truncate_chars(detail.trim(), 180)
        ));
    }

    fn render(&self, last_thought: Option<&str>) -> String {
        let mut out = format!("User request: {}\n", self.goal);
        if let Some(thought) = last_thought.map(str::trim).filter(|t| !t.is_empty()) {
            out.push_str(&format!(
                "Your previous thought: {}\n",
                truncate_chars(thought, 240)
            ));
        }
        const MAX_ENTRIES: usize = 24;
        let start = self.entries.len().saturating_sub(MAX_ENTRIES);
        if start > 0 {
            out.push_str(&format!("({start} earlier entries omitted)\n"));
        }
        for entry in &self.entries[start..] {
            out.push_str(entry);
            out.push('\n');
        }
        if self.entries.is_empty() {
            out.push_str("No actions executed yet.\n");
        }
        out
    }
}

fn flush_record_log(record: &TaskRecord, logged: &mut usize) {
    while *logged < record.entries.len() {
        diagnostics::append_event("task", &record.entries[*logged]);
        *logged += 1;
    }
}

fn ui_observation(ui_tree: &str) -> Option<String> {
    let active = ui_tree
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("ActiveWindow:"));
    let focused = ui_tree
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("FocusedElement:") || line.contains(" FOCUSED]"));
    match (active, focused) {
        (None, None) => None,
        (a, f) => Some(format!(
            "ActiveWindow: {} | Focused: {}",
            a.unwrap_or("(unknown)"),
            f.unwrap_or("(none)")
        )),
    }
}

fn goal_requests_browsing(goal_lower: &str) -> bool {
    if [
        "http://", "https://", "www.", ".com", ".org", ".net", ".io", ".gov", ".edu",
    ]
    .iter()
    .any(|needle| goal_lower.contains(needle))
    {
        return true;
    }
    let padded = format!(" {goal_lower} ");
    [
        " go to ",
        " goto ",
        " visit ",
        " browse ",
        " search ",
        " website",
        " web site",
        " webpage",
        " web page",
        " open url",
        " search the web",
        " search web",
        " google ",
        " email",
        " mail",
        " online",
        " internet",
        " look up",
        " lookup",
        " youtube",
        " gmail",
        " reddit",
        " netflix",
        " amazon",
    ]
    .iter()
    .any(|needle| padded.contains(needle))
}

/// Scope guard: an app may only be launched when the user's goal names it
/// (or clearly implies a browser/folder operation). This stops hallucinated
/// launches such as opening Notepad when the user only asked to type text.
fn launch_allowed_by_goal(goal: &str, target: &str) -> bool {
    let goal_l = goal.to_ascii_lowercase();
    if goal_l.trim().is_empty() {
        return false;
    }
    let target_l = target.trim().trim_matches('"').to_ascii_lowercase();
    if target_l.starts_with("http://")
        || target_l.starts_with("https://")
        || target_l.contains("www.")
    {
        if goal_requests_browsing(&goal_l) || goal_l.contains(&target_l) {
            return true;
        }
        if let Some(host) = target_l
            .split("://")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
        {
            let host = host.strip_prefix("www.").unwrap_or(host);
            if host.len() >= 4 && goal_l.contains(host) {
                return true;
            }
        }
        return false;
    }

    let key = launch_identity(target, None);
    let raw_canonical = key.split('|').next().unwrap_or("").to_string();
    let stripped = raw_canonical
        .strip_prefix("shell:")
        .unwrap_or(&raw_canonical)
        .to_string();
    let canonical = match stripped.as_str() {
        "my documents" | "personal" => "documents",
        "my music" => "music",
        "msedge" => "edge",
        "microsoft edge" => "edge",
        other => other,
    }
    .to_string();

    let aliases: &[&str] = match canonical.as_str() {
        "notepad" => &["notepad", "note pad", "text editor", "wordpad"],
        "paint" => &[
            "paint",
            "mspaint",
            "ms paint",
            "microsoft paint",
            "drawing app",
            "drawing program",
        ],
        "chrome" | "edge" | "firefox" => &[
            "chrome",
            "chromium",
            "edge",
            "firefox",
            "browser",
            "web browser",
            "internet",
        ],
        "explorer" | "files" => {
            return [
                "explorer",
                "folder",
                "this pc",
                "my pc",
                "file",
                "downloads",
                "documents",
                "music",
                "pictures",
                "desktop",
                "directory",
            ]
            .iter()
            .any(|word| goal_l.contains(word))
                || goal_l.contains(":\\")
                || goal_l.contains("c:/");
        }
        "downloads" | "documents" | "music" | "pictures" | "desktop" => {
            return goal_l.contains(&canonical)
                || [
                    "folder",
                    "explorer",
                    "files",
                    "this pc",
                    "my pc",
                    "directory",
                ]
                .iter()
                .any(|word| goal_l.contains(word));
        }
        "calc" => &["calculator", "calc"],
        "settings" => &["settings", "control panel"],
        "cmd" => &["command prompt", "cmd", "terminal", "console"],
        "powershell" => &["powershell", "terminal", "shell"],
        _ => {
            if canonical.len() >= 3 && goal_l.contains(&canonical) {
                return true;
            }
            let base = target_l.rsplit(['\\', '/']).next().unwrap_or(&target_l);
            let stem = base.strip_suffix(".exe").unwrap_or(base);
            return stem.len() >= 3 && goal_l.contains(stem);
        }
    };

    if aliases.iter().any(|alias| goal_l.contains(alias)) {
        return true;
    }
    matches!(canonical.as_str(), "chrome" | "edge" | "firefox") && goal_requests_browsing(&goal_l)
}

/// Detects leftover shell commands that try to open a GUI app so the scope
/// guard can block unrequested launches that bypassed the simple-shell router.
fn shell_may_launch_app(command: &str) -> Option<String> {
    let lower = command.to_ascii_lowercase();
    let launch_verb = lower.contains("start-process")
        || lower.starts_with("start ")
        || lower.starts_with("spps ")
        || lower.contains("/c start ")
        || lower.starts_with("explorer ")
        || lower.starts_with("notepad")
        || lower.starts_with("mspaint")
        || lower.starts_with("calc");
    if !launch_verb {
        return None;
    }
    [
        "notepad",
        "mspaint",
        "chrome",
        "msedge",
        "firefox",
        "calculator",
        "calc",
        "explorer",
        "settings",
    ]
    .iter()
    .find(|token| lower.contains(*token))
    .map(|token| (*token).to_string())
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
    const RECENT_LAUNCH_COOLDOWN: Duration = Duration::from_secs(12);
    const RECENT_SHELL_COOLDOWN: Duration = Duration::from_secs(10);
    let mut history: Vec<String> = Vec::new();
    let mut task_record = TaskRecord::new(&cfg.goal);
    let mut last_thought: Option<String> = None;
    let mut last_observation: Option<String> = None;
    let mut typing: Option<TypingState> = None;
    let mut logged_entries = 0usize;
    let mut last_jpeg: Option<Vec<u8>> = None;
    let mut prev_frame_hash: Option<u64> = None;
    let mut last_step_had_action = false;
    let mut observation_ready_at: Option<Instant> = None;
    let mut done_rejections = 0usize;
    let mut last_pointer: Option<(f32, f32)> = None;
    let mut recent_launches: Vec<(String, Instant)> = Vec::new();
    let mut recent_shells: Vec<(String, Instant)> = Vec::new();

    diagnostics::append_event("task", &format!("goal={}", cfg.goal));
    info!(
        "Engine ready ({}x{} JPEG Q{}). Press F12 anytime to abort.",
        cfg.target_width, cfg.target_height, cfg.jpeg_quality
    );

    for step in 1..=cfg.max_steps {
        if input::is_kill_switch_pressed() || hud.exit_requested() {
            warn!("Kill-switch (F12) or shutdown requested. Stopping immediately.");
            hud.update("ABORTED", "Kill-switch (F12) pressed", "Stopping engine");
            sleep(Duration::from_millis(800)).await;
            break;
        }

        let t0 = Instant::now();
        let jpeg_bytes = if let Some(s) = stream {
            // In live-stream mode, wait for a frame captured AFTER the previous
            // action so the model never reasons about a stale pre-click screen.
            if let Some(buf) =
                fresh_stream_frame(s, observation_ready_at, Duration::from_millis(1500)).await
            {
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
                bail!(
                    "No desktop frame captured within 1.5s (screen idle or secure desktop active)"
                );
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

        if let Some(obs) = ui_observation(&ui_tree) {
            if last_observation.as_deref() != Some(obs.as_str()) {
                task_record.record("OBSERVED", &obs, step);
                last_observation = Some(obs);
            }
        }
        flush_record_log(&task_record, &mut logged_entries);

        hud.update(
            "THINKING...",
            &cfg.goal,
            &format!(
                "Step {step}/{} | Capture {cap_ms}ms | Press F12 to stop",
                cfg.max_steps
            ),
        );

        let t1 = Instant::now();
        let record_prompt = task_record.render(last_thought.as_deref());
        let planned = vision
            .next_actions(
                &cfg.goal,
                &jpeg_bytes,
                &ui_tree,
                &history,
                screen_unchanged,
                &record_prompt,
            )
            .await?;
        if !planned.thought.trim().is_empty() {
            last_thought = Some(truncate_chars(planned.thought.trim(), 240));
        }
        let actions = planned.actions;
        let infer_ms = t1.elapsed().as_millis();

        let mut finished = false;
        let mut done_rejected_this_step = false;
        let mut last_action_was_batch_end = ActionKind::Other;
        let mut last_input_at: Option<(Instant, ActionKind)> = None;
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

            let mut outcome: Option<(&'static str, String)> = None;
            let mut executed_kind: Option<ActionKind> = None;

            match action {
                AgentAction::Click { x, y } => {
                    let saved = input::get_cursor_pos();
                    canvas.set_cursor(*x, *y, true);
                    input::left_click(*x, *y)?;
                    input::restore_cursor_pos(saved);
                    last_pointer = Some((*x, *y));
                    executed_kind = Some(ActionKind::Click);
                    typing = None;
                }
                AgentAction::DoubleClick { x, y } => {
                    let saved = input::get_cursor_pos();
                    canvas.set_cursor(*x, *y, true);
                    input::double_click(*x, *y)?;
                    input::restore_cursor_pos(saved);
                    last_pointer = Some((*x, *y));
                    executed_kind = Some(ActionKind::DoubleClick);
                    typing = None;
                }
                AgentAction::RightClick { x, y } => {
                    let saved = input::get_cursor_pos();
                    canvas.set_cursor(*x, *y, true);
                    input::right_click(*x, *y)?;
                    input::restore_cursor_pos(saved);
                    last_pointer = Some((*x, *y));
                    executed_kind = Some(ActionKind::Click);
                    typing = None;
                }
                AgentAction::Drag { x1, y1, x2, y2 } => {
                    let saved = input::get_cursor_pos();
                    canvas.set_cursor(*x2, *y2, true);
                    input::drag(*x1, *y1, *x2, *y2)?;
                    input::restore_cursor_pos(saved);
                    last_pointer = Some((*x2, *y2));
                    executed_kind = Some(ActionKind::Drag);
                    typing = None;
                }
                AgentAction::Move { x, y } => {
                    canvas.set_cursor(*x, *y, false);
                    input::move_mouse(*x, *y)?;
                    last_pointer = Some((*x, *y));
                    executed_kind = Some(ActionKind::Other);
                }
                AgentAction::Scroll { delta, x, y } => {
                    let target = match (x, y) {
                        (Some(sx), Some(sy)) => Some((*sx, *sy)),
                        _ => last_pointer,
                    };
                    if let Some((sx, sy)) = target {
                        last_pointer = Some((sx, sy));
                        input::scroll(*delta, Some(sx), Some(sy))?;
                    } else {
                        input::scroll(*delta, None, None)?;
                    }
                    executed_kind = Some(ActionKind::Scroll);
                }
                AgentAction::Stroke { points } => {
                    if let Some(last) = points.last() {
                        canvas.set_cursor(last[0], last[1], true);
                        last_pointer = Some((last[0], last[1]));
                    }
                    let normalized: Vec<(f32, f32)> = points.iter().map(|p| (p[0], p[1])).collect();
                    input::stroke(&normalized)?;
                    executed_kind = Some(ActionKind::Drag);
                    typing = None;
                }
                AgentAction::Type { text } => {
                    let previous = typing
                        .as_ref()
                        .filter(|state| state.at.elapsed() < TYPING_DEDUPE_WINDOW)
                        .map(|state| state.text.clone());
                    match plan_typing(previous.as_deref(), text) {
                        TypingDecision::Skip(reason) => {
                            warn!(%reason, requested = %text, "Skipped duplicate/stale type action");
                            if let Some(state) = typing.as_mut() {
                                state.at = Instant::now();
                            }
                            outcome = Some((
                                "SKIPPED",
                                format!("type \"{}\": {reason}", truncate_chars(text, 80)),
                            ));
                        }
                        TypingDecision::Type {
                            text: to_type,
                            combined,
                        } => {
                            input::type_text(&to_type)?;
                            typing = Some(TypingState {
                                text: combined,
                                at: Instant::now(),
                            });
                            let kind = if text.contains('\n') || to_type.contains('\n') {
                                ActionKind::Navigate
                            } else {
                                ActionKind::Type
                            };
                            executed_kind = Some(kind);
                            outcome = Some((
                                "EXECUTED",
                                format!(
                                    "type \"{}\" ({} chars)",
                                    truncate_chars(&to_type, 120),
                                    to_type.chars().count()
                                ),
                            ));
                        }
                    }
                }
                AgentAction::Hotkey { keys } => {
                    input::hotkey(keys)?;
                    typing = None;
                    executed_kind = Some(
                        if keys.iter().any(|k| {
                            let l = k.to_ascii_lowercase();
                            l == "enter" || l == "return"
                        }) {
                            ActionKind::Navigate
                        } else if keys.iter().any(|k| k.eq_ignore_ascii_case("r")) {
                            ActionKind::Launch
                        } else {
                            ActionKind::Hotkey
                        },
                    );
                }
                AgentAction::Launch { target, args } => {
                    if !launch_allowed_by_goal(&cfg.goal, target) {
                        let note = format!(
                            "unrequested launch \"{target}\" blocked: goal did not ask to open it"
                        );
                        warn!(%target, "Blocked unrequested app launch");
                        diagnostics::append_event("scope", &note);
                        hud.update(
                            "BLOCKED",
                            &format!("Unrequested launch blocked: {target}"),
                            "Only doing what the user asked for",
                        );
                        outcome = Some(("BLOCKED", note));
                    } else {
                        let key = launch_identity(target, args.as_deref());
                        if is_recent(&recent_launches, &key, RECENT_LAUNCH_COOLDOWN) {
                            // Cold-starting Windows 11 apps (Notepad, Paint) can take
                            // longer than one settle interval to show their window.
                            // Never spawn a second copy while the first is opening.
                            let refocused = input::focus_existing_app(target);
                            warn!(
                                %target,
                                refocused,
                                "Skipped duplicate launch: app was launched recently"
                            );
                            diagnostics::append_event(
                                "launch",
                                &format!("skipped duplicate target={target} refocused={refocused}"),
                            );
                            hud.update(
                                "ALREADY OPEN",
                                &format!("{target} is already open/opening"),
                                "Waiting for its window instead of launching again",
                            );
                            outcome = Some((
                                "SKIPPED",
                                format!(
                                    "duplicate launch \"{target}\" skipped (existing focused={refocused})"
                                ),
                            ));
                            executed_kind = Some(ActionKind::Launch);
                            typing = None;
                        } else {
                            let focused_existing = input::launch_target(target, args.as_deref())?;
                            if focused_existing {
                                info!(
                                    %target,
                                    "Focused the existing app window instead of opening another instance"
                                );
                            }
                            diagnostics::append_event(
                                "launch",
                                &format!("target={target} focused_existing={focused_existing}"),
                            );
                            mark_recent(&mut recent_launches, key);
                            outcome = Some((
                                "EXECUTED",
                                format!(
                                    "launch \"{target}\" -> {}",
                                    if focused_existing {
                                        "focused existing window"
                                    } else {
                                        "started app"
                                    }
                                ),
                            ));
                            executed_kind = Some(ActionKind::Launch);
                            typing = None;
                        }
                    }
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
                        outcome = Some((
                            "BLOCKED",
                            format!(
                                "unsafe shell command blocked ({reason}): {}",
                                truncate_chars(command, 100)
                            ),
                        ));
                    } else if let Some((target, args)) = simple_shell_app_launch(command) {
                        // Route simple "Start-Process notepad" / "notepad" shells
                        // through launch_target: no PowerShell console flash and
                        // existing windows are reused instead of duplicated.
                        if !launch_allowed_by_goal(&cfg.goal, &target) {
                            let note =
                                format!("unrequested app launch via shell blocked: \"{target}\"");
                            warn!(%command, %target, "Blocked unrequested shell app launch");
                            diagnostics::append_event("scope", &note);
                            hud.update(
                                "BLOCKED",
                                &format!("Unrequested launch blocked: {target}"),
                                "Only doing what the user asked for",
                            );
                            outcome = Some(("BLOCKED", note));
                        } else {
                            let key = launch_identity(&target, args.as_deref());
                            if is_recent(&recent_launches, &key, RECENT_LAUNCH_COOLDOWN) {
                                let refocused = input::focus_existing_app(&target);
                                warn!(
                                    %command,
                                    %target,
                                    refocused,
                                    "Skipped duplicate shell app launch"
                                );
                                diagnostics::append_event(
                                    "launch",
                                    &format!(
                                        "skipped duplicate shell launch target={target} refocused={refocused}"
                                    ),
                                );
                                outcome = Some((
                                    "SKIPPED",
                                    format!(
                                        "duplicate shell launch of \"{target}\" skipped (existing focused={refocused})"
                                    ),
                                ));
                            } else {
                                let focused_existing =
                                    input::launch_target(&target, args.as_deref())?;
                                diagnostics::append_event(
                                    "launch",
                                    &format!(
                                        "shell-routed target={target} focused_existing={focused_existing}"
                                    ),
                                );
                                info!(
                                    %command,
                                    %target,
                                    focused_existing,
                                    "Routed simple shell app launch through launch_target"
                                );
                                mark_recent(&mut recent_launches, key);
                                outcome = Some((
                                    "EXECUTED",
                                    format!(
                                        "shell launch \"{target}\" -> {}",
                                        if focused_existing {
                                            "focused existing window"
                                        } else {
                                            "started app"
                                        }
                                    ),
                                ));
                            }
                            executed_kind = Some(ActionKind::Launch);
                            typing = None;
                        }
                    } else if let Some(unrequested_target) = shell_may_launch_app(command)
                        .filter(|target| !launch_allowed_by_goal(&cfg.goal, target))
                    {
                        let note = format!(
                            "unrequested app launch via shell blocked: \"{unrequested_target}\""
                        );
                        warn!(%command, %unrequested_target, "Blocked unrequested shell app launch");
                        diagnostics::append_event("scope", &note);
                        hud.update(
                            "BLOCKED",
                            &format!("Unrequested launch blocked: {unrequested_target}"),
                            "Only doing what the user asked for",
                        );
                        outcome = Some(("BLOCKED", note));
                    } else {
                        let shell_key = shell_command_identity(command);
                        if !shell_key.is_empty()
                            && is_recent(&recent_shells, &shell_key, RECENT_SHELL_COOLDOWN)
                        {
                            warn!(
                                "Skipped recently repeated shell command to avoid duplicate effects"
                            );
                            diagnostics::append_event(
                                "shell",
                                "skipped recently repeated shell command",
                            );
                            outcome = Some((
                                "SKIPPED",
                                format!(
                                    "duplicate shell command skipped: {}",
                                    truncate_chars(command, 100)
                                ),
                            ));
                            executed_kind = Some(ActionKind::Shell);
                        } else {
                            input::run_shell(command).await?;
                            if !shell_key.is_empty() {
                                mark_recent(&mut recent_shells, shell_key);
                            }
                            outcome = Some((
                                "EXECUTED",
                                format!("shell: {}", truncate_chars(command, 120)),
                            ));
                            executed_kind = Some(ActionKind::Shell);
                            typing = None;
                        }
                    }
                }
                AgentAction::Minimize => {
                    input::minimize_foreground()?;
                    executed_kind = Some(ActionKind::Minimize);
                    typing = None;
                }
                AgentAction::Wait { ms } => {
                    let clamped = (*ms).min(10_000);
                    if *ms > clamped {
                        warn!("Clamping model wait action from {ms}ms to {clamped}ms");
                    }
                    sleep(Duration::from_millis(clamped)).await;
                }
                AgentAction::Annotate {
                    annotations,
                    summary,
                } => {
                    info!("Showing {} annotation(s): {summary}", annotations.len());
                    canvas.set_annotations(annotations.clone());
                    hud.update("SHOWING", summary, "Say 'clear screen' or next command");
                    task_record.record(
                        "EXECUTED",
                        &format!("show {} annotation(s): {summary}", annotations.len()),
                        step,
                    );
                    flush_record_log(&task_record, &mut logged_entries);
                    finished = true;
                    break;
                }
                AgentAction::Done { summary } => {
                    // Wait for the newest action to finish rendering before the
                    // verifier screenshot is captured.
                    if let Some((at, kind)) = last_input_at {
                        let ready = at + action_settle(kind, cfg.settle_ms);
                        if let Some(remaining) = ready.checked_duration_since(Instant::now()) {
                            sleep(remaining).await;
                        }
                    }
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
                            fresh_stream_frame(s, Some(Instant::now()), Duration::from_millis(700))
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

                        let verify_record = task_record.render(last_thought.as_deref());
                        match vision
                            .verify_done(&cfg.goal, &verify_jpeg, &history, &verify_record, summary)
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
                        task_record.record("REJECTED", &format!("done rejected: {reason}"), step);
                        flush_record_log(&task_record, &mut logged_entries);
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
                            task_record.record(
                                "FAILED",
                                "task not completed after repeated rejected done attempts",
                                step,
                            );
                            flush_record_log(&task_record, &mut logged_entries);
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
                        task_record.record("DONE", summary, step);
                        flush_record_log(&task_record, &mut logged_entries);
                        hud.update("DONE", summary, &format!("Finished in {step} steps"));
                        sleep(Duration::from_millis(1200)).await;
                        finished = true;
                        break;
                    }
                }
            }

            if let Some((status, detail)) = outcome {
                task_record.record(status, &detail, step);
            }
            flush_record_log(&task_record, &mut logged_entries);
            if let Some(kind) = executed_kind {
                last_action_was_batch_end = kind;
                last_input_at = Some((Instant::now(), kind));
                step_acted = true;
            } else if !matches!(action, AgentAction::Wait { .. }) {
                // Blocked/skipped action had no effect; brief pause avoids a hot loop.
                sleep(Duration::from_millis(120)).await;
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
            observation_ready_at = Some(Instant::now());
            sleep(Duration::from_millis(150)).await;
            continue;
        }
        last_step_had_action = step_acted;

        // Stuck-loop breaker: stop cleanly if the exact same action repeats 3 times,
        // the same action category (e.g., Shell/Launch) repeats 3 times in a row,
        // or a click/type cycle keeps hammering the same field.
        if let Some(reason) = repeated_loop_reason(&history) {
            warn!("{reason}; stopping loop.");
            task_record.record("STOPPED", reason, step);
            flush_record_log(&task_record, &mut logged_entries);
            hud.update(
                "STOPPED",
                "Action repeated 3x without progress",
                "Ready for next command",
            );
            sleep(Duration::from_millis(1000)).await;
            break;
        }

        if step_acted {
            let settle = action_settle(last_action_was_batch_end, cfg.settle_ms);
            observation_ready_at = Some(Instant::now() + settle);
            sleep(settle).await;
        } else {
            observation_ready_at = None;
            sleep(Duration::from_millis(cfg.settle_ms.min(80))).await;
        }
    }

    Ok(())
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
        (
            "reg delete hkcu\\software\\microsoft\\windows\\currentversion\\run",
            "startup registry deletion",
        ),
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

fn is_recent(recent: &[(String, Instant)], key: &str, cooldown: Duration) -> bool {
    recent
        .iter()
        .any(|(entry, at)| entry == key && at.elapsed() < cooldown)
}

fn mark_recent(recent: &mut Vec<(String, Instant)>, key: String) {
    let now = Instant::now();
    recent.retain(|(_, at)| now.duration_since(*at) < Duration::from_secs(30));
    recent.push((key, now));
}

fn launch_identity(target: &str, args: Option<&str>) -> String {
    let lower = target.trim().trim_matches('"').to_ascii_lowercase();
    let base = lower.rsplit(['\\', '/']).next().unwrap_or(&lower);
    let stem = base
        .strip_suffix(".exe")
        .unwrap_or(base)
        .trim_end_matches(':');
    let canonical = match stem {
        "microsoft notepad" => "notepad",
        "microsoft paint" | "ms paint" | "ms-paint" | "mspaint" => "paint",
        "google chrome" | "googlechrome" | "chromium" => "chrome",
        "microsoft edge" | "msedge" => "edge",
        "mozilla firefox" | "firefox" => "firefox",
        "file explorer" | "fileexplorer" | "windows explorer" | "this pc" | "my pc" => "explorer",
        "command prompt" => "cmd",
        "windows powershell" | "pwsh" => "powershell",
        "calculator" => "calc",
        "windows settings" => "settings",
        other => other,
    };
    let args_key = args
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    format!("{canonical}|{args_key}")
}

fn shell_command_identity(command: &str) -> String {
    command
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn split_shell_words(command: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut in_token = false;
    for ch in command.chars() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
            in_token = true;
        } else if ch.is_whitespace() {
            if in_token {
                words.push(std::mem::take(&mut current));
                in_token = false;
            }
        } else {
            current.push(ch);
            in_token = true;
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_token {
        words.push(current);
    }
    Some(words)
}

/// Recognizes simple GUI app launch commands that models often put in `shell`
/// (e.g. `Start-Process notepad`, `start notepad`, `notepad.exe`) so they can
/// be executed through the duplicate-safe `launch_target` path.
fn simple_shell_app_launch(command: &str) -> Option<(String, Option<String>)> {
    let trimmed = command.trim().trim_end_matches(';').trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| matches!(c, '|' | '&' | ';' | '>' | '<' | '`' | '$' | '\n' | '\r'))
    {
        return None;
    }
    let words = split_shell_words(trimmed)?;
    if words.is_empty() {
        return None;
    }
    let first = words[0].to_ascii_lowercase();
    let app: String;
    let args: Option<String>;
    match first.as_str() {
        "start-process" | "spps" => {
            let mut i = 1;
            while i < words.len() {
                let word = words[i].to_ascii_lowercase();
                if word == "-filepath" {
                    i += 1;
                    break;
                }
                if matches!(
                    word.as_str(),
                    "-windowstyle" | "-workingdirectory" | "-verb"
                ) {
                    i += 2;
                    continue;
                }
                if word.starts_with('-') {
                    return None;
                }
                break;
            }
            app = words.get(i)?.clone();
            i += 1;
            if i < words.len() {
                let word = words[i].to_ascii_lowercase();
                if word == "-argumentlist" || word == "-args" {
                    i += 1;
                    if i >= words.len() {
                        return None;
                    }
                    args = Some(words[i..].join(" "));
                } else {
                    return None;
                }
            } else {
                args = None;
            }
        }
        "start" => {
            let mut i = 1;
            while i < words.len() && words[i].starts_with('/') {
                i += 1;
            }
            if i < words.len() && words[i].is_empty() {
                i += 1;
            }
            app = words.get(i)?.clone();
            i += 1;
            args = if i < words.len() {
                Some(words[i..].join(" "))
            } else {
                None
            };
        }
        "cmd" | "cmd.exe" => {
            if words
                .get(1)
                .is_some_and(|word| word.eq_ignore_ascii_case("/c"))
            {
                return simple_shell_app_launch(&words[2..].join(" "));
            }
            return None;
        }
        _ => {
            if words.len() != 1 {
                return None;
            }
            app = words[0].clone();
            args = None;
        }
    }
    let app = app.trim().trim_matches('"').to_string();
    if !input::is_known_app_target(&app) {
        return None;
    }
    Some((app, args))
}

fn action_click_point(action: &AgentAction) -> Option<(f32, f32)> {
    match action {
        AgentAction::Click { x, y }
        | AgentAction::DoubleClick { x, y }
        | AgentAction::RightClick { x, y } => Some((*x, *y)),
        _ => None,
    }
}

fn parse_history_action(entry: &str) -> Option<AgentAction> {
    serde_json::from_str::<AgentAction>(entry).ok()
}

fn close_click_points(a: (f32, f32), b: (f32, f32), tolerance: f32) -> bool {
    let dx = a.0 - b.0;
    let dy = a.1 - b.1;
    dx * dx + dy * dy <= tolerance * tolerance
}

const SAME_TARGET_TOLERANCE: f32 = 8.0;

/// Detects action loops that exact string comparison misses: clicks on the same
/// field with slight coordinate jitter (e.g. repeatedly clicking Gmail's Subject
/// input) and click/type cycles repeating identical work on one target.
fn repeated_loop_reason(history: &[String]) -> Option<&'static str> {
    let len = history.len();
    if len < 3 {
        return None;
    }
    if history[len - 1] == history[len - 2] && history[len - 2] == history[len - 3] {
        return Some("Exact action repeated 3 times with no progress");
    }
    if history[len - 3..]
        .iter()
        .all(|h| h.contains("\"action\":\"shell\"") || h.contains("\"action\":\"launch\""))
    {
        return Some("Shell/launch action repeated 3 times with no progress");
    }

    if let [Some(a), Some(b), Some(c)] = history[len - 3..]
        .iter()
        .map(|entry| parse_history_action(entry))
        .collect::<Vec<_>>()
        .as_slice()
    {
        if let (Some(pa), Some(pb), Some(pc)) = (
            action_click_point(a),
            action_click_point(b),
            action_click_point(c),
        ) {
            if close_click_points(pa, pb, SAME_TARGET_TOLERANCE)
                && close_click_points(pa, pc, SAME_TARGET_TOLERANCE)
            {
                return Some("Click repeated 3 times on the same target");
            }
        }
    }

    if len >= 6 {
        if let [Some(a), Some(b), Some(c), Some(d), Some(e), Some(f)] = history[len - 6..]
            .iter()
            .map(|entry| parse_history_action(entry))
            .collect::<Vec<_>>()
            .as_slice()
        {
            let pair =
                |first: &AgentAction, second: &AgentAction| -> Option<((f32, f32), String)> {
                    let point = action_click_point(first)?;
                    let AgentAction::Type { text } = second else {
                        return None;
                    };
                    let text = text.trim();
                    if text.is_empty() {
                        return None;
                    }
                    Some((point, text.to_string()))
                };
            if let (Some((pa, ta)), Some((pc, tc)), Some((pe, te))) =
                (pair(a, b), pair(c, d), pair(e, f))
            {
                if ta == tc
                    && tc == te
                    && close_click_points(pa, pc, SAME_TARGET_TOLERANCE)
                    && close_click_points(pa, pe, SAME_TARGET_TOLERANCE)
                {
                    return Some("Click/type cycle repeated 3 times on the same field");
                }
            }
        }
    }

    None
}

fn describe_action(action: &AgentAction) -> String {
    match action {
        AgentAction::Click { x, y } => format!("Click at ({x:.0}, {y:.0})"),
        AgentAction::DoubleClick { x, y } => format!("Double-click at ({x:.0}, {y:.0})"),
        AgentAction::RightClick { x, y } => format!("Right-click at ({x:.0}, {y:.0})"),
        AgentAction::Drag { x1, y1, x2, y2 } => {
            format!("Drag ({x1:.0},{y1:.0})->({x2:.0},{y2:.0})")
        }
        AgentAction::Move { x, y } => format!("Move cursor to ({x:.0}, {y:.0})"),
        AgentAction::Scroll { delta, x, y } => match (x, y) {
            (Some(x), Some(y)) => format!("Scroll ({delta}) at ({x:.0}, {y:.0})"),
            _ => format!("Scroll ({delta})"),
        },
        AgentAction::Stroke { points } => format!("Draw stroke ({} points)", points.len()),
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
        assert!(!looks_like_refusal(
            "Both windows have been minimized as requested."
        ));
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
        assert!(
            unsafe_shell_reason("Start-Process mspaint -ArgumentList 'C:\\temp\\mona.jpg'")
                .is_none()
        );
        assert!(unsafe_shell_reason("mkdir C:\\Users\\Example\\Documents\\notes").is_none());
    }

    #[test]
    fn truncates_long_status_text() {
        assert_eq!(truncate_chars("short", 10), "short");
        assert_eq!(truncate_chars("abcdefghijklmnop", 10).chars().count(), 10);
    }

    #[test]
    fn loop_breaker_catches_jittered_clicks_and_click_type_cycles() {
        let click = |x: f32, y: f32| {
            serde_json::to_string(&AgentAction::Click { x, y }).expect("serialize click")
        };
        let typed = |text: &str| {
            serde_json::to_string(&AgentAction::Type {
                text: text.to_string(),
            })
            .expect("serialize type")
        };

        // Exact repeats still trip the original breaker.
        let exact = vec![
            click(700.0, 300.0),
            click(700.0, 300.0),
            click(700.0, 300.0),
        ];
        assert!(repeated_loop_reason(&exact).is_some());

        // Slightly jittered clicks on the same Gmail Subject input also trip it.
        let jittered = vec![
            click(731.0, 329.0),
            click(733.0, 330.0),
            click(730.0, 331.0),
        ];
        assert!(repeated_loop_reason(&jittered)
            .expect("jittered click loop")
            .contains("same target"));

        // Click -> type repeated on the same field with identical text trips it.
        let cycle = vec![
            click(731.0, 329.0),
            typed("Hello"),
            click(732.0, 330.0),
            typed("Hello"),
            click(731.0, 328.0),
            typed("Hello"),
        ];
        assert!(repeated_loop_reason(&cycle)
            .expect("click/type loop")
            .contains("Click/type cycle"));

        // Moving between distinct fields is progress and must not trigger the breaker.
        let form = vec![
            click(420.0, 200.0),
            typed("alice@example.com"),
            click(600.0, 280.0),
            typed("Project update"),
            click(600.0, 420.0),
            typed("Hello"),
        ];
        assert!(repeated_loop_reason(&form).is_none());

        // Two repeated clicks are a warning, not yet a stop condition.
        let two = vec![click(731.0, 329.0), click(732.0, 329.0)];
        assert!(repeated_loop_reason(&two).is_none());
    }

    #[test]
    fn recognizes_simple_shell_app_launches_without_capturing_complex_commands() {
        assert_eq!(
            simple_shell_app_launch("notepad"),
            Some(("notepad".to_string(), None))
        );
        assert_eq!(
            simple_shell_app_launch("Start-Process notepad.exe"),
            Some(("notepad.exe".to_string(), None))
        );
        assert_eq!(
            simple_shell_app_launch("start \"\" notepad"),
            Some(("notepad".to_string(), None))
        );
        assert_eq!(
            simple_shell_app_launch(
                "Start-Process -FilePath \"mspaint\" -ArgumentList \"C:\\tmp\\a.png\""
            ),
            Some(("mspaint".to_string(), Some("C:\\tmp\\a.png".to_string())))
        );
        assert_eq!(
            simple_shell_app_launch("cmd.exe /c start notepad"),
            Some(("notepad".to_string(), None))
        );

        // Complex scripts, pipelines, and arbitrary commands stay on the normal shell path.
        assert!(simple_shell_app_launch("Get-Process notepad | Stop-Process").is_none());
        assert!(simple_shell_app_launch("Start-Process notepad -PassThru").is_none());
        assert!(simple_shell_app_launch("dir C:\\Windows").is_none());
        assert!(simple_shell_app_launch("notepad C:\\temp\\notes.txt").is_none());
    }

    #[test]
    fn launch_identity_aliases_and_recent_cooldown_prevent_duplicates() {
        assert_eq!(launch_identity("notepad", None), "notepad|");
        assert_eq!(
            launch_identity("C:\\Windows\\notepad.exe", None),
            "notepad|"
        );
        assert_eq!(launch_identity("Microsoft Notepad", None), "notepad|");
        assert_eq!(launch_identity("mspaint", None), "paint|");
        assert_ne!(launch_identity("notepad", Some("a.txt")), "notepad|");

        let mut recent = Vec::new();
        mark_recent(&mut recent, "notepad|".to_string());
        assert!(is_recent(&recent, "notepad|", Duration::from_secs(12)));
        assert!(!is_recent(&recent, "paint|", Duration::from_secs(12)));
    }

    #[test]
    fn scope_guard_blocks_unrequested_app_launches() {
        // Typing text does not authorize opening Notepad or any other app.
        assert!(!launch_allowed_by_goal("Type hello", "notepad"));
        assert!(!launch_allowed_by_goal("Type hello", "mspaint"));
        assert!(!launch_allowed_by_goal("Type hello", "chrome"));
        assert!(!launch_allowed_by_goal("Type hello", "explorer"));
        assert!(!launch_allowed_by_goal("Type hello", "calculator"));

        // Explicitly requested apps are allowed (including common aliases).
        assert!(launch_allowed_by_goal(
            "Open Notepad and type hello",
            "notepad"
        ));
        assert!(launch_allowed_by_goal(
            "open notepad.exe",
            "Microsoft Notepad"
        ));
        assert!(launch_allowed_by_goal(
            "Draw a house in MS Paint",
            "mspaint"
        ));
        assert!(launch_allowed_by_goal(
            "Go to https://example.com",
            "chrome"
        ));
        assert!(launch_allowed_by_goal(
            "Open Google in the browser",
            "msedge"
        ));
        assert!(launch_allowed_by_goal("Open Downloads folder", "explorer"));
        assert!(launch_allowed_by_goal("Open Music", "shell:My Music"));
        assert!(launch_allowed_by_goal("Open calculator", "calc"));

        // Shell app-launch attempts for unrequested apps are detected too.
        assert_eq!(
            shell_may_launch_app("Start-Process notepad -PassThru"),
            Some("notepad".to_string())
        );
        assert!(shell_may_launch_app("Get-Process notepad | Stop-Process").is_none());
    }

    #[test]
    fn typing_dedupe_prevents_hellollo_and_stale_retypes() {
        // The exact reported failure: "hello" was already typed, then a stale
        // screenshot causes "llo" (or another partial suffix) to be typed again.
        assert_eq!(
            plan_typing(Some("hello"), "llo"),
            TypingDecision::Skip("suffix \"llo\" is already part of typed text \"hello\"".into())
        );
        assert!(matches!(
            plan_typing(Some("hello"), "lo"),
            TypingDecision::Skip(_)
        ));
        assert!(matches!(
            plan_typing(Some("hello"), "o"),
            TypingDecision::Skip(_)
        ));
        assert!(matches!(
            plan_typing(Some("hello"), "hello"),
            TypingDecision::Skip(_)
        ));
        assert!(matches!(
            plan_typing(Some("hello"), "hel"),
            TypingDecision::Skip(_)
        ));

        // Legitimate follow-up text and partial-to-full continuation still work.
        assert_eq!(
            plan_typing(None, "hello"),
            TypingDecision::Type {
                text: "hello".into(),
                combined: "hello".into()
            }
        );
        assert_eq!(
            plan_typing(Some("hello"), " world"),
            TypingDecision::Type {
                text: " world".into(),
                combined: "hello world".into()
            }
        );
        assert_eq!(
            plan_typing(Some("hello"), "hello world"),
            TypingDecision::Type {
                text: " world".into(),
                combined: "hello world".into()
            }
        );
        assert_eq!(
            plan_typing(Some("he"), "llo"),
            TypingDecision::Type {
                text: "llo".into(),
                combined: "hello".into()
            }
        );
    }

    #[test]
    fn task_record_renders_goal_actions_and_observations() {
        let mut record = TaskRecord::new("Type hello");
        assert!(record.render(None).contains("No actions executed yet."));
        record.record("OBSERVED", "Focused: Edit \"Search\"", 1);
        record.record("SKIPPED", "duplicate launch \"notepad\" skipped", 2);
        record.record("EXECUTED", "type \"hello\" (5 chars)", 3);
        let rendered = record.render(Some("Type hello once then stop."));
        assert!(rendered.contains("User request: Type hello"));
        assert!(rendered.contains("Your previous thought: Type hello once then stop."));
        assert!(rendered.contains("[SKIPPED] duplicate launch"));
        assert!(rendered.contains("[EXECUTED] type \"hello\""));
        assert!(rendered.contains("[OBSERVED] Focused"));
    }

    #[test]
    fn post_action_settle_waits_for_typing_and_rendering() {
        assert!(action_settle(ActionKind::Type, 80) >= Duration::from_millis(400));
        assert!(action_settle(ActionKind::Click, 80) >= Duration::from_millis(250));
        assert!(action_settle(ActionKind::Drag, 80) >= Duration::from_millis(200));
        assert!(action_settle(ActionKind::Hotkey, 80) >= Duration::from_millis(300));
        assert!(action_settle(ActionKind::Navigate, 80) >= Duration::from_millis(800));
        assert!(action_settle(ActionKind::Launch, 80) >= Duration::from_millis(1200));
        assert_eq!(
            action_settle(ActionKind::Other, 500),
            Duration::from_millis(500)
        );
    }
}
