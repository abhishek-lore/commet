use crate::canvas::DrawAnnotation;
use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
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
    Click { x: f32, y: f32 },
    DoubleClick { x: f32, y: f32 },
    RightClick { x: f32, y: f32 },
    Drag { x1: f32, y1: f32, x2: f32, y2: f32 },
    Move { x: f32, y: f32 },
    Scroll { delta: i32 },
    Type { text: String },
    Hotkey { keys: Vec<String> },
    Launch { target: String, #[serde(default)] args: Option<String> },
    Shell { command: String },
    Minimize,
    Wait { ms: u64 },
    Annotate { annotations: Vec<DrawAnnotation>, summary: String },
    Done { summary: String },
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

pub fn parse_actions(raw: &str) -> Result<Vec<AgentAction>> {
    let trimmed = raw
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();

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
    while repaired.ends_with("}}") && !repaired.contains("\"actions\"") && !repaired.contains("\"annotations\"") {
        repaired.pop();
    }

    let parsed: ActionResponse = serde_json::from_str(&repaired)
        .with_context(|| format!("Failed to parse AgentAction(s) from: {trimmed}"))?;

    let mut list = match parsed {
        ActionResponse::Batch { actions } => actions,
        ActionResponse::Single(a) => vec![a],
    };
    if list.is_empty() {
        bail!("Model returned an empty actions list");
    }
    list.truncate(5);
    Ok(list)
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
    ) -> Result<Vec<AgentAction>> {
        match self {
            Self::Http(c) => {
                c.next_actions(goal, jpeg_bytes, ui_tree, history, screen_unchanged)
                    .await
            }
            Self::WebSocket(c) => {
                c.next_actions(goal, jpeg_bytes, ui_tree, history, screen_unchanged)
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
        summary: &str,
    ) -> Result<Option<DoneVerification>> {
        match self {
            Self::Http(c) => Ok(Some(
                c.verify_done(goal, jpeg_bytes, history, summary).await?,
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

    pub async fn next_actions(
        &self,
        goal: &str,
        jpeg_bytes: &[u8],
        ui_tree: &str,
        history: &[String],
        screen_unchanged: bool,
    ) -> Result<Vec<AgentAction>> {
        let b64 = BASE64.encode(jpeg_bytes);
        let data_url = format!("data:image/jpeg;base64,{b64}");
        let prompt_text = build_user_prompt(goal, ui_tree, history, screen_unchanged);

        let mut body = json!({
            "model": self.model,
            "temperature": 0.0,
            "max_tokens": 512,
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
            body["reasoning_effort"] = json!("none");
        }

        const MAX_ATTEMPTS: usize = 3;
        let mut last_err: Option<anyhow::Error> = None;

        for attempt in 0..MAX_ATTEMPTS {
            let mut req = self.http.post(&self.api_url).json(&body);
            if !self.api_key.is_empty() {
                req = req.bearer_auth(&self.api_key);
            }

            let resp = match req.send().await {
                Ok(r) => r,
                Err(err) if err.is_timeout() => {
                    return Err(anyhow::Error::new(err).context("Vision API request timed out"));
                }
                Err(err) => {
                    last_err = Some(anyhow::Error::new(err).context("Vision API request failed"));
                    if attempt + 1 < MAX_ATTEMPTS {
                        tokio::time::sleep(Duration::from_millis(350 * (1u64 << attempt))).await;
                        continue;
                    }
                    break;
                }
            };

            let status = resp.status();
            if status.as_u16() == 429 || status.is_server_error() {
                last_err = Some(anyhow!("Vision API returned transient HTTP status {status}"));
                if attempt + 1 < MAX_ATTEMPTS {
                    tokio::time::sleep(Duration::from_millis(350 * (1u64 << attempt))).await;
                    continue;
                }
                break;
            }

            let resp = resp
                .error_for_status()
                .context("Vision API returned HTTP error")?;
            let payload: serde_json::Value = match resp.json().await {
                Ok(p) => p,
                Err(err) => {
                    last_err =
                        Some(anyhow::Error::new(err).context("Invalid JSON from Vision API"));
                    if attempt + 1 < MAX_ATTEMPTS {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                    break;
                }
            };
            let content = payload["choices"][0]["message"]["content"]
                .as_str()
                .context("Missing choices[0].message.content in response")?;
            match parse_actions(content) {
                Ok(actions) => return Ok(actions),
                Err(err) => {
                    last_err = Some(err);
                    if attempt + 1 < MAX_ATTEMPTS {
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
        summary: &str,
    ) -> Result<DoneVerification> {
        let b64 = BASE64.encode(jpeg_bytes);
        let data_url = format!("data:image/jpeg;base64,{b64}");
        let recent = format_recent(history);
        let prompt_text = format!(
            "Goal: {goal}\nAgent's claimed completion summary: {summary}\nRecent actions: {recent}\n\nInspect the attached screenshot (taken AFTER the claimed completion) and decide whether the user's goal is visibly, genuinely complete. Reply ONLY JSON: {{\"complete\":true,\"reason\":\"short reason\"}}"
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

        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..2 {
            let mut req = self.http.post(&self.api_url).json(&body);
            if !self.api_key.is_empty() {
                req = req.bearer_auth(&self.api_key);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(err) if err.is_timeout() => {
                    return Err(
                        anyhow::Error::new(err).context("Done verification request timed out")
                    );
                }
                Err(err) => {
                    last_err = Some(
                        anyhow::Error::new(err).context("Done verification request failed"),
                    );
                    if attempt + 1 < 2 {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        continue;
                    }
                    break;
                }
            };
            let status = resp.status();
            if status.as_u16() == 429 || status.is_server_error() {
                last_err = Some(anyhow!(
                    "Done verification returned transient HTTP status {status}"
                ));
                if attempt + 1 < 2 {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    continue;
                }
                break;
            }
            let resp = resp
                .error_for_status()
                .context("Done verification returned HTTP error")?;
            let payload: serde_json::Value = match resp.json().await {
                Ok(p) => p,
                Err(err) => {
                    last_err = Some(
                        anyhow::Error::new(err).context("Invalid JSON from done verification"),
                    );
                    continue;
                }
            };
            let content = payload["choices"][0]["message"]["content"]
                .as_str()
                .context("Missing choices[0].message.content in verification response")?;
            match parse_verification(content) {
                Ok(v) => return Ok(v),
                Err(err) => {
                    last_err = Some(err);
                    if attempt + 1 < 2 {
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

    async fn read_response(
        stream: &mut WsStream,
        is_gemini_live: bool,
    ) -> Result<Vec<AgentAction>> {
        let mut live_text = String::new();
        loop {
            let frame = match stream.next().await {
                Some(frame) => frame.context("WebSocket receive error")?,
                None => bail!("WebSocket stream ended unexpectedly"),
            };
            match frame {
                Message::Text(txt) => {
                    if !is_gemini_live {
                        return parse_actions(&txt);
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
                        return parse_actions(&live_text);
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
    ) -> Result<Vec<AgentAction>> {
        let b64 = BASE64.encode(jpeg_bytes);
        let prompt_text = build_user_prompt(goal, ui_tree, history, screen_unchanged);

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
            let send_res = tokio::time::timeout(
                SEND_TIMEOUT,
                guard.send(Message::Text(msg.clone().into())),
            )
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
                    *guard =
                        Self::dial(&self.ws_url, &self.api_key, &self.model, self.is_gemini_live)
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
                *guard =
                    Self::dial(&self.ws_url, &self.api_key, &self.model, self.is_gemini_live)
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
        match tokio::time::timeout(Duration::from_secs(5), guard.send(Message::Text(msg.into())))
            .await
        {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => bail!("WebSocket stream frame send failed: {err}"),
            Err(_) => bail!("WebSocket stream frame send timed out"),
        }
    }
}

fn build_user_prompt(
    goal: &str,
    ui_tree: &str,
    history: &[String],
    screen_unchanged: bool,
) -> String {
    let recent = format_recent(history);
    let repeat_hint = if history.len() >= 2 && history[history.len() - 1] == history[history.len() - 2]
    {
        "\nWARNING: You repeated the exact same action twice with no progress. Pick a DIFFERENT approach (e.g. Ctrl+L to focus the address bar, click an exact UI element, or use launch)."
    } else {
        ""
    };
    let unchanged_hint = if screen_unchanged {
        "\nWARNING: The screenshot is unchanged since the previous step, so your last action had no visible effect. Click/focus the correct element first (especially focusing inputs before typing) or choose a different approach."
    } else {
        ""
    };
    let uia_section = if ui_tree.is_empty() {
        String::new()
    } else {
        format!("\nVisible UI elements (exact normalized [x,y]):\n{ui_tree}")
    };
    format!("Goal: {goal}\nRecent actions: {recent}{uia_section}{repeat_hint}{unchanged_hint}")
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
    "You receive a downscaled screenshot AND a list of visible Windows UI Automation elements with exact [0..1000] coordinates. ",
    "Return ONLY valid JSON: either a single action object OR {\"actions\":[...]} (up to 4 steps).\n",
    "Rules:\n",
    "1. YOU CAN SEE AND CONTROL THE ENTIRE SCREEN: You can move, click, double_click, right_click, drag, and scroll ANYWHERE on screen (`x` and `y` in `[0..1000]`). Use exact `@(x,y)` UIA coordinates or visual positions freely across any app, window, desktop, or taskbar. NEVER use Win+D, Win+R, Win+E, or Ctrl+Shift+Esc.\n",
    "2. NEVER use \"shell\" to search for, open, or play files/songs/folders, and prefer clicking the window's 'X' button or pressing Alt+F4 to close apps rather than guessing process names in \"shell\" (exception: creating/opening a generated image or document in Paint or another requested app).\n",
    "3. To minimize the current window, ALWAYS use {\"action\":\"minimize\"}—NEVER click 'X' or press Alt+F4 when asked to minimize!\n",
    "4. In Chrome/browsers, use Ctrl+T for a new tab, Ctrl+W to close a tab, and Ctrl+L to focus the address bar. ONLY use {\"action\":\"launch\",...} if the app/folder is NOT already open on screen.\n",
    "5. Use {\"action\":\"drag\",\"x1\":...,\"y1\":...,\"x2\":...,\"y2\":...} to draw in Paint, select text, move sliders, or drag items.\n",
    "6. SHOW vs DO: If the user asks a strategy, location, or 'show me' question (e.g. 'where should I attack in Clash of Clans' or 'show me where the button is'), do NOT click—return {\"action\":\"annotate\",\"annotations\":[...],\"summary\":\"...\"} to draw arrows, circles, rects, or text callouts directly on screen!\n",
    "7. STRICT SCOPE: Execute ONLY what the user explicitly asked for. NEVER play media, open files inside a folder, send messages, or take unrequested extra steps. When asked to open a folder (like Music), return \"done\" as soon as the folder is open.\n",
    "8. NEVER type unless the target window/input was just clicked or is clearly focused. Return \"done\" ONLY when the user's goal is visibly complete on screen. NEVER return \"done\" with an excuse, refusal, or claim that a task is impossible/beyond capability—a rejected done wastes a step and the task will be retried.\n",
    "9. NEVER REFUSE OR GIVE UP: You control the whole PC with mouse, keyboard, PowerShell (\"shell\"), downloads, and apps. If a task seems hard (drawing a picture, writing a long document, generating an image), break it into concrete actions and DO it. Do not explain limitations—act.\n",
    "10. DRAWING / PAINTING (e.g. \"draw the Mona Lisa in MS Paint\"): You CAN accomplish this. First make sure MS Paint is open, then use ONE {\"action\":\"shell\",\"command\":\"...\"} action to save an image to a file and open it in MS Paint. Working example for the Mona Lisa: Invoke-WebRequest -UseBasicParsing -Uri \"https://commons.wikimedia.org/wiki/Special:FilePath/Mona_Lisa,_by_Leonardo_da_Vinci,_from_C2RMF_retouched.jpg?width=800\" -OutFile \"$env:TEMP\\commet_mona_lisa.jpg\" -UserAgent \"Commet/0.1\"; Start-Process mspaint -ArgumentList \"$env:TEMP\\commet_mona_lisa.jpg\". For other pictures, either draw with click/drag/tools in Paint or generate/obtain a bitmap and open it in Paint. Then verify the picture is actually visible on the Paint canvas before returning done. NEVER claim drawing is beyond capability.\n",
    "Allowed action objects:\n",
    "- {\"action\":\"click\",\"x\":500,\"y\":500}\n",
    "- {\"action\":\"double_click\",\"x\":500,\"y\":500}\n",
    "- {\"action\":\"right_click\",\"x\":500,\"y\":500}\n",
    "- {\"action\":\"drag\",\"x1\":200,\"y1\":200,\"x2\":600,\"y2\":400}\n",
    "- {\"action\":\"move\",\"x\":500,\"y\":500}\n",
    "- {\"action\":\"scroll\",\"delta\":-3}\n",
    "- {\"action\":\"type\",\"text\":\"hello\"}\n",
    "- {\"action\":\"hotkey\",\"keys\":[\"ctrl\",\"c\"]}\n",
    "- {\"action\":\"launch\",\"target\":\"chrome\",\"args\":\"https://www.youtube.com\"}\n",
    "- {\"action\":\"minimize\"}\n",
    "- {\"action\":\"shell\",\"command\":\"Start-Process ...\"}\n",
    "- {\"action\":\"annotate\",\"annotations\":[{\"kind\":\"arrow\",\"x1\":200,\"y1\":700,\"x2\":450,\"y2\":450,\"label\":\"Enter here\",\"color\":\"red\"},{\"kind\":\"circle\",\"x\":450,\"y\":450,\"r\":45,\"label\":\"Target\",\"color\":\"gold\"}],\"summary\":\"Attack from bottom-left\"}\n",
    "- {\"action\":\"wait\",\"ms\":1000}\n",
    "- {\"action\":\"done\",\"summary\":\"completed\"}"
);

const DONE_VERIFIER_SYSTEM_PROMPT: &str = concat!(
    "You are a strict completion verifier for a Windows computer-use agent. ",
    "You see the screenshot taken AFTER the agent claimed the goal is complete. ",
    "Decide whether the user's goal is visibly and genuinely complete ON SCREEN right now. ",
    "Be strict: if the user asked to draw/paint something and the canvas is blank or does not show the requested image/subject, it is NOT complete. ",
    "If asked to open, close, or show an app, folder, tab, image, or page, that result must be visible. ",
    "If the agent's summary makes an excuse or refuses the task, it is NOT complete. ",
    "Reply ONLY valid JSON: {\"complete\":true,\"reason\":\"short reason\"} or {\"complete\":false,\"reason\":\"what is missing\"}."
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_done_verification_json() {
        let v = parse_verification("{\"complete\":false,\"reason\":\"Paint canvas is still blank\"}")
            .expect("parse verification");
        assert!(!v.complete);
        assert!(v.reason.contains("blank"));

        let v = parse_verification("```json\n{\"complete\":true,\"reason\":\"Paint shows the image\"}\n```")
            .expect("parse fenced verification");
        assert!(v.complete);
    }
}
