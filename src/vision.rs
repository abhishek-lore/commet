use anyhow::{bail, Context, Result};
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

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum AgentAction {
    Click { x: f32, y: f32 },
    DoubleClick { x: f32, y: f32 },
    RightClick { x: f32, y: f32 },
    Move { x: f32, y: f32 },
    Scroll { delta: i32 },
    Type { text: String },
    Hotkey { keys: Vec<String> },
    Launch { target: String, #[serde(default)] args: Option<String> },
    Wait { ms: u64 },
    Done { summary: String },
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

    // Strip a stray extra trailing '}' if the model double-closed a JSON object.
    while repaired.ends_with("}}") && !repaired.contains("\"actions\"") {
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
    ) -> Result<Vec<AgentAction>> {
        match self {
            Self::Http(c) => c.next_actions(goal, jpeg_bytes, ui_tree, history).await,
            Self::WebSocket(c) => c.next_actions(goal, jpeg_bytes, ui_tree, history).await,
        }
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
    ) -> Result<Vec<AgentAction>> {
        let b64 = BASE64.encode(jpeg_bytes);
        let data_url = format!("data:image/jpeg;base64,{b64}");
        let prompt_text = build_user_prompt(goal, ui_tree, history);

        let body = json!({
            "model": self.model,
            "temperature": 0.0,
            "max_tokens": 220,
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

        let mut req = self.http.post(&self.api_url).json(&body);
        if !self.api_key.is_empty() {
            req = req.bearer_auth(&self.api_key);
        }

        let resp = req
            .send()
            .await
            .context("Vision API request failed")?
            .error_for_status()
            .context("Vision API returned HTTP error")?;

        let payload: serde_json::Value = resp.json().await.context("Invalid JSON from Vision API")?;
        let content = payload["choices"][0]["message"]["content"]
            .as_str()
            .context("Missing choices[0].message.content in response")?;

        parse_actions(content)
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
        let (mut stream, _) = connect_async(req)
            .await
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
            stream
                .send(Message::Text(setup.into()))
                .await
                .context("Failed to send Gemini Live setup")?;
        }

        Ok(stream)
    }

    pub async fn next_actions(
        &self,
        goal: &str,
        jpeg_bytes: &[u8],
        ui_tree: &str,
        history: &[String],
    ) -> Result<Vec<AgentAction>> {
        let b64 = BASE64.encode(jpeg_bytes);
        let prompt_text = build_user_prompt(goal, ui_tree, history);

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
                "image_jpeg_base64": b64,
            })
            .to_string()
        };

        let mut guard = self.stream.lock().await;
        if let Err(err) = guard.send(Message::Text(msg.clone().into())).await {
            *guard = Self::dial(&self.ws_url, &self.api_key, &self.model, self.is_gemini_live)
                .await
                .with_context(|| format!("WebSocket reconnect failed after send error: {err}"))?;
            guard
                .send(Message::Text(msg.into()))
                .await
                .context("WebSocket send failed after reconnect")?;
        }

        let mut live_text = String::new();
        while let Some(frame) = guard.next().await {
            let frame = frame.context("WebSocket receive error")?;
            match frame {
                Message::Text(txt) => {
                    if !self.is_gemini_live {
                        return parse_actions(&txt);
                    }
                    let val: serde_json::Value =
                        serde_json::from_str(&txt).context("Invalid Gemini Live JSON")?;
                    if let Some(parts) = val["serverContent"]["modelTurn"]["parts"].as_array() {
                        for p in parts {
                            if let Some(t) = p["text"].as_str() {
                                live_text.push_str(t);
                            }
                        }
                    }
                    if val["serverContent"]["turnComplete"].as_bool() == Some(true)
                        && !live_text.trim().is_empty()
                    {
                        return parse_actions(&live_text);
                    }
                }
                Message::Close(_) => bail!("WebSocket server closed the connection"),
                _ => continue,
            }
        }

        bail!("WebSocket stream ended unexpectedly")
    }
}

fn build_user_prompt(goal: &str, ui_tree: &str, history: &[String]) -> String {
    let recent = format_recent(history);
    let repeat_hint = if history.len() >= 2 && history[history.len() - 1] == history[history.len() - 2]
    {
        "\nWARNING: You repeated the exact same action twice with no progress. Pick a DIFFERENT approach (e.g. Win+R with URL, Ctrl+L, or click an exact UI element)."
    } else {
        ""
    };
    let uia_section = if ui_tree.is_empty() {
        String::new()
    } else {
        format!("\nVisible UI elements (exact normalized [x,y]):\n{ui_tree}")
    };
    format!("Goal: {goal}\nRecent actions: {recent}{uia_section}{repeat_hint}")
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
    "You are a fast, cursor-first Windows Computer-Use Agent (CUA). ",
    "You receive a downscaled screenshot AND a list of visible Windows UI Automation elements with exact [0..1000] coordinates. ",
    "Return ONLY valid JSON: either a single action object OR {\"actions\":[...]} (up to 4 steps).\n",
    "Rules:\n",
    "1. ALWAYS use the mouse cursor (click / double_click) on visible UI elements (Minimize '-', taskbar Chrome icon, browser address bar, search boxes, video thumbnails). NEVER use Win+D or Win+R.\n",
    "2. ONLY use {\"action\":\"launch\",...} if the app is NOT already open on screen. If Chrome is already open, click the address bar (or press Ctrl+L) and type the URL instead—do NOT call launch again and open extra tabs.\n",
    "3. Prefer exact @(x,y) coordinates from the Visible UI elements list when clicking buttons, taskbar items, links, or search bars.\n",
    "4. To open YouTube or search: click Chrome on the taskbar (or desktop), click the address bar or YouTube search box, then type the URL/query + \\n. Once results appear, click the first video thumbnail/title.\n",
    "5. Only return \"done\" when the goal is visibly complete on screen. Never repeat an ineffective action.\n",
    "Allowed action objects:\n",
    "- {\"action\":\"click\",\"x\":500,\"y\":500}\n",
    "- {\"action\":\"double_click\",\"x\":500,\"y\":500}\n",
    "- {\"action\":\"right_click\",\"x\":500,\"y\":500}\n",
    "- {\"action\":\"move\",\"x\":500,\"y\":500}\n",
    "- {\"action\":\"scroll\",\"delta\":-3}\n",
    "- {\"action\":\"type\",\"text\":\"hello\"}\n",
    "- {\"action\":\"hotkey\",\"keys\":[\"ctrl\",\"c\"]}\n",
    "- {\"action\":\"launch\",\"target\":\"chrome\",\"args\":\"https://www.youtube.com\"}\n",
    "- {\"action\":\"wait\",\"ms\":1000}\n",
    "- {\"action\":\"done\",\"summary\":\"completed\"}"
);
