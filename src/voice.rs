use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use reqwest::Client;
use serde_json::json;
use std::collections::VecDeque;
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

const CALIBRATION_FRAMES: u32 = 40;
/// Audio kept before VAD triggers so the first syllable of noisy speech isn't clipped.
const PRE_ROLL_MS: usize = 450;
const MAX_UTTERANCE_MS: usize = 8_000;
const SILENCE_MS: usize = 1_000;
const MIN_SPEECH_MS: usize = 450;
/// Minimum peak amplitude in the speech band for a clip to be worth transcribing.
const MIN_PEAK_LEVEL: f32 = 0.025;

/// Direct Form II transposed biquad used to band-limit audio to the speech band.
#[derive(Clone, Copy)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn highpass(fs: f32, fc: f32, q: f32) -> Self {
        Self::from_coeffs(Self::coeffs(fs, fc, q, true))
    }

    fn lowpass(fs: f32, fc: f32, q: f32) -> Self {
        Self::from_coeffs(Self::coeffs(fs, fc, q, false))
    }

    fn from_coeffs((b0, b1, b2, a1, a2): (f32, f32, f32, f32, f32)) -> Self {
        Self {
            b0,
            b1,
            b2,
            a1,
            a2,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn coeffs(fs: f32, fc: f32, q: f32, highpass: bool) -> (f32, f32, f32, f32, f32) {
        let w0 = 2.0 * std::f32::consts::PI * fc / fs;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q);
        let a0 = 1.0 + alpha;
        let (b0, b1, b2) = if highpass {
            (
                (1.0 + cos_w0) / 2.0,
                -(1.0 + cos_w0),
                (1.0 + cos_w0) / 2.0,
            )
        } else {
            (
                (1.0 - cos_w0) / 2.0,
                1.0 - cos_w0,
                (1.0 - cos_w0) / 2.0,
            )
        };
        (
            b0 / a0,
            b1 / a0,
            b2 / a0,
            (-2.0 * cos_w0) / a0,
            (1.0 - alpha) / a0,
        )
    }

    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

struct VadState {
    in_rate: u32,
    channels: usize,
    base_threshold: f32,
    noise_floor: f32,
    calibrated_frames: u32,
    speaking: bool,
    silence_samples_16k: usize,
    speech_samples_16k: usize,
    peak_level: f32,
    onset_frames: u32,
    /// Continuation threshold frozen when an utterance starts, so the noise floor
    /// rising during speech doesn't prematurely end the utterance.
    end_threshold: f32,
    buffer_16k: Vec<i16>,
    preroll_16k: VecDeque<i16>,
    mono_buf: Vec<f32>,
    scratch_16k: Vec<i16>,
    resample_acc: f32,
    hp: Biquad,
    lp: Biquad,
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

impl VadState {
    fn new(
        in_rate: u32,
        channels: usize,
        base_threshold: f32,
        tx: mpsc::UnboundedSender<Vec<u8>>,
    ) -> Self {
        let fs = in_rate.max(8_000) as f32;
        Self {
            in_rate,
            channels: channels.max(1),
            base_threshold,
            noise_floor: base_threshold * 0.5,
            calibrated_frames: 0,
            speaking: false,
            silence_samples_16k: 0,
            speech_samples_16k: 0,
            peak_level: 0.0,
            onset_frames: 0,
            end_threshold: base_threshold * 0.65,
            buffer_16k: Vec::with_capacity(TARGET_SAMPLE_RATE as usize * MAX_UTTERANCE_MS / 1000),
            preroll_16k: VecDeque::with_capacity(
                TARGET_SAMPLE_RATE as usize * PRE_ROLL_MS / 1000 + 1024,
            ),
            mono_buf: Vec::with_capacity(in_rate as usize / 20 + 64),
            scratch_16k: Vec::with_capacity(in_rate as usize / 20 + 64),
            resample_acc: 0.0,
            hp: Biquad::highpass(fs, 180.0, 0.707),
            lp: Biquad::lowpass(fs, 3_600.0, 0.707),
            tx,
        }
    }

    fn start_threshold(&self) -> f32 {
        self.base_threshold.max(self.noise_floor * 1.7 + 0.003)
    }

    fn continue_threshold(&self) -> f32 {
        (self.base_threshold * 0.65).max(self.noise_floor * 1.15 + 0.0015)
    }

    fn reset_utterance(&mut self) {
        self.buffer_16k.clear();
        self.speaking = false;
        self.silence_samples_16k = 0;
        self.speech_samples_16k = 0;
        self.peak_level = 0.0;
        self.onset_frames = 0;
    }

    fn resample_into(in_rate: u32, acc: &mut f32, mono: &[f32], out: &mut Vec<i16>) {
        out.clear();
        if in_rate == TARGET_SAMPLE_RATE {
            out.extend(
                mono.iter()
                    .map(|s| (s.clamp(-1.0, 1.0) * 32767.0) as i16),
            );
            return;
        }

        let step = in_rate as f32 / TARGET_SAMPLE_RATE as f32;
        let mut pos = *acc;
        while (pos as usize) < mono.len() {
            let s = mono[pos as usize];
            out.push((s.clamp(-1.0, 1.0) * 32767.0) as i16);
            pos += step;
        }
        *acc = pos - mono.len() as f32;
    }

    fn push_f32(&mut self, interleaved: &[f32]) {
        if interleaved.is_empty() {
            return;
        }

        let frame_count = interleaved.len() / self.channels;
        if frame_count == 0 {
            return;
        }

        // Downmix to mono and band-limit to the speech band (180 Hz - 3.6 kHz) so
        // rumble, fan/AC hum, bass and high-frequency hiss don't trip the VAD.
        self.mono_buf.clear();
        let mut sum_sq = 0.0f32;
        let mut chunk_peak = 0.0f32;
        for frame in interleaved.chunks_exact(self.channels) {
            let raw = frame.iter().copied().sum::<f32>() / self.channels as f32;
            let filtered = self.lp.process(self.hp.process(raw));
            sum_sq += filtered * filtered;
            chunk_peak = chunk_peak.max(filtered.abs());
            self.mono_buf.push(filtered);
        }
        let rms = (sum_sq / frame_count as f32).sqrt();

        // Initial ambient calibration.
        if self.calibrated_frames < CALIBRATION_FRAMES {
            self.noise_floor = self.noise_floor * 0.82 + rms * 0.18;
            self.calibrated_frames += 1;
        }

        // Track the ambient floor with fast downward / slow upward adaptation.
        // Fast decay recovers right after speech; slow rise keeps steady noise
        // from opening the detector while ignoring brief bursts.
        let adapt_up = if self.speaking { 0.02 } else { 0.025 };
        if self.calibrated_frames >= CALIBRATION_FRAMES {
            if rms < self.noise_floor {
                self.noise_floor += (rms - self.noise_floor) * 0.25;
            } else {
                self.noise_floor += (rms - self.noise_floor) * adapt_up;
            }
        }
        self.noise_floor = self.noise_floor.clamp(0.0005, 0.2);

        // Onset detection while idle: require two consecutive loud frames, or one
        // strong burst, and keep the pre-roll so no syllable is lost.
        if !self.speaking {
            let start = self.start_threshold();
            if rms >= start {
                self.onset_frames += 1;
            } else {
                self.onset_frames = 0;
            }
            let strong = rms >= start * 1.35;
            if self.onset_frames >= 2 || (strong && self.onset_frames >= 1) {
                self.speaking = true;
                self.silence_samples_16k = 0;
                self.speech_samples_16k = 0;
                self.peak_level = 0.0;
                self.end_threshold = self.continue_threshold();
                self.buffer_16k.clear();
                self.buffer_16k.extend(self.preroll_16k.drain(..));
            }
        }

        Self::resample_into(
            self.in_rate,
            &mut self.resample_acc,
            &self.mono_buf,
            &mut self.scratch_16k,
        );
        let added = self.scratch_16k.len();

        if self.speaking {
            if rms >= self.end_threshold {
                self.silence_samples_16k = 0;
                self.speech_samples_16k += added;
                self.peak_level = self.peak_level.max(chunk_peak);
            } else {
                self.silence_samples_16k += added;
            }
            self.buffer_16k.extend_from_slice(&self.scratch_16k);

            let max_samples = TARGET_SAMPLE_RATE as usize * MAX_UTTERANCE_MS / 1000;
            let silence_limit = TARGET_SAMPLE_RATE as usize * SILENCE_MS / 1000;
            let min_speech = TARGET_SAMPLE_RATE as usize * MIN_SPEECH_MS / 1000;

            if self.buffer_16k.len() >= max_samples {
                if self.peak_level >= MIN_PEAK_LEVEL {
                    let wav = encode_wav_16k_mono(&self.buffer_16k);
                    let _ = self.tx.send(wav);
                }
                self.reset_utterance();
            } else if self.silence_samples_16k >= silence_limit {
                if self.speech_samples_16k >= min_speech && self.peak_level >= MIN_PEAK_LEVEL {
                    let wav = encode_wav_16k_mono(&self.buffer_16k);
                    let _ = self.tx.send(wav);
                }
                self.reset_utterance();
            }
        } else {
            self.preroll_16k.extend(self.scratch_16k.iter().copied());
            let preroll_cap = TARGET_SAMPLE_RATE as usize * PRE_ROLL_MS / 1000;
            while self.preroll_16k.len() > preroll_cap {
                self.preroll_16k.pop_front();
            }
        }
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
                "content": "Transcribe the user's spoken Windows desktop command clearly in English. The audio may contain background noise, music, or video sound, and the user may be speaking over it: focus on the direct command addressed to the assistant and transcribe it accurately even if noisy. IMPORTANT: If the audio contains only singing, song lyrics, background music, YouTube/video dialogue, or non-speech noise and no direct command to the assistant, reply ONLY with EMPTY."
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

    let mut resp = {
        let mut req = http.post(api_url).json(&body);
        if !api_key.is_empty() {
            req = req.bearer_auth(api_key);
        }
        req.send().await.context("Audio transcription request failed")?
    };

    for delay_ms in [450u64, 900u64] {
        if resp.status().as_u16() != 503 && resp.status().as_u16() != 429 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        let mut req = http.post(api_url).json(&body);
        if !api_key.is_empty() {
            req = req.bearer_auth(api_key);
        }
        resp = req
            .send()
            .await
            .context("Audio transcription retry request failed")?;
    }

    let status = resp.status();
    if !status.is_success() {
        let err_body = resp.text().await.unwrap_or_default();
        let snippet: String = err_body
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(240)
            .collect();
        bail!("Audio transcription endpoint returned HTTP {status}: {snippet}");
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    const CHUNK: usize = 480; // 10 ms at 48 kHz

    fn make_vad() -> (VadState, mpsc::UnboundedReceiver<Vec<u8>>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (VadState::new(48_000, 1, 0.018, tx), rx)
    }

    fn feed(vad: &mut VadState, samples: &[f32]) {
        for chunk in samples.chunks_exact(CHUNK) {
            vad.push_f32(chunk);
        }
    }

    fn tone(freq: f32, amp: f32, seconds: f32) -> Vec<f32> {
        let n = (48_000.0 * seconds) as usize / CHUNK * CHUNK;
        (0..n)
            .map(|i| {
                amp * (2.0 * std::f32::consts::PI * freq * i as f32 / 48_000.0).sin()
            })
            .collect()
    }

    fn silence(seconds: f32) -> Vec<f32> {
        vec![0.0; (48_000.0 * seconds) as usize / CHUNK * CHUNK]
    }

    #[test]
    fn speech_over_ambient_noise_is_captured_with_preroll() {
        let (mut vad, mut rx) = make_vad();
        // Warm up in a quiet room so the ambient floor calibrates.
        feed(&mut vad, &silence(0.35));
        // A 0.6 s voiced burst should trigger an utterance.
        feed(&mut vad, &tone(900.0, 0.12, 0.6));
        // Trailing silence (> 1 s) closes the utterance.
        feed(&mut vad, &silence(1.2));

        let wav = rx.try_recv().expect("speech should produce a clip");
        let samples_16k = (wav.len() - 44) / 2;
        // 0.6 s speech + 1.0 s trailing silence + leading pre-roll (~0.35 s).
        assert!(
            samples_16k >= 29_000,
            "clip too short ({samples_16k} samples), pre-roll missing?"
        );
    }

    #[test]
    fn low_frequency_hum_does_not_trigger() {
        let (mut vad, mut rx) = make_vad();
        feed(&mut vad, &silence(0.5));
        // 60 Hz hum at a level that would trip a raw-energy VAD.
        feed(&mut vad, &tone(60.0, 0.12, 1.5));
        feed(&mut vad, &silence(1.3));
        assert!(
            rx.try_recv().is_err(),
            "60 Hz hum should be filtered out by the speech-band high-pass"
        );
    }

    #[test]
    fn steady_noise_does_not_lock_detector_open() {
        let (mut vad, mut rx) = make_vad();
        feed(&mut vad, &silence(0.8));
        // Deterministic noise floor: low-level pseudo-random hiss for 2 s.
        let mut state: u32 = 0x1234_5678;
        let noise: Vec<f32> = (0..96_000)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let unit = (state >> 8) as f32 / (1u32 << 24) as f32 - 0.5;
                unit * 0.05
            })
            .collect();
        // Skip the initial settle period.
        feed(&mut vad, &noise[..48_000]);
        while rx.try_recv().is_ok() {}
        // After settling, the floor has adapted: noise alone must not emit 8 s clips.
        feed(&mut vad, &noise[48_000..]);
        feed(&mut vad, &noise[..48_000]);
        feed(&mut vad, &noise[48_000..]);
        feed(&mut vad, &noise[..48_000]);
        feed(&mut vad, &silence(1.2));
        while let Ok(wav) = rx.try_recv() {
            let secs = ((wav.len() - 44) / 2) as f32 / 16_000.0;
            assert!(secs < 4.0, "steady noise produced a long {secs:.1}s clip");
        }
    }
}
