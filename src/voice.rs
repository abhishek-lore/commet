use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use reqwest::Client;
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{info, warn};

const TARGET_SAMPLE_RATE: u32 = 16_000;

/// Captures microphone audio via WASAPI (`cpal`), applies adaptive-threshold VAD
/// to ignore ambient background noise, and emits complete 16kHz mono WAV utterances
/// purely in memory (zero disk writes).
pub fn spawn_vad_listener(
    energy_threshold: f32,
) -> Result<mpsc::UnboundedReceiver<Vec<u8>>> {
    let (tx, rx) = mpsc::unbounded_channel();

    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .context("No default microphone input device found")?;
    let supported = device
        .default_input_config()
        .context("Failed to query default microphone config")?;

    let sample_rate = supported.sample_rate().0;
    let channels = supported.channels() as usize;
    let sample_format = supported.sample_format();
    let config: StreamConfig = supported.into();

    info!(
        "Microphone ready: {} ({} Hz, {} ch)",
        device.name().unwrap_or_else(|_| "Default".into()),
        sample_rate,
        channels
    );

    let vad = Arc::new(Mutex::new(VadState::new(
        sample_rate,
        channels,
        energy_threshold,
        tx,
    )));

    std::thread::spawn(move || {
        let err_fn = |err| warn!("Audio input stream error: {err}");
        let stream = match sample_format {
            SampleFormat::F32 => {
                let vad = Arc::clone(&vad);
                device.build_input_stream(
                    &config,
                    move |data: &[f32], _| {
                        if let Ok(mut s) = vad.lock() {
                            s.push_f32(data);
                        }
                    },
                    err_fn,
                    None,
                )
            }
            SampleFormat::I16 => {
                let vad = Arc::clone(&vad);
                device.build_input_stream(
                    &config,
                    move |data: &[i16], _| {
                        let f: Vec<f32> = data.iter().map(|&v| v as f32 / 32768.0).collect();
                        if let Ok(mut s) = vad.lock() {
                            s.push_f32(&f);
                        }
                    },
                    err_fn,
                    None,
                )
            }
            _ => {
                warn!("Unsupported microphone sample format: {sample_format:?}");
                return;
            }
        };

        match stream {
            Ok(s) => {
                if let Err(e) = s.play() {
                    warn!("Failed to start microphone stream: {e}");
                    return;
                }
                // Keep the stream alive on this dedicated audio thread.
                loop {
                    std::thread::sleep(Duration::from_secs(60));
                }
            }
            Err(e) => warn!("Failed to open microphone stream: {e}"),
        }
    });

    Ok(rx)
}

struct VadState {
    in_rate: u32,
    channels: usize,
    base_threshold: f32,
    noise_floor: f32,
    calibrated_frames: u32,
    speaking: bool,
    silence_frames: u32,
    speech_frames: u32,
    buffer_16k: Vec<i16>,
    resample_acc: f32,
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

impl VadState {
    fn new(
        in_rate: u32,
        channels: usize,
        base_threshold: f32,
        tx: mpsc::UnboundedSender<Vec<u8>>,
    ) -> Self {
        Self {
            in_rate,
            channels: channels.max(1),
            base_threshold,
            noise_floor: base_threshold * 0.5,
            calibrated_frames: 0,
            speaking: false,
            silence_frames: 0,
            speech_frames: 0,
            buffer_16k: Vec::with_capacity(TARGET_SAMPLE_RATE as usize * 5),
            resample_acc: 0.0,
            tx,
        }
    }

    fn push_f32(&mut self, interleaved: &[f32]) {
        if interleaved.is_empty() {
            return;
        }

        // Downmix to mono & compute RMS energy for this callback chunk.
        let frame_count = interleaved.len() / self.channels;
        if frame_count == 0 {
            return;
        }

        let mut mono = Vec::with_capacity(frame_count);
        let mut sum_sq = 0.0f32;
        for frame in interleaved.chunks_exact(self.channels) {
            let sum: f32 = frame.iter().copied().sum();
            let sample = sum / self.channels as f32;
            sum_sq += sample * sample;
            mono.push(sample);
        }
        let rms = (sum_sq / frame_count as f32).sqrt();

        // Adaptive noise-floor calibration during initial ~25 callbacks
        if self.calibrated_frames < 25 {
            self.noise_floor = (self.noise_floor * 0.85) + (rms * 0.15);
            self.calibrated_frames += 1;
        }

        let active_threshold = self.base_threshold.max(self.noise_floor * 2.8);

        if rms >= active_threshold {
            self.speaking = true;
            self.silence_frames = 0;
            self.speech_frames += 1;
            self.append_resampled(&mono);
        } else if self.speaking {
            self.silence_frames += 1;
            self.append_resampled(&mono);
            // ~600ms hangover depending on callback size; ~20-35 callbacks
            if self.silence_frames >= 40 {
                if self.speech_frames >= 10 && self.buffer_16k.len() >= (TARGET_SAMPLE_RATE as usize / 2) {
                    let wav = encode_wav_16k_mono(&self.buffer_16k);
                    let _ = self.tx.send(wav);
                }
                self.buffer_16k.clear();
                self.speaking = false;
                self.silence_frames = 0;
                self.speech_frames = 0;
            }
        } else {
            // Slowly adapt noise floor when idle
            self.noise_floor = (self.noise_floor * 0.98) + (rms * 0.02);
        }
    }

    fn append_resampled(&mut self, mono: &[f32]) {
        if self.in_rate == TARGET_SAMPLE_RATE {
            for &s in mono {
                self.buffer_16k
                    .push((s.clamp(-1.0, 1.0) * 32767.0) as i16);
            }
            return;
        }

        let step = self.in_rate as f32 / TARGET_SAMPLE_RATE as f32;
        let mut pos = self.resample_acc;
        while (pos as usize) < mono.len() {
            let s = mono[pos as usize];
            self.buffer_16k
                .push((s.clamp(-1.0, 1.0) * 32767.0) as i16);
            pos += step;
        }
        self.resample_acc = pos - mono.len() as f32;
    }
}

fn encode_wav_16k_mono(samples: &[i16]) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36 + data_bytes;
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // Linear PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // Mono
    out.extend_from_slice(&TARGET_SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&(TARGET_SAMPLE_RATE * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes()); // Block align
    out.extend_from_slice(&16u16.to_le_bytes()); // Bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Transcribes an in-memory WAV utterance using an OpenAI-compatible Chat Completions
/// audio-input endpoint (e.g., Gemini `gemini-3.5-flash-lite` or local multimodal Ollama).
pub async fn transcribe_wav(
    http: &Client,
    api_url: &str,
    api_key: &str,
    model: &str,
    wav_bytes: &[u8],
) -> Result<String> {
    let b64 = BASE64.encode(wav_bytes);
    let body = json!({
        "model": model,
        "temperature": 0.0,
        "max_tokens": 120,
        "messages": [
            {
                "role": "system",
                "content": "Transcribe the user's spoken Windows desktop command clearly and concisely. Fix obvious speech stutters. If it is background chatter, noise, or an incomplete fragment with no clear command, reply with EMPTY."
            },
            {
                "role": "user",
                "content": [
                    {
                        "type": "input_audio",
                        "input_audio": { "data": b64, "format": "wav" }
                    }
                ]
            }
        ]
    });

    let mut req = http.post(api_url).json(&body);
    if !api_key.is_empty() {
        req = req.bearer_auth(api_key);
    }

    let resp = req
        .send()
        .await
        .context("Audio transcription request failed")?
        .error_for_status()
        .context("Audio transcription endpoint returned HTTP error")?;

    let payload: serde_json::Value = resp.json().await.context("Invalid JSON from transcription")?;
    let text = payload["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or("")
        .trim()
        .to_string();

    if text.eq_ignore_ascii_case("EMPTY") || text.is_empty() {
        bail!("No actionable speech detected");
    }
    Ok(text)
}
