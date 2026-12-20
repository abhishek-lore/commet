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
    Wait { ms: u64 },
    Done { summary: String },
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

    pub async fn next_action(
        &self,
        goal: &str,
        jpeg_bytes: &[u8],
        history: &[String],
    ) -> Result<AgentAction> {
        match self {
            Self::Http(c) => c.next_action(goal, jpeg_bytes, history).await,
            Self::WebSocket(c) => c.next_action(goal, jpeg_bytes, history).await,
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

    pub async fn next_action(
        &self,
        goal: &str,
        jpeg_bytes: &[u8],
        history: &[String],
    ) -> Result<AgentAction> {
        let b64 = BASE64.encode(jpeg_bytes);
        let data_url = format!("data:image/jpeg;base64,{b64}");
        let recent = format_recent(history);

        let repeat_hint = if history.len() >= 2
            && history[history.len() - 1] == history[history.len() - 2]
        {
            "\nWARNING: You repeated the exact same action twice with no progress. Pick a DIFFERENT approach (e.g. Win+R with URL, or Ctrl+L to focus browser address bar)."
        } else {
            ""
        };

        let body = json!({
            "model": self.model,
            "temperature": 0.0,
            "max_tokens": 120,
            "response_format": { "type": "json_object" },
            "messages": [
                { "role": "system", "content": SYSTEM_PROMPT },
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "text",
                            "text": format!("Goal: {goal}\nRecent actions: {recent}{repeat_hint}")
                        },
                        {
                            "type": "image_url",
                            "image_url": { "url": data_url }
                        }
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

        let action: AgentAction = serde_json::from_str(content.trim())
            .with_context(|| format!("Failed to parse AgentAction from: {content}"))?;

        Ok(action)
    }
}

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub struct WsVisionClient {
    ws_url: String,
    api_key: String,
    model: String,
    stream: Mutex<WsStream>,
}

impl WsVisionClient {
    pub async fn connect(ws_url: String, api_key: String, model: String) -> Result<Self> {
        let stream = Self::dial(&ws_url, &api_key).await?;
        Ok(Self {
            ws_url,
            api_key,
            model,
            stream: Mutex::new(stream),
        })
    }

    async fn dial(ws_url: &str, api_key: &str) -> Result<WsStream> {
        let mut req = ws_url
            .into_client_request()
            .context("Invalid WebSocket URL")?;
        if !api_key.is_empty() {
            let val = HeaderValue::from_str(&format!("Bearer {api_key}"))
                .context("Invalid API key header")?;
            req.headers_mut().insert("Authorization", val);
        }
        let (stream, _) = connect_async(req)
            .await
            .context("Failed to connect to WebSocket vision server")?;
        Ok(stream)
    }

    pub async fn next_action(
        &self,
        goal: &str,
        jpeg_bytes: &[u8],
        history: &[String],
    ) -> Result<AgentAction> {
        let b64 = BASE64.encode(jpeg_bytes);
        let msg = json!({
            "type": "vision_step",
            "model": self.model,
            "goal": goal,
            "recent": format_recent(history),
            "image_jpeg_base64": b64,
        })
        .to_string();

        let mut guard = self.stream.lock().await;
        if let Err(err) = guard.send(Message::Text(msg.clone().into())).await {
            // Reconnect once if the persistent socket dropped.
            *guard = Self::dial(&self.ws_url, &self.api_key)
                .await
                .with_context(|| format!("WebSocket reconnect failed after send error: {err}"))?;
            guard
                .send(Message::Text(msg.into()))
                .await
                .context("WebSocket send failed after reconnect")?;
        }

        while let Some(frame) = guard.next().await {
            let frame = frame.context("WebSocket receive error")?;
            match frame {
                Message::Text(txt) => {
                    let action: AgentAction = serde_json::from_str(txt.trim())
                        .with_context(|| format!("Invalid AgentAction JSON from WS: {txt}"))?;
                    return Ok(action);
                }
                Message::Close(_) => bail!("WebSocket server closed the connection"),
                _ => continue,
            }
        }

        bail!("WebSocket stream ended unexpectedly")
    }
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
    "You are a fast Windows desktop automation agent. ",
    "Inspect the current screenshot carefully before acting, and return ONLY a single JSON object ",
    "representing the next action. Coordinates x and y are normalized in [0, 1000] ",
    "where (0,0) is top-left and (1000,1000) is bottom-right.\n",
    "Rules:\n",
    "1. Do NOT type text until the target window/dialog/input is visibly open and focused.\n",
    "2. To open a website or search fast: if Chrome is NOT open, press Win+R ({\"action\":\"hotkey\",\"keys\":[\"win\",\"r\"]}), then type \"chrome https://www.youtube.com/results?search_query=your+query\\n\".\n",
    "3. If a browser IS already open, press Ctrl+L ({\"action\":\"hotkey\",\"keys\":[\"ctrl\",\"l\"]}) to focus the address bar, or press \"/\" on YouTube to focus YouTube's search bar, then type the query + \\n.\n",
    "4. To play a song/video on YouTube: once search results are visible on screen, click directly on the center of the first video thumbnail or title. Do NOT return \"done\" until the video/song is actually open and playing.\n",
    "5. If a page is still loading, return {\"action\":\"wait\",\"ms\":1000}. NEVER repeat the exact same click if it had no effect.\n",
    "Allowed JSON formats:\n",
    "- {\"action\":\"click\",\"x\":500,\"y\":500}\n",
    "- {\"action\":\"double_click\",\"x\":500,\"y\":500}\n",
    "- {\"action\":\"right_click\",\"x\":500,\"y\":500}\n",
    "- {\"action\":\"move\",\"x\":500,\"y\":500}\n",
    "- {\"action\":\"scroll\",\"delta\":-3}\n",
    "- {\"action\":\"type\",\"text\":\"hello\"}\n",
    "- {\"action\":\"hotkey\",\"keys\":[\"ctrl\",\"c\"]}\n",
    "- {\"action\":\"wait\",\"ms\":1000}\n",
    "- {\"action\":\"done\",\"summary\":\"completed\"}"
);
