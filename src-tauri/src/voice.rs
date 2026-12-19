//! Continuous voice session: microphone → AssemblyAI Streaming v3 → finished turns become commands.
//!
//! The session stays open until it is stopped; muting stops sending audio (nothing is heard or
//! billed while muted). Far-field voices (TV, other people) are filtered with `voice_focus`.

use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};
use tokio_util::sync::CancellationToken;

const SAMPLE_RATE: u32 = 16_000;
/// 50 ms of 16 kHz mono PCM16.
const CHUNK_SAMPLES: usize = 800;

pub trait VoiceSink: Send + Sync {
    /// "connecting" | "listening" | "muted" | "off" | "error"
    fn state(&self, state: &str, message: Option<String>);
    fn partial(&self, text: &str);
    fn level(&self, rms: f32);
    fn final_text(&self, text: String);
}

pub struct Voice {
    session: Mutex<Option<CancellationToken>>,
    muted: Arc<AtomicBool>,
}

impl Default for Voice {
    fn default() -> Self {
        Self {
            session: Mutex::new(None),
            muted: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Voice {
    pub fn is_active(&self) -> bool {
        self.session.lock().is_some()
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn set_muted(&self, muted: bool, sink: &dyn VoiceSink) {
        self.muted.store(muted, Ordering::Relaxed);
        if self.is_active() {
            sink.state(if muted { "muted" } else { "listening" }, None);
        }
    }

    pub fn stop(&self) {
        if let Some(c) = self.session.lock().take() {
            c.cancel();
        }
    }

    pub fn start(&self, api_key: String, keyterms: Vec<String>, sink: Arc<dyn VoiceSink>) {
        self.stop();
        let cancel = CancellationToken::new();
        *self.session.lock() = Some(cancel.clone());
        let muted = self.muted.clone();
        sink.state("connecting", None);

        let (audio_tx, audio_rx) = mpsc::channel::<Vec<u8>>(64);
        let mic_cancel = cancel.clone();
        let mic_sink = sink.clone();
        let mic_muted = muted.clone();
        std::thread::Builder::new()
            .name("skysurf-mic".into())
            .spawn(move || {
                if let Err(e) =
                    run_microphone(audio_tx, mic_cancel.clone(), mic_muted, mic_sink.clone())
                {
                    mic_sink.state("error", Some(format!("Microphone: {e}")));
                    mic_cancel.cancel();
                }
            })
            .ok();

        tauri::async_runtime::spawn(async move {
            run_streaming(
                api_key,
                keyterms,
                audio_rx,
                cancel.clone(),
                muted,
                sink.clone(),
            )
            .await;
            if !cancel.is_cancelled() {
                cancel.cancel();
            }
        });
    }
}

fn run_microphone(
    tx: mpsc::Sender<Vec<u8>>,
    cancel: CancellationToken,
    muted: Arc<AtomicBool>,
    sink: Arc<dyn VoiceSink>,
) -> Result<()> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or_else(|| anyhow!("no microphone found"))?;
    let config = device
        .default_input_config()
        .context("microphone unavailable")?;
    let channels = config.channels() as usize;
    let in_rate = config.sample_rate() as f64;
    let format = config.sample_format();
    let stream_config: cpal::StreamConfig = config.into();

    let state = Arc::new(Mutex::new(Resampler::new(in_rate, channels)));
    let last_level = Arc::new(Mutex::new(Instant::now()));

    let make_cb = |state: Arc<Mutex<Resampler>>| {
        let tx = tx.clone();
        let muted = muted.clone();
        let sink = sink.clone();
        let last_level = last_level.clone();
        move |samples: Vec<f32>| {
            let chunks = state.lock().push(&samples);
            for chunk in chunks {
                let is_muted = muted.load(Ordering::Relaxed);
                {
                    let mut last = last_level.lock();
                    if last.elapsed() >= Duration::from_millis(66) {
                        *last = Instant::now();
                        let rms = if is_muted {
                            0.0
                        } else {
                            (chunk
                                .iter()
                                .map(|s| (*s as f32 / 32768.0).powi(2))
                                .sum::<f32>()
                                / chunk.len() as f32)
                                .sqrt()
                        };
                        sink.level(rms);
                    }
                }
                if is_muted {
                    continue;
                }
                let bytes: Vec<u8> = chunk.iter().flat_map(|s| s.to_le_bytes()).collect();
                let _ = tx.try_send(bytes);
            }
        }
    };

    let err_fn = |e| tracing::warn!("microphone stream error: {e}");
    let stream = match format {
        cpal::SampleFormat::F32 => {
            let cb = make_cb(state.clone());
            device.build_input_stream(
                stream_config,
                move |d: &[f32], _: &_| cb(d.to_vec()),
                err_fn,
                None,
            )?
        }
        cpal::SampleFormat::I16 => {
            let cb = make_cb(state.clone());
            device.build_input_stream(
                stream_config,
                move |d: &[i16], _: &_| cb(d.iter().map(|s| *s as f32 / 32768.0).collect()),
                err_fn,
                None,
            )?
        }
        cpal::SampleFormat::U16 => {
            let cb = make_cb(state.clone());
            device.build_input_stream(
                stream_config,
                move |d: &[u16], _: &_| {
                    cb(d.iter().map(|s| (*s as f32 - 32768.0) / 32768.0).collect())
                },
                err_fn,
                None,
            )?
        }
        cpal::SampleFormat::I32 => {
            let cb = make_cb(state.clone());
            device.build_input_stream(
                stream_config,
                move |d: &[i32], _: &_| cb(d.iter().map(|s| *s as f32 / 2147483648.0).collect()),
                err_fn,
                None,
            )?
        }
        other => return Err(anyhow!("unsupported microphone format {other:?}")),
    };
    stream.play().context("could not start the microphone")?;
    while !cancel.is_cancelled() {
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(stream);
    Ok(())
}

/// Downmixes to mono and linearly resamples to 16 kHz PCM16 in 50 ms chunks.
struct Resampler {
    step: f64,
    channels: usize,
    pos: f64,
    src: Vec<f32>,
    out: Vec<i16>,
}

impl Resampler {
    fn new(in_rate: f64, channels: usize) -> Self {
        Self {
            step: in_rate / SAMPLE_RATE as f64,
            channels: channels.max(1),
            pos: 0.0,
            src: Vec::new(),
            out: Vec::new(),
        }
    }

    fn push(&mut self, interleaved: &[f32]) -> Vec<Vec<i16>> {
        for frame in interleaved.chunks(self.channels) {
            self.src
                .push(frame.iter().sum::<f32>() / frame.len() as f32);
        }
        while self.pos + 1.0 < self.src.len() as f64 {
            let i = self.pos.floor() as usize;
            let frac = (self.pos - i as f64) as f32;
            let s = self.src[i] * (1.0 - frac) + self.src[i + 1] * frac;
            self.out.push((s.clamp(-1.0, 1.0) * 32767.0) as i16);
            self.pos += self.step;
        }
        let consumed = self.pos.floor() as usize;
        if consumed > 0 {
            self.src.drain(..consumed.min(self.src.len()));
            self.pos -= consumed as f64;
        }
        let mut chunks = Vec::new();
        while self.out.len() >= CHUNK_SAMPLES {
            chunks.push(self.out.drain(..CHUNK_SAMPLES).collect());
        }
        chunks
    }
}

fn streaming_url(keyterms: &[String]) -> String {
    let mut url = reqwest::Url::parse("wss://streaming.assemblyai.com/v3/ws").expect("static url");
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("sample_rate", &SAMPLE_RATE.to_string())
            .append_pair("encoding", "pcm_s16le")
            .append_pair("speech_model", "assemblyai-stt-3-7-realtime-agent")
            .append_pair("voice_focus", "near-field");
        let terms: Vec<&str> = keyterms
            .iter()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty() && t.len() <= 50)
            .take(100)
            .collect();
        if !terms.is_empty() {
            q.append_pair(
                "keyterms_prompt",
                &serde_json::to_string(&terms).unwrap_or_default(),
            );
        }
    }
    url.to_string()
}

async fn run_streaming(
    api_key: String,
    keyterms: Vec<String>,
    mut audio_rx: mpsc::Receiver<Vec<u8>>,
    cancel: CancellationToken,
    muted: Arc<AtomicBool>,
    sink: Arc<dyn VoiceSink>,
) {
    let mut failures = 0u32;
    while !cancel.is_cancelled() {
        match stream_once(&api_key, &keyterms, &mut audio_rx, &cancel, &muted, &sink).await {
            Ok(()) => failures = 0,
            Err(e) => {
                failures += 1;
                tracing::warn!("voice stream error: {e:#}");
                let msg = e.to_string();
                let fatal =
                    msg.contains("401") || msg.contains("Unauthorized") || msg.contains("1008");
                if fatal || failures >= 5 {
                    sink.state(
                        "error",
                        Some(if fatal {
                            "AssemblyAI rejected the API key. Check it in Settings.".into()
                        } else {
                            format!("Voice disconnected: {msg}")
                        }),
                    );
                    cancel.cancel();
                    break;
                }
                sink.state("connecting", Some("Reconnecting…".into()));
                tokio::time::sleep(Duration::from_millis(800 * failures as u64)).await;
            }
        }
    }
    sink.state("off", None);
}

async fn stream_once(
    api_key: &str,
    keyterms: &[String],
    audio_rx: &mut mpsc::Receiver<Vec<u8>>,
    cancel: &CancellationToken,
    muted: &Arc<AtomicBool>,
    sink: &Arc<dyn VoiceSink>,
) -> Result<()> {
    let mut req = streaming_url(keyterms).into_client_request()?;
    req.headers_mut()
        .insert("Authorization", api_key.trim().parse()?);
    let (ws, _) = {
        crate::agent::chat::ensure_crypto();
        tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async(req),
        )
    }
    .await
    .map_err(|_| anyhow!("connection timed out"))??;
    let (mut write, mut read) = ws.split();
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = write.send(Message::Text(r#"{"type":"Terminate"}"#.into())).await;
                let _ = tokio::time::timeout(Duration::from_millis(400), write.close()).await;
                return Ok(());
            }
            chunk = audio_rx.recv() => {
                let Some(chunk) = chunk else { return Ok(()) };
                write.send(Message::Binary(chunk.into())).await?;
            }
            msg = read.next() => {
                let Some(msg) = msg else { return Err(anyhow!("connection closed")) };
                match msg? {
                    Message::Text(t) => {
                        let Ok(v) = serde_json::from_str::<Value>(t.as_ref()) else { continue };
                        match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                            "Begin" => sink.state(if muted.load(Ordering::Relaxed) { "muted" } else { "listening" }, None),
                            "Turn" => {
                                if muted.load(Ordering::Relaxed) {
                                    continue;
                                }
                                let text = v.get("transcript").and_then(|t| t.as_str()).unwrap_or("").trim().to_string();
                                let end = v.get("end_of_turn").and_then(|b| b.as_bool()).unwrap_or(false);
                                if end {
                                    let utterance = v.get("utterance").and_then(|t| t.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
                                    let final_text = utterance.unwrap_or(text);
                                    sink.partial("");
                                    if !final_text.is_empty() {
                                        sink.final_text(final_text);
                                    }
                                } else if !text.is_empty() {
                                    sink.partial(&text);
                                }
                            }
                            "Termination" => return Ok(()),
                            "Error" | "error" => {
                                let m = v.get("error").or_else(|| v.get("message")).and_then(|m| m.as_str()).unwrap_or("unknown");
                                return Err(anyhow!("AssemblyAI: {m}"));
                            }
                            _ => {}
                        }
                    }
                    Message::Close(frame) => {
                        let reason = frame.map(|f| format!("{} {}", u16::from(f.code), f.reason)).unwrap_or_default();
                        return Err(anyhow!("closed by server {reason}"));
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Connects and waits for `Begin` to verify a key.
pub async fn test_key(api_key: &str) -> Result<String> {
    let mut req = streaming_url(&[]).into_client_request()?;
    req.headers_mut()
        .insert("Authorization", api_key.trim().parse()?);
    let (mut ws, _) = {
        crate::agent::chat::ensure_crypto();
        tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async(req),
        )
    }
    .await
    .map_err(|_| anyhow!("connection timed out"))?
    .map_err(|e| anyhow!("{e}"))?;
    let deadline = tokio::time::sleep(Duration::from_secs(8));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => return Err(anyhow!("no response from AssemblyAI")),
            msg = ws.next() => match msg {
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(t.as_ref()).unwrap_or(Value::Null);
                    if v.get("type").and_then(|t| t.as_str()) == Some("Begin") {
                        let _ = ws.send(Message::Text(r#"{"type":"Terminate"}"#.into())).await;
                        let model = v.pointer("/configuration/model").and_then(|m| m.as_str()).unwrap_or("streaming");
                        return Ok(format!("Voice connected ({model})"));
                    }
                }
                Some(Ok(Message::Close(f))) => return Err(anyhow!("rejected: {}", f.map(|f| f.reason.to_string()).unwrap_or_default())),
                Some(Err(e)) => return Err(anyhow!("{e}")),
                None => return Err(anyhow!("connection closed")),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_48k_stereo_to_16k_chunks() {
        let mut r = Resampler::new(48_000.0, 2);
        // 100 ms of stereo audio at 48 kHz = 4800 frames.
        let input = vec![0.25f32; 4800 * 2];
        // ~1600 output samples → one or two 800-sample (50 ms) chunks depending on interpolation edges.
        let chunks = r.push(&input);
        assert!(
            (1..=2).contains(&chunks.len()),
            "got {} chunks",
            chunks.len()
        );
        assert!(chunks.iter().all(|c| c.len() == 800));
        assert!(chunks[0].iter().all(|s| (*s - 8191).abs() <= 1));
        // 200 ms in total → 3200 samples → 3 or 4 full chunks.
        let more = r.push(&input);
        assert!((3..=4).contains(&(chunks.len() + more.len())));
    }

    #[test]
    fn url_has_keyterms() {
        let u = streaming_url(&["Skysurf".into(), "".into()]);
        assert!(u.contains("voice_focus=near-field"));
        assert!(u.contains("keyterms_prompt=%5B%22Skysurf%22%5D"));
    }
}
