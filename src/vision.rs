use crate::canvas::DrawAnnotation;
use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use tracing::warn;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum AgentAction {
    Click {
        x: f32,
        y: f32,
    },
    DoubleClick {
        x: f32,
        y: f32,
    },
    RightClick {
        x: f32,
        y: f32,
    },
    Drag {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
    },
    Move {
        x: f32,
        y: f32,
    },
    Scroll {
        delta: i32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<f32>,
    },
    Stroke {
        points: Vec<[f32; 2]>,
    },
    Type {
        text: String,
    },
    Hotkey {
        keys: Vec<String>,
    },
    Launch {
        target: String,
        #[serde(default)]
        args: Option<String>,
    },
    Shell {
        command: String,
    },
    Minimize,
    Wait {
        ms: u64,
    },
    Annotate {
        annotations: Vec<DrawAnnotation>,
        summary: String,
    },
    Done {
        summary: String,
    },
}

#[derive(Debug, Clone, Deserialize)]
pub struct DoneVerification {
    pub complete: bool,
    #[serde(default)]
    pub reason: String,
}

pub fn parse_verification(raw: &str) -> Result<DoneVerification> {
    let cleaned = raw
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    if let Ok(v) = serde_json::from_str::<DoneVerification>(cleaned) {
        return Ok(v);
    }
    if let (Some(start), Some(end)) = (cleaned.find('{'), cleaned.rfind('}')) {
        if end > start {
            return serde_json::from_str::<DoneVerification>(&cleaned[start..=end])
                .with_context(|| format!("Failed to parse verification JSON from: {cleaned}"));
        }
    }
    bail!("Failed to parse verification JSON from: {cleaned}")
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ActionResponse {
    Batch { actions: Vec<AgentAction> },
    Single(AgentAction),
}

/// One model turn: a short private plan/reasoning sentence plus the actions to run.
#[derive(Debug, Clone)]
pub struct AgentStep {
    pub thought: String,
    pub actions: Vec<AgentAction>,
}

fn strip_code_fences(raw: &str) -> &str {
    raw.trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim()
}

fn repair_action_json(raw: &str) -> String {
    let trimmed = strip_code_fences(raw);
    let mut repaired = trimmed
        .replace(",y\":", ",\"y\":")
        .replace(",x\":", ",\"x\":")
        .replace(" y\":", " \"y\":")
        .replace(" x\":", " \"x\":");

    // Repair missing `"y":` like `{"action":"click","x":320,515}`
    if !repaired.contains("\"y\"") {
        if let Some(x_pos) = repaired.find("\"x\"") {
            if let Some(rel_comma) = repaired[x_pos..].find(',') {
                let insert_at = x_pos + rel_comma + 1;
                let rest = repaired[insert_at..].trim_start();
                if rest.as_bytes().first().is_some_and(|b| b.is_ascii_digit()) {
                    repaired.insert_str(insert_at, "\"y\":");
                }
            }
        }
    }

    // Strip a stray extra trailing '}' if the model double-closed a JSON object.
    while repaired.ends_with("}}")
        && !repaired.contains("\"actions\"")
        && !repaired.contains("\"annotations\"")
    {
        repaired.pop();
    }
    repaired
}

pub fn parse_step(raw: &str) -> Result<AgentStep> {
    let trimmed = strip_code_fences(raw);
    let repaired = repair_action_json(trimmed);
    let value: serde_json::Value = serde_json::from_str(&repaired)
        .with_context(|| format!("Failed to parse AgentAction(s) from: {trimmed}"))?;

    let mut thought = value
        .get("thought")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if thought.is_empty() {
        thought = value
            .get("plan")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
    }

    let parsed: ActionResponse = serde_json::from_value(value)
        .with_context(|| format!("Failed to parse AgentAction(s) from: {trimmed}"))?;

    let mut list = match parsed {
        ActionResponse::Batch { actions } => actions,
        ActionResponse::Single(a) => vec![a],
    };
    if list.is_empty() {
        bail!("Model returned an empty actions list");
    }
    list.truncate(5);
    Ok(AgentStep {
        thought,
        actions: list,
    })
}

#[cfg(test)]
pub fn parse_actions(raw: &str) -> Result<Vec<AgentAction>> {
    Ok(parse_step(raw)?.actions)
}

pub enum VisionClient {
    Http(HttpVisionClient),
    WebSocket(WsVisionClient),
}

impl VisionClient {
    pub fn new_http(api_url: String, api_key: String, model: String) -> Result<Self> {
        Ok(Self::Http(HttpVisionClient::new(api_url, api_key, model)?))
    }

    pub async fn new_ws(ws_url: String, api_key: String, model: String) -> Result<Self> {
        Ok(Self::WebSocket(
            WsVisionClient::connect(ws_url, api_key, model).await?,
        ))
    }

    pub async fn next_actions(
        &self,
        goal: &str,
        jpeg_bytes: &[u8],
        ui_tree: &str,
        history: &[String],
        screen_unchanged: bool,
        task_log: &str,
    ) -> Result<AgentStep> {
        match self {
            Self::Http(c) => {
                c.next_actions(
                    goal,
                    jpeg_bytes,
                    ui_tree,
                    history,
                    screen_unchanged,
                    task_log,
                )
                .await
            }
            Self::WebSocket(c) => {
                c.next_actions(
                    goal,
                    jpeg_bytes,
                    ui_tree,
                    history,
                    screen_unchanged,
                    task_log,
                )
                .await
            }
        }
    }

    /// Asks the vision model to verify that a claimed `done` is actually visible in
    /// the current screenshot. Returns `Ok(None)` for transports without HTTP verification.
    pub async fn verify_done(
        &self,
        goal: &str,
        jpeg_bytes: &[u8],
        history: &[String],
        task_log: &str,
        summary: &str,
    ) -> Result<Option<DoneVerification>> {
        match self {
            Self::Http(c) => Ok(Some(
                c.verify_done(goal, jpeg_bytes, history, task_log, summary)
                    .await?,
            )),
            Self::WebSocket(_) => Ok(None),
        }
    }

    pub async fn push_stream_frame(&self, jpeg_bytes: &[u8]) -> Result<()> {
        if let Self::WebSocket(c) = self {
            c.push_stream_frame(jpeg_bytes).await?;
        }
        Ok(())
    }
}

const MAX_TRANSIENT_ATTEMPTS: usize = 4;
const RETRY_BASE_DELAY_MS: u64 = 800;
const MAX_RETRY_DELAY: Duration = Duration::from_secs(12);

/// Computes the delay before retrying a transient vision request.
///
/// Uses exponential backoff starting at 800ms (0.8s, 1.6s, 3.2s, ...).
/// A numeric `Retry-After` header takes precedence when supplied. Both
/// sources are capped at 12 seconds.
fn retry_delay(attempt: u32, retry_after_secs: Option<u64>) -> Duration {
    if let Some(secs) = retry_after_secs {
        return Duration::from_secs(secs).min(MAX_RETRY_DELAY);
    }
    let factor = 1u64.checked_shl(attempt).unwrap_or(u64::MAX);
    Duration::from_millis(RETRY_BASE_DELAY_MS.saturating_mul(factor)).min(MAX_RETRY_DELAY)
}

fn retry_after_secs(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

pub struct HttpVisionClient {
    http: Client,
    api_url: String,
    api_key: String,
    model: String,
}

impl HttpVisionClient {
    pub fn new(api_url: String, api_key: String, model: String) -> Result<Self> {
        // Persistent HTTP/2 + connection pooling to avoid per-step TLS handshakes.
        let http = Client::builder()
            .pool_max_idle_per_host(4)
            .tcp_keepalive(Duration::from_secs(30))
            .timeout(Duration::from_secs(30))
            .build()
            .context("Failed to build persistent HTTP client")?;

        Ok(Self {
            http,
            api_url,
            api_key,
            model,
        })
    }

    async fn send_with_transient_retries(
        &self,
        body: &serde_json::Value,
        operation: &str,
    ) -> Result<reqwest::Response> {
        let mut last_err: Option<anyhow::Error> = None;

        for attempt in 0..MAX_TRANSIENT_ATTEMPTS {
            let mut req = self.http.post(&self.api_url).json(body);
            if !self.api_key.is_empty() {
                req = req.bearer_auth(&self.api_key);
            }

            let resp = match req.send().await {
                Ok(r) => r,
                Err(err) if err.is_timeout() => {
                    return Err(
                        anyhow::Error::new(err).context(format!("{operation} request timed out"))
                    );
                }
                Err(err) => {
                    let err =
                        anyhow::Error::new(err).context(format!("{operation} request failed"));
                    if attempt + 1 < MAX_TRANSIENT_ATTEMPTS {
                        let delay = retry_delay(attempt as u32, None);
                        warn!(
                            "{operation} request failed on attempt {}/{}: {err}; retrying in {}ms",
                            attempt + 1,
                            MAX_TRANSIENT_ATTEMPTS,
                            delay.as_millis()
                        );
                        last_err = Some(err);
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    last_err = Some(err);
                    break;
                }
            };

            let status = resp.status();
            if status.as_u16() == 429 || status.is_server_error() {
                let retry_after = retry_after_secs(resp.headers());
                let err = anyhow!("{operation} returned transient HTTP status {status}");
                if attempt + 1 < MAX_TRANSIENT_ATTEMPTS {
                    let delay = retry_delay(attempt as u32, retry_after);
                    warn!(
                        "{operation} returned transient HTTP status {status} on attempt {}/{}; retrying in {}ms",
                        attempt + 1,
                        MAX_TRANSIENT_ATTEMPTS,
                        delay.as_millis()
                    );
                    last_err = Some(err);
                    tokio::time::sleep(delay).await;
                    continue;
                }
                last_err = Some(err);
                break;
            }

            return resp
                .error_for_status()
                .with_context(|| format!("{operation} returned HTTP error"));
        }

        Err(last_err.unwrap_or_else(|| anyhow!("{operation} request failed")))
    }

    pub async fn next_actions(
        &self,
        goal: &str,
        jpeg_bytes: &[u8],
        ui_tree: &str,
        history: &[String],
        screen_unchanged: bool,
        task_log: &str,
    ) -> Result<AgentStep> {
        let b64 = BASE64.encode(jpeg_bytes);
        let data_url = format!("data:image/jpeg;base64,{b64}");
        let prompt_text =
            build_user_prompt_with_log(goal, ui_tree, history, screen_unchanged, task_log);

        let mut body = json!({
            "model": self.model,
            "temperature": 0.0,
            "max_tokens": 1200,
            "response_format": { "type": "json_object" },
            "messages": [
                { "role": "system", "content": SYSTEM_PROMPT },
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": prompt_text },
                        { "type": "image_url", "image_url": { "url": data_url } }
                    ]
                }
            ]
        });
        if self.api_url.contains("generativelanguage.googleapis.com") {
            // Light internal reasoning for planning without the latency of a full
            // high-effort thinking pass.
            body["reasoning_effort"] = json!("low");
        }

        // JSON/content failures use a separate retry budget from transient
        // transport failures handled by `send_with_transient_retries`.
        const MAX_CONTENT_ATTEMPTS: usize = 3;
        let mut last_err: Option<anyhow::Error> = None;

        for content_attempt in 0..MAX_CONTENT_ATTEMPTS {
            let resp = self
                .send_with_transient_retries(&body, "Vision API")
                .await?;

            let payload: serde_json::Value = match resp.json().await {
                Ok(p) => p,
                Err(err) => {
                    last_err =
                        Some(anyhow::Error::new(err).context("Invalid JSON from Vision API"));
                    if content_attempt + 1 < MAX_CONTENT_ATTEMPTS {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                    break;
                }
            };
            let content = payload["choices"][0]["message"]["content"]
                .as_str()
                .context("Missing choices[0].message.content in response")?;
            match parse_step(content) {
                Ok(step) => return Ok(step),
                Err(err) => {
                    last_err = Some(err);
                    if content_attempt + 1 < MAX_CONTENT_ATTEMPTS {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                    break;
                }
            }
        }

        Err(last_err.unwrap_or_else(|| anyhow!("Vision API request failed")))
    }

    pub async fn verify_done(
        &self,
        goal: &str,
        jpeg_bytes: &[u8],
        history: &[String],
        task_log: &str,
        summary: &str,
    ) -> Result<DoneVerification> {
        let b64 = BASE64.encode(jpeg_bytes);
        let data_url = format!("data:image/jpeg;base64,{b64}");
        let recent = format_recent(history);
        let prompt_text = format!(
            "Goal: {goal}\nTASK RECORD (ground truth of what was actually requested and executed):\n{task_log}\nAgent's claimed completion summary: {summary}\nRecent actions: {recent}\n\nInspect the attached screenshot (taken AFTER the claimed completion) and decide whether the user's goal is visibly, genuinely complete. Reply ONLY JSON: {{\"complete\":true,\"reason\":\"short reason\"}}"
        );
        let mut body = json!({
            "model": self.model,
            "temperature": 0.0,
            "max_tokens": 160,
            "response_format": { "type": "json_object" },
            "messages": [
                { "role": "system", "content": DONE_VERIFIER_SYSTEM_PROMPT },
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": prompt_text },
                        { "type": "image_url", "image_url": { "url": data_url } }
                    ]
                }
            ]
        });
        if self.api_url.contains("generativelanguage.googleapis.com") {
            body["reasoning_effort"] = json!("none");
        }

        // JSON/content failures use a separate retry budget from transient
        // transport failures handled by `send_with_transient_retries`.
        const MAX_CONTENT_ATTEMPTS: usize = 2;
        let mut last_err: Option<anyhow::Error> = None;
        for content_attempt in 0..MAX_CONTENT_ATTEMPTS {
            let resp = self
                .send_with_transient_retries(&body, "Done verification")
                .await?;
            let payload: serde_json::Value = match resp.json().await {
                Ok(p) => p,
                Err(err) => {
                    last_err = Some(
                        anyhow::Error::new(err).context("Invalid JSON from done verification"),
                    );
                    if content_attempt + 1 < MAX_CONTENT_ATTEMPTS {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                    break;
                }
            };
            let content = payload["choices"][0]["message"]["content"]
                .as_str()
                .context("Missing choices[0].message.content in verification response")?;
            match parse_verification(content) {
                Ok(v) => return Ok(v),
                Err(err) => {
                    last_err = Some(err);
                    if content_attempt + 1 < MAX_CONTENT_ATTEMPTS {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                    break;
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("Done verification failed")))
    }
}

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub struct WsVisionClient {
    ws_url: String,
    api_key: String,
    model: String,
    is_gemini_live: bool,
    stream: Mutex<WsStream>,
}

impl WsVisionClient {
    pub async fn connect(ws_url: String, api_key: String, model: String) -> Result<Self> {
        let is_gemini_live = ws_url.contains("BidiGenerateContent");
        let stream = Self::dial(&ws_url, &api_key, &model, is_gemini_live).await?;
        Ok(Self {
            ws_url,
            api_key,
            model,
            is_gemini_live,
            stream: Mutex::new(stream),
        })
    }

    async fn dial(
        ws_url: &str,
        api_key: &str,
        model: &str,
        is_gemini_live: bool,
    ) -> Result<WsStream> {
        let mut req = ws_url
            .into_client_request()
            .context("Invalid WebSocket URL")?;
        if !api_key.is_empty() && !is_gemini_live {
            let val = HeaderValue::from_str(&format!("Bearer {api_key}"))
                .context("Invalid API key header")?;
            req.headers_mut().insert("Authorization", val);
        }
        let (mut stream, _) = tokio::time::timeout(Duration::from_secs(15), connect_async(req))
            .await
            .context("Timed out after 15s connecting to WebSocket vision server")?
            .context("Failed to connect to WebSocket vision server")?;

        if is_gemini_live {
            let model_path = if model.starts_with("models/") {
                model.to_string()
            } else {
                format!("models/{model}")
            };
            let setup = json!({
                "setup": {
                    "model": model_path,
                    "generationConfig": {
                        "responseModalities": ["TEXT"],
                        "temperature": 0.0
                    },
                    "systemInstruction": {
                        "parts": [{ "text": SYSTEM_PROMPT }]
                    }
                }
            })
            .to_string();
            tokio::time::timeout(
                Duration::from_secs(10),
                stream.send(Message::Text(setup.into())),
            )
            .await
            .context("Timed out sending Gemini Live setup")?
            .context("Failed to send Gemini Live setup")?;
        }

        Ok(stream)
    }

    async fn read_response(stream: &mut WsStream, is_gemini_live: bool) -> Result<AgentStep> {
        let mut live_text = String::new();
        loop {
            let frame = match stream.next().await {
                Some(frame) => frame.context("WebSocket receive error")?,
                None => bail!("WebSocket stream ended unexpectedly"),
            };
            match frame {
                Message::Text(txt) => {
                    if !is_gemini_live {
                        return parse_step(&txt);
                    }
                    let val: serde_json::Value =
                        serde_json::from_str(&txt).context("Invalid Gemini Live JSON")?;
                    if val.get("error").is_some() {
                        bail!("Gemini Live error: {}", val["error"]);
                    }
                    if val.get("goAway").is_some() {
                        bail!("Gemini Live server requested goAway");
                    }
                    if let Some(parts) = val["serverContent"]["modelTurn"]["parts"].as_array() {
                        for p in parts {
                            if let Some(t) = p["text"].as_str() {
                                live_text.push_str(t);
                            }
                        }
                    }
                    if val["serverContent"]["turnComplete"].as_bool() == Some(true) {
                        if live_text.trim().is_empty() {
                            bail!("Gemini Live turn completed without a text response");
                        }
                        return parse_step(&live_text);
                    }
                }
                Message::Close(_) => bail!("WebSocket server closed the connection"),
                _ => continue,
            }
        }
    }

    pub async fn next_actions(
        &self,
        goal: &str,
        jpeg_bytes: &[u8],
        ui_tree: &str,
        history: &[String],
        screen_unchanged: bool,
        task_log: &str,
    ) -> Result<AgentStep> {
        let b64 = BASE64.encode(jpeg_bytes);
        let prompt_text =
            build_user_prompt_with_log(goal, ui_tree, history, screen_unchanged, task_log);

        let msg = if self.is_gemini_live {
            json!({
                "clientContent": {
                    "turns": [{
                        "role": "user",
                        "parts": [
                            { "inlineData": { "mimeType": "image/jpeg", "data": b64 } },
                            { "text": prompt_text }
                        ]
                    }],
                    "turnComplete": true
                }
            })
            .to_string()
        } else {
            json!({
                "type": "vision_step",
                "model": self.model,
                "goal": goal,
                "ui_tree": ui_tree,
                "recent": format_recent(history),
                "task_record": task_log,
                "screen_unchanged": screen_unchanged,
                "image_jpeg_base64": b64,
            })
            .to_string()
        };

        const MAX_ATTEMPTS: usize = 2;
        const SEND_TIMEOUT: Duration = Duration::from_secs(10);
        const RESPONSE_TIMEOUT: Duration = Duration::from_secs(20);
        let mut guard = self.stream.lock().await;
        let mut last_err: Option<anyhow::Error> = None;

        for attempt in 0..MAX_ATTEMPTS {
            let send_res =
                tokio::time::timeout(SEND_TIMEOUT, guard.send(Message::Text(msg.clone().into())))
                    .await;
            let send_err = match send_res {
                Ok(Ok(())) => None,
                Ok(Err(err)) => Some(anyhow::Error::new(err).context("WebSocket send failed")),
                Err(_) => Some(anyhow!("WebSocket send timed out")),
            };

            if let Some(err) = send_err {
                last_err = Some(err);
                if attempt + 1 < MAX_ATTEMPTS {
                    warn!("WebSocket vision send failed ({last_err:?}); reconnecting");
                    *guard = Self::dial(
                        &self.ws_url,
                        &self.api_key,
                        &self.model,
                        self.is_gemini_live,
                    )
                    .await
                    .context("WebSocket reconnect failed")?;
                    continue;
                }
                break;
            }

            let read_res = tokio::time::timeout(
                RESPONSE_TIMEOUT,
                Self::read_response(&mut guard, self.is_gemini_live),
            )
            .await;
            match read_res {
                Ok(Ok(actions)) => return Ok(actions),
                Ok(Err(err)) => {
                    warn!("WebSocket vision response failed: {err}");
                    last_err = Some(err);
                }
                Err(_) => {
                    last_err = Some(anyhow!(
                        "Timed out after {}s waiting for WebSocket vision response",
                        RESPONSE_TIMEOUT.as_secs()
                    ));
                    warn!("{last_err:?}");
                }
            }

            if attempt + 1 < MAX_ATTEMPTS {
                // Reconnect before retrying so a stale/late response can't be read as the next reply.
                *guard = Self::dial(
                    &self.ws_url,
                    &self.api_key,
                    &self.model,
                    self.is_gemini_live,
                )
                .await
                .context("WebSocket reconnect failed")?;
            }
        }

        Err(last_err.unwrap_or_else(|| anyhow!("WebSocket vision request failed")))
    }

    pub async fn push_stream_frame(&self, jpeg_bytes: &[u8]) -> Result<()> {
        if !self.is_gemini_live {
            return Ok(());
        }
        let b64 = BASE64.encode(jpeg_bytes);
        let msg = json!({
            "realtimeInput": {
                "mediaChunks": [{
                    "mimeType": "image/jpeg",
                    "data": b64
                }]
            }
        })
        .to_string();
        let mut guard = self.stream.lock().await;
        match tokio::time::timeout(
            Duration::from_secs(5),
            guard.send(Message::Text(msg.into())),
        )
        .await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => bail!("WebSocket stream frame send failed: {err}"),
            Err(_) => bail!("WebSocket stream frame send timed out"),
        }
    }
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

fn recent_repeated_click(history: &[String]) -> bool {
    let len = history.len();
    if len < 2 {
        return false;
    }
    let Some(a) = parse_history_action(&history[len - 2]) else {
        return false;
    };
    let Some(b) = parse_history_action(&history[len - 1]) else {
        return false;
    };
    match (action_click_point(&a), action_click_point(&b)) {
        (Some(pa), Some(pb)) => close_click_points(pa, pb, SAME_TARGET_TOLERANCE),
        _ => false,
    }
}

fn recent_repeated_click_and_type(history: &[String]) -> bool {
    let len = history.len();
    if len < 4 {
        return false;
    }
    let parsed: Vec<Option<AgentAction>> = history[len - 4..]
        .iter()
        .map(|entry| parse_history_action(entry))
        .collect();
    let [Some(a), Some(b), Some(c), Some(d)] = parsed.as_slice() else {
        return false;
    };
    let (Some(click_a), Some(click_c)) = (action_click_point(a), action_click_point(c)) else {
        return false;
    };
    let (AgentAction::Type { text: text_b }, AgentAction::Type { text: text_d }) = (b, d) else {
        return false;
    };
    !text_b.trim().is_empty()
        && text_b.trim() == text_d.trim()
        && close_click_points(click_a, click_c, SAME_TARGET_TOLERANCE)
}

fn launch_action_key(action: &AgentAction) -> Option<(String, String)> {
    let AgentAction::Launch { target, args } = action else {
        return None;
    };
    let lower = target.trim().trim_matches('"').to_ascii_lowercase();
    let base = lower.rsplit(['\\', '/']).next().unwrap_or(&lower);
    let stem = base.strip_suffix(".exe").unwrap_or(base);
    Some((
        stem.to_string(),
        args.as_deref().unwrap_or("").trim().to_ascii_lowercase(),
    ))
}

fn recent_repeated_launch(history: &[String]) -> bool {
    let len = history.len();
    if len < 2 {
        return false;
    }
    let (Some(a), Some(b)) = (
        parse_history_action(&history[len - 2]),
        parse_history_action(&history[len - 1]),
    ) else {
        return false;
    };
    match (launch_action_key(&a), launch_action_key(&b)) {
        (Some(ka), Some(kb)) => ka == kb,
        _ => false,
    }
}

fn focused_ui_line(ui_tree: &str) -> Option<&str> {
    ui_tree
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("FocusedElement:") || line.contains(" FOCUSED]"))
}

#[cfg(test)]
fn build_user_prompt(
    goal: &str,
    ui_tree: &str,
    history: &[String],
    screen_unchanged: bool,
) -> String {
    build_user_prompt_with_log(goal, ui_tree, history, screen_unchanged, "")
}

fn last_history_was_type(history: &[String]) -> bool {
    history
        .last()
        .and_then(|entry| parse_history_action(entry))
        .is_some_and(|action| matches!(action, AgentAction::Type { .. }))
}

fn build_user_prompt_with_log(
    goal: &str,
    ui_tree: &str,
    history: &[String],
    screen_unchanged: bool,
    task_log: &str,
) -> String {
    let recent = format_recent(history);
    let record_section = if task_log.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\nTASK RECORD (ground truth: what the user asked and what actually happened):\n{}\nUse this record instead of guessing. The screenshot can lag a moment behind the newest executed action; never redo an action the record marks EXECUTED unless the record or screen clearly shows it had no effect.",
            task_log.trim()
        )
    };
    let exact_repeat =
        history.len() >= 2 && history[history.len() - 1] == history[history.len() - 2];
    let repeat_hint = if recent_repeated_click_and_type(history) {
        "\nWARNING: You clicked the same field and typed the same text twice with no progress. Check which element is FOCUSED; do NOT repeat this click/type cycle—click a different field or ensure the focused field accepts the text."
    } else if recent_repeated_click(history) {
        "\nWARNING: Your last two actions clicked the same spot. If that is a text field it is ALREADY FOCUSED—do NOT click it again; use type to enter its text, or choose a different target."
    } else if recent_repeated_launch(history) {
        "\nWARNING: You already launched this app on the previous step. Do NOT launch it again—cold apps such as Notepad can take a few seconds to show their window. Wait/inspect or click its taskbar/window button; never use shell/Start-Process to open apps."
    } else if exact_repeat {
        "\nWARNING: You repeated the exact same action twice with no progress. Pick a DIFFERENT approach (e.g. Ctrl+L to focus the address bar, click an exact UI element, or use launch)."
    } else {
        ""
    };
    let unchanged_hint = if screen_unchanged {
        "\nWARNING: The screenshot is unchanged since the previous step. If your last action just focused a text field (see FOCUSED/Keyboard focus), that is expected: do NOT click it again—type into it or move to the next field. Otherwise your last action missed or had no visible effect; choose a different target or approach."
    } else {
        ""
    };
    let typing_hint = if last_history_was_type(history) {
        "\nNOTE: Your last action typed text (see TASK RECORD). The app may still be rendering it; do NOT type the same text or a partial suffix again. Check the field, click/Tab to the next field, or emit a short wait if needed."
    } else {
        ""
    };
    let uia_section = if ui_tree.is_empty() {
        String::new()
    } else {
        format!("\nVisible UI elements (exact normalized [x,y]):\n{ui_tree}")
    };
    let focus_hint = match focused_ui_line(ui_tree) {
        Some(line) => format!(
            "\nKeyboard focus is currently on: {line}\nThat field already has focus. If it needs text (Subject/To/Body/search), TYPE into it now—do NOT click it again. If it is already filled, click or Tab to the next field."
        ),
        None => String::new(),
    };
    format!(
        "Goal: {goal}{record_section}\nRecent actions: {recent}{uia_section}{focus_hint}{repeat_hint}{unchanged_hint}{typing_hint}"
    )
}

fn format_recent(history: &[String]) -> String {
    if history.is_empty() {
        "None".to_string()
    } else {
        history
            .iter()
            .rev()
            .take(6)
            .rev()
            .cloned()
            .collect::<Vec<_>>()
            .join(" -> ")
    }
}

const SYSTEM_PROMPT: &str = concat!(
    "You are a general-purpose, cursor-first Windows Computer-Use Agent (CUA) that can control the entire PC. ",
    "You receive a downscaled screenshot, a TASK RECORD (the ground truth of the user's request and every action already actually executed/skipped/blocked), and Windows UI Automation elements with exact [0..1000] coordinates. ",
    "Return ONLY valid JSON with a brief private thought/plan before the action(s): {\"thought\":\"one concise sentence: request vs actual state, what remains, next concrete action\",\"actions\":[...]} (1-4 actions). A single action object is also accepted. ",
    "The thought is your own quick reasoning: check the TASK RECORD (not just the screenshot, which may lag a moment) so you do not repeat work or lose context. Keep it to one short sentence.\n",
    "Rules:\n",
    "1. YOU CAN SEE AND CONTROL THE ENTIRE SCREEN: You can move, click, double_click, right_click, drag, and scroll ANYWHERE on screen (`x` and `y` in `[0..1000]`). Use exact `@(x,y)` UIA coordinates or visual positions freely across any app, window, desktop, or taskbar. NEVER use Win+D, Win+R, Win+E, or Ctrl+Shift+Esc.\n",
    "2. NEVER use \"shell\" to search for, open, or play files/songs/folders, and prefer clicking the window's 'X' button or pressing Alt+F4 to close apps rather than guessing process names in \"shell\" (exception: creating a local file that was explicitly requested, or opening a picture ONLY when the user explicitly asks you to import/open an existing image).\n",
    "3. To minimize the current window, ALWAYS use {\"action\":\"minimize\"}—NEVER click 'X' or press Alt+F4 when asked to minimize!\n",
    "4. In Chrome/browsers, use Ctrl+T for a new tab, Ctrl+W to close a tab, and Ctrl+L to focus the address bar. NEVER use {\"action\":\"launch\",...} if that app/folder is already open on screen (Paint, Notepad, Chrome, Explorer, etc.)—click its window/taskbar button to focus it instead. ONLY launch an app when it is genuinely not open yet.\n",
    "5. POINTER CONTROL: click/double_click/right_click glide to the exact target [x,y]. For sliders, selections, and shapes use {\"action\":\"drag\",\"x1\":...,\"y1\":...,\"x2\":...,\"y2\":...} with exact start/end inside the target. For scrolling include x and y over the pane/list to scroll (positive delta = up, negative = down): {\"action\":\"scroll\",\"x\":650,\"y\":600,\"delta\":-3}. For curved freehand drawing use stroke with 2-48 points: {\"action\":\"stroke\",\"points\":[[x1,y1],[x2,y2],...]}. Use move only to hover.\n",
    "6. SHOW vs DO: If the user asks a strategy, location, or 'show me' question (e.g. 'where should I attack in Clash of Clans' or 'show me where the button is'), do NOT click—return {\"action\":\"annotate\",\"annotations\":[...],\"summary\":\"...\"} to draw arrows, circles, rects, or text callouts directly on screen!\n",
    "7. STRICT SCOPE: Execute ONLY what the user explicitly asked for. NEVER launch or open an app the user did not ask for or clearly need; if the user only asks to type/text something, type into the already focused field/window and do NOT open Notepad, Paint, or any other app. NEVER play media, open files inside a folder, send messages, or take unrequested extra steps. When asked to open a folder (like Music), return \"done\" as soon as the folder is open. The TASK RECORD is authoritative: never claim in your thought or done summary that you did something the record does not show as EXECUTED.\n",
    "8. NEVER type unless the target window/input was just clicked or is clearly focused. Emit each piece of text EXACTLY ONCE: after a type action the screen can lag briefly, so do NOT re-type the same string or a partial suffix (e.g. typing 'llo' after 'hello' creates 'hellollo'). If the TASK RECORD says the text was already typed, trust it and move on or wait. Return \"done\" ONLY when the user's goal is visibly complete on screen. NEVER return \"done\" with an excuse, refusal, or claim that a task is impossible/beyond capability—a rejected done wastes a step and the task will be retried.\n",
    "9. NEVER REFUSE OR GIVE UP: You control the whole PC with mouse, keyboard, PowerShell (\"shell\"), downloads, and apps. If a task seems hard (drawing a picture, writing a long document), break it into concrete actions and DO it. Do not explain limitations—act.\n",
    "10. DRAWING / PAINTING (e.g. \"draw Spider-Man in MS Paint\" or \"draw the Mona Lisa in MS Paint\"): You MUST actually draw it in the Paint canvas with native painting actions. First make sure Paint is open/focused (NEVER launch a second Paint window if one already exists). Select Pencil/Brush (or Line/shape tools) and zoom/fit the canvas if useful, then emit multiple drag or stroke actions whose points stay INSIDE the white canvas area. Build the picture in layers: large silhouettes/outline first, then colored regions/fills, then facial features and details. A stroke is a smooth freehand path through your points (2-48 points); a drag is a straight line or brush pull. Inspect after each batch and keep drawing until the requested subject is clearly recognizable. NEVER download, fetch, copy, paste, or import any image/reference unless the user explicitly asks you to open/import that image. NEVER refuse as too hard.\n",
    "11. TEXT FIELDS & MULTI-FIELD FORMS (Gmail/email compose, search boxes, editors): clicking a text field often only moves the caret, so the screenshot may look unchanged. The UI tree marks the keyboard-focused control with FOCUSED and adds a FocusedElement line. Once a field is FOCUSED, NEVER click it again to \"make sure\"—immediately use {\"action\":\"type\",...} (or click/Tab to the next field). For forms and emails fill field by field (e.g. Gmail: To recipients -> Subject -> Body), typing into each after focusing it; do not re-click a field that is already focused or filled. If typing appeared not to land, check the FOCUSED line and TASK RECORD instead of repeating the click or retyping the text.\n",
    "12. OPENING APPS: To open an app that the user explicitly asked for and that is NOT already open, emit {\"action\":\"launch\",\"target\":\"<app name>\"} exactly ONCE. NEVER put two launch actions in the same batch, never launch the same app again while its window is still starting (cold apps can take a few seconds), and NEVER open apps via {\"action\":\"shell\"}, PowerShell, Start-Process, or cmd—use launch. If the app is already open, click its window/taskbar button instead of launching. If the user did not ask to open an app, do NOT launch one; a BLOCKED launch in the TASK RECORD means the goal did not request it, so interact with what is on screen instead. If a launch appears not to work, wait/check the taskbar rather than launching repeatedly.\n",
    "13. TASK RECORD: It lists every action actually executed, skipped, or blocked, plus the latest ActiveWindow/FocusedElement observation. Use it as ground truth for what you already did. Never repeat an EXECUTED action without new evidence; never retype text already typed; never claim completion for actions marked SKIPPED or BLOCKED.\n",
    "Allowed action objects:\n",
    "- {\"action\":\"click\",\"x\":500,\"y\":500}\n",
    "- {\"action\":\"double_click\",\"x\":500,\"y\":500}\n",
    "- {\"action\":\"right_click\",\"x\":500,\"y\":500}\n",
    "- {\"action\":\"drag\",\"x1\":200,\"y1\":200,\"x2\":600,\"y2\":400}\n",
    "- {\"action\":\"stroke\",\"points\":[[300,300],[340,280],[380,300],[420,350]]}\n",
    "- {\"action\":\"move\",\"x\":500,\"y\":500}\n",
    "- {\"action\":\"scroll\",\"x\":650,\"y\":600,\"delta\":-3}\n",
    "- {\"action\":\"type\",\"text\":\"hello\"}\n",
    "- {\"action\":\"hotkey\",\"keys\":[\"ctrl\",\"c\"]}\n",
    "- {\"action\":\"launch\",\"target\":\"chrome\",\"args\":\"https://www.youtube.com\"}\n",
    "- {\"action\":\"minimize\"}\n",
    "- {\"action\":\"shell\",\"command\":\"New-Item -ItemType File -Path '$env:USERPROFILE\\\\Desktop\\\\note.txt'\"}\n",
    "- {\"action\":\"annotate\",\"annotations\":[{\"kind\":\"arrow\",\"x1\":200,\"y1\":700,\"x2\":450,\"y2\":450,\"label\":\"Enter here\",\"color\":\"red\"},{\"kind\":\"circle\",\"x\":450,\"y\":450,\"r\":45,\"label\":\"Target\",\"color\":\"gold\"}],\"summary\":\"Attack from bottom-left\"}\n",
    "- {\"action\":\"wait\",\"ms\":1000}\n",
    "- {\"action\":\"done\",\"summary\":\"completed\"}"
);

const DONE_VERIFIER_SYSTEM_PROMPT: &str = concat!(
    "You are a strict completion verifier for a Windows computer-use agent. ",
    "You see the screenshot taken AFTER the agent claimed the goal is complete, plus a TASK RECORD of what the user asked and what actually executed, skipped, or was blocked. ",
    "Decide whether the user's goal is visibly and genuinely complete ON SCREEN right now. ",
    "Be strict: if the user asked to draw/paint something and the canvas is blank or does not show the requested image/subject, it is NOT complete. ",
    "If asked to open, close, or show an app, folder, tab, image, or page, that result must be visible. ",
    "If the claimed summary is not supported by EXECUTED actions in the TASK RECORD (for example it claims text was typed but no type action executed), it is NOT complete. ",
    "If the agent's summary makes an excuse or refuses the task, it is NOT complete. ",
    "If the user did not ask to open an app and the result is only an unrequested app being open, it is NOT complete. ",
    "Reply ONLY valid JSON: {\"complete\":true,\"reason\":\"short reason\"} or {\"complete\":false,\"reason\":\"what is missing\"}."
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delay_uses_capped_exponential_backoff() {
        assert_eq!(retry_delay(0, None), Duration::from_millis(800));
        assert_eq!(retry_delay(1, None), Duration::from_millis(1600));
        assert_eq!(retry_delay(2, None), Duration::from_millis(3200));
        assert_eq!(retry_delay(3, None), Duration::from_millis(6400));
        assert_eq!(retry_delay(4, None), Duration::from_secs(12));
        assert_eq!(retry_delay(u32::MAX, None), Duration::from_secs(12));
    }

    #[test]
    fn retry_delay_respects_retry_after_and_caps_it() {
        assert_eq!(retry_delay(0, Some(0)), Duration::from_millis(0));
        assert_eq!(retry_delay(0, Some(2)), Duration::from_secs(2));
        assert_eq!(retry_delay(2, Some(5)), Duration::from_secs(5));
        assert_eq!(retry_delay(0, Some(30)), Duration::from_secs(12));
        assert_eq!(retry_delay(0, Some(u64::MAX)), Duration::from_secs(12));
    }

    #[test]
    fn parses_done_verification_json() {
        let v =
            parse_verification("{\"complete\":false,\"reason\":\"Paint canvas is still blank\"}")
                .expect("parse verification");
        assert!(!v.complete);
        assert!(v.reason.contains("blank"));

        let v = parse_verification(
            "```json\n{\"complete\":true,\"reason\":\"Paint shows the image\"}\n```",
        )
        .expect("parse fenced verification");
        assert!(v.complete);
    }

    #[test]
    fn parses_scroll_coordinates_and_stroke_paths() {
        let actions = parse_actions(
            r#"{"actions":[{"action":"scroll","x":640,"y":500,"delta":-3},{"action":"stroke","points":[[300,300],[340,280],[400,320]]}]}"#,
        )
        .expect("parse pointer actions");
        assert!(matches!(
            &actions[0],
            AgentAction::Scroll {
                delta: -3,
                x: Some(_),
                y: Some(_)
            }
        ));
        assert!(matches!(&actions[1], AgentAction::Stroke { points } if points.len() == 3));

        // Backward compatibility: servers/clients that still emit the old
        // scroll shape (no x/y) must keep working.
        let legacy = parse_actions(r#"{"action":"scroll","delta":2}"#).expect("legacy scroll");
        assert!(matches!(
            &legacy[0],
            AgentAction::Scroll {
                delta: 2,
                x: None,
                y: None
            }
        ));
    }

    #[test]
    fn drawing_prompt_prefers_native_strokes_over_importing_images() {
        assert!(SYSTEM_PROMPT.contains("stroke"));
        assert!(SYSTEM_PROMPT.contains("NEVER download, fetch, copy, paste, or import any image"));
        assert!(!SYSTEM_PROMPT.contains("Invoke-WebRequest"));
        assert!(!SYSTEM_PROMPT.contains("Special:FilePath"));
    }

    #[test]
    fn prompt_surfaces_focused_field_and_forbids_reclicking_it() {
        let ui_tree = concat!(
            "ActiveWindow: \"Gmail - Compose\"\n",
            "FocusedElement: [Edit \"Subject\" @(731,329) FOCUSED]\n",
            "[Button \"Send\" @(940,720)]"
        );
        let prompt = build_user_prompt("Draft an email", ui_tree, &[], true);
        assert!(prompt.contains("Keyboard focus is currently on:"));
        assert!(prompt.contains("[Edit \"Subject\" @(731,329) FOCUSED]"));
        assert!(prompt.contains("do NOT click it again"));
        assert!(prompt.contains("is expected"));
        assert!(SYSTEM_PROMPT.contains("FocusedElement"));
        assert!(SYSTEM_PROMPT.contains("FOCUSED"));
    }

    #[test]
    fn prompt_warns_about_jittered_repeated_clicks_and_click_type_cycles() {
        let click = |x: f32, y: f32| {
            serde_json::to_string(&AgentAction::Click { x, y }).expect("serialize click")
        };
        let typed = |text: &str| {
            serde_json::to_string(&AgentAction::Type {
                text: text.to_string(),
            })
            .expect("serialize type")
        };

        // Slight coordinate jitter must not bypass the repeated-click warning.
        let clicks = vec![click(731.0, 329.0), click(733.0, 330.0)];
        assert!(recent_repeated_click(&clicks));
        let prompt = build_user_prompt(
            "Draft an email",
            "[Edit \"Subject\" FOCUSED]",
            &clicks,
            false,
        );
        assert!(prompt.contains("clicked the same spot"));
        assert!(prompt.contains("use type to enter its text"));

        // Repeating click->type on the same field with identical text is a stuck cycle.
        let cycle = vec![
            click(731.0, 329.0),
            typed("Hello"),
            click(732.0, 330.0),
            typed("Hello"),
        ];
        assert!(recent_repeated_click_and_type(&cycle));
        let prompt = build_user_prompt("Draft an email", "", &cycle, false);
        assert!(prompt.contains("click/type cycle"));
    }

    #[test]
    fn prompt_warns_against_duplicate_launch_including_exe_alias() {
        let launch = |target: &str| {
            serde_json::to_string(&AgentAction::Launch {
                target: target.to_string(),
                args: None,
            })
            .expect("serialize launch")
        };
        let history = vec![launch("notepad"), launch("notepad.exe")];
        assert!(recent_repeated_launch(&history));
        let prompt = build_user_prompt("Open Notepad", "", &history, false);
        assert!(prompt.contains("already launched this app"));
        assert!(prompt.contains("Do NOT launch it again"));
        assert!(SYSTEM_PROMPT
            .contains("emit {\"action\":\"launch\",\"target\":\"<app name>\"} exactly ONCE"));
        assert!(SYSTEM_PROMPT.contains("NEVER open apps via"));
        assert!(SYSTEM_PROMPT.contains("If the user did not ask to open an app, do NOT launch one"));
        assert!(SYSTEM_PROMPT.contains("TASK RECORD"));
        assert!(!SYSTEM_PROMPT.contains("\"action\":\"shell\",\"command\":\"Start-Process"));
    }

    #[test]
    fn parse_step_extracts_thought_and_validates_actions() {
        let step = parse_step(
            r#"{"thought":"Type hello once into the focused field.","actions":[{"action":"type","text":"hello"}]}"#,
        )
        .expect("parse planned step");
        assert!(step.thought.contains("focused field"));
        assert_eq!(step.actions.len(), 1);
        assert!(matches!(&step.actions[0], AgentAction::Type { text } if text == "hello"));

        // Single action with a top-level thought is also accepted, and `plan`
        // works as an alias for `thought`.
        let single =
            parse_step(r#"{"thought":"Click the field.","action":"click","x":500,"y":500}"#)
                .expect("parse single action with thought");
        assert_eq!(single.thought, "Click the field.");
        assert!(matches!(&single.actions[0], AgentAction::Click { .. }));

        let plan_alias = parse_step(
            r#"{"plan":"Wait for the app window.","actions":[{"action":"wait","ms":500}]}"#,
        )
        .expect("parse plan alias");
        assert_eq!(plan_alias.thought, "Wait for the app window.");

        // The full task record is surfaced as ground truth in the prompt.
        let history = vec![serde_json::to_string(&AgentAction::Type {
            text: "hello".to_string(),
        })
        .unwrap()];
        let prompt = build_user_prompt_with_log(
            "Type hello",
            "",
            &history,
            false,
            "User request: Type hello\n1. EXECUTED type \"hello\" (5 chars)\n",
        );
        assert!(prompt.contains("TASK RECORD (ground truth"));
        assert!(prompt.contains("1. EXECUTED type \"hello\""));
        assert!(prompt.contains("do NOT type the same text or a partial suffix"));
        assert!(SYSTEM_PROMPT.contains("EXACTLY ONCE"));
        assert!(SYSTEM_PROMPT.contains("hellollo"));
    }
}
