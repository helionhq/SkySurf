//! AssemblyAI Streaming v3 real-time speech-to-text WebSocket client.
//!
//! Audio: raw PCM16 little-endian, mono, at the configured sample rate
//! (16 kHz by default), sent as binary frames. AssemblyAI recommends chunks of
//! 50–1000 ms of audio each.
//!
//! With `format_turns=true` the server sends an unformatted end-of-turn `Turn`
//! followed by a formatted one for the same `turn_order`; both are surfaced as
//! [`VoiceEvent::FinalTranscript`] with the `formatted` flag set accordingly.

use crate::error::AiError;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use skysurf_core::Config;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

const PROVIDER: &str = "AssemblyAI";
/// Maximum time allowed for the WebSocket TCP/TLS/upgrade handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for `Terminate` send, acknowledgement, and close before forcing teardown.
const TERMINATE_GRACE: Duration = Duration::from_secs(5);
/// Buffered events before backpressure applies to the socket reader.
const EVENT_CHANNEL_CAPACITY: usize = 128;

/// Events emitted by a live voice session.
#[derive(Debug, Clone, PartialEq)]
pub enum VoiceEvent {
    SessionStarted {
        session_id: String,
    },
    /// Voice activity detected — use for instant barge-in.
    SpeechStarted,
    PartialTranscript {
        text: String,
        turn_order: u64,
    },
    FinalTranscript {
        text: String,
        formatted: bool,
        confidence: f64,
        turn_order: u64,
    },
    /// Server-reported or transport error (session will usually end after this).
    Error {
        message: String,
    },
    Terminated,
}

fn message_kind(v: &Value) -> Option<&str> {
    v.get("type")
        .and_then(Value::as_str)
        .or_else(|| v.get("message_type").and_then(Value::as_str))
}

fn non_empty_str<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Parses a single server JSON frame. Returns `None` for unknown/irrelevant
/// messages. Accepts both `"type"` and `"message_type"` discriminators.
pub fn parse_assemblyai_message(raw: &str) -> Option<VoiceEvent> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let kind = match message_kind(&v) {
        Some(k) => k,
        None => {
            // Error frames may arrive as a bare {"error": "..."}.
            return non_empty_str(&v, "error").map(|e| VoiceEvent::Error {
                message: e.to_string(),
            });
        }
    };
    match kind {
        "Begin" | "SessionBegins" => Some(VoiceEvent::SessionStarted {
            session_id: v
                .get("id")
                .or_else(|| v.get("session_id"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }),
        "SpeechStarted" => Some(VoiceEvent::SpeechStarted),
        "Turn" => {
            let turn_order = v.get("turn_order").and_then(Value::as_u64).unwrap_or(0);
            let end_of_turn = v
                .get("end_of_turn")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let text = match (
                non_empty_str(&v, "utterance"),
                non_empty_str(&v, "transcript"),
            ) {
                (Some(u), Some(t)) => {
                    // Prevent truncation if `utterance` holds only a trailing sub-phrase of `transcript`.
                    if t.split_whitespace().count() > u.split_whitespace().count() {
                        t.to_string()
                    } else {
                        u.to_string()
                    }
                }
                (Some(u), None) => u.to_string(),
                (None, Some(t)) => t.to_string(),
                (None, None) => String::new(),
            };
            if end_of_turn {
                let word_conf: Vec<f64> = v
                    .get("words")
                    .and_then(Value::as_array)
                    .map(|ws| {
                        ws.iter()
                            .filter_map(|w| w.get("confidence").and_then(Value::as_f64))
                            .collect()
                    })
                    .unwrap_or_default();
                let confidence = if word_conf.is_empty() {
                    v.get("end_of_turn_confidence")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0)
                } else {
                    word_conf.iter().sum::<f64>() / word_conf.len() as f64
                };
                Some(VoiceEvent::FinalTranscript {
                    text,
                    formatted: v
                        .get("turn_is_formatted")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    confidence: confidence.clamp(0.0, 1.0),
                    turn_order,
                })
            } else {
                Some(VoiceEvent::PartialTranscript { text, turn_order })
            }
        }
        "Termination" | "SessionTerminated" => Some(VoiceEvent::Terminated),
        "Error" => Some(VoiceEvent::Error {
            message: non_empty_str(&v, "error")
                .or_else(|| non_empty_str(&v, "message"))
                .unwrap_or("unknown AssemblyAI error")
                .to_string(),
        }),
        _ => None,
    }
}

enum Control {
    ForceEndpoint,
    UpdateKeyterms(Vec<String>),
    Terminate,
}

/// Control handle for a live session. Dropping it terminates the session.
/// Cloneable control channel for sending mid-stream updates without holding session ownership.
#[derive(Debug, Clone)]
pub struct VoiceControlHandle {
    control_tx: mpsc::Sender<Control>,
}

impl VoiceControlHandle {
    /// Forces the server to end the current turn immediately (`ForceEndpoint`).
    pub async fn force_endpoint(&self) -> Result<(), AiError> {
        self.control_tx
            .send(Control::ForceEndpoint)
            .await
            .map_err(|_| AiError::Cancelled)
    }

    /// Updates custom vocabulary / keyterms mid-stream via AssemblyAI v3 `UpdateConfiguration`.
    pub async fn update_keyterms(&self, terms: Vec<String>) -> Result<(), AiError> {
        let sanitized = skysurf_core::sanitize_keyterms(&terms);
        self.control_tx
            .send(Control::UpdateKeyterms(sanitized))
            .await
            .map_err(|_| AiError::Cancelled)
    }

    /// Gracefully ends the session (`Terminate`) so idle time is never billed.
    pub async fn terminate(&self) -> Result<(), AiError> {
        self.control_tx
            .send(Control::Terminate)
            .await
            .map_err(|_| AiError::Cancelled)
    }
}

/// Handle to a running AssemblyAI Streaming v3 session.
#[derive(Debug)]
pub struct VoiceSessionHandle {
    control_tx: mpsc::Sender<Control>,
    task: JoinHandle<()>,
}

impl std::fmt::Debug for Control {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Control::ForceEndpoint => f.write_str("ForceEndpoint"),
            Control::UpdateKeyterms(k) => write!(f, "UpdateKeyterms({})", k.len()),
            Control::Terminate => f.write_str("Terminate"),
        }
    }
}

impl VoiceSessionHandle {
    /// Returns a cloneable control handle that can enqueue commands without holding
    /// the owning session lock.
    pub fn control_handle(&self) -> VoiceControlHandle {
        VoiceControlHandle {
            control_tx: self.control_tx.clone(),
        }
    }

    /// Forces the server to end the current turn immediately (`ForceEndpoint`).
    pub async fn force_endpoint(&self) -> Result<(), AiError> {
        self.control_tx
            .send(Control::ForceEndpoint)
            .await
            .map_err(|_| AiError::Cancelled)
    }

    /// Updates custom vocabulary / keyterms mid-stream via AssemblyAI v3 `UpdateConfiguration`.
    pub async fn update_keyterms(&self, terms: Vec<String>) -> Result<(), AiError> {
        let sanitized = skysurf_core::sanitize_keyterms(&terms);
        self.control_tx
            .send(Control::UpdateKeyterms(sanitized))
            .await
            .map_err(|_| AiError::Cancelled)
    }

    /// Gracefully ends the session (`Terminate`) so idle time is never billed.
    pub async fn terminate(&self) -> Result<(), AiError> {
        self.control_tx
            .send(Control::Terminate)
            .await
            .map_err(|_| AiError::Cancelled)
    }

    /// Immediately aborts the underlying WebSocket transport task if graceful termination stalls.
    pub fn abort(&self) {
        self.task.abort();
    }

    /// True once the session task has exited.
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    /// Waits for the session task to finish (after `terminate`).
    pub async fn join(self) {
        let VoiceSessionHandle { control_tx, task } = self;
        let _ = task.await;
        drop(control_tx);
    }

    /// Gracefully terminates the session within a single shared `timeout` deadline,
    /// aborting the transport task if enqueueing or teardown exceeds the deadline.
    pub async fn shutdown(self, timeout: Duration) {
        let VoiceSessionHandle {
            control_tx,
            mut task,
        } = self;
        let deadline = tokio::time::Instant::now() + timeout;
        let sent = tokio::time::timeout_at(deadline, control_tx.send(Control::Terminate))
            .await
            .is_ok_and(|r| r.is_ok());
        if sent {
            if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                task.abort();
            }
        } else {
            task.abort();
        }
        drop(control_tx);
    }
}

/// AssemblyAI streaming client configuration.
#[derive(Debug, Clone)]
pub struct AssemblyAiClient {
    url: String,
    api_key: String,
    keyterms: Vec<String>,
}

impl AssemblyAiClient {
    /// Builds a client from the Skysurf config (`voice_ws_url()`, `voice.api_key`, and dictionary).
    pub fn new(cfg: &Config) -> Result<Self, AiError> {
        Ok(
            Self::with_url(cfg.voice_ws_url(), cfg.voice.api_key.clone())?
                .with_keyterms(cfg.voice.sanitized_dictionary()),
        )
    }

    /// Builds a client for an explicit WebSocket URL.
    pub fn with_url(url: impl Into<String>, api_key: impl Into<String>) -> Result<Self, AiError> {
        let api_key = api_key.into().trim().to_string();
        if api_key.is_empty() {
            return Err(AiError::MissingApiKey(PROVIDER));
        }
        Ok(Self {
            url: url.into(),
            api_key,
            keyterms: Vec::new(),
        })
    }

    /// Attaches custom dictionary terms boosted via AssemblyAI v3 `keyterms_prompt`.
    pub fn with_keyterms(mut self, terms: Vec<String>) -> Self {
        self.keyterms = skysurf_core::sanitize_keyterms(&terms);
        self
    }

    pub fn keyterms(&self) -> &[String] {
        &self.keyterms
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// Attempts a bounded WebSocket handshake and immediate `Terminate` without opening
    /// a microphone, verifying that AssemblyAI accepts the configured API key.
    pub async fn verify_connection(&self) -> Result<String, AiError> {
        let started = std::time::Instant::now();
        let mut request = self
            .url
            .as_str()
            .into_client_request()
            .map_err(|e| AiError::WebSocket(format!("invalid voice URL: {e}")))?;
        let auth = HeaderValue::from_str(&self.api_key)
            .map_err(|_| AiError::WebSocket("API key contains invalid header characters".into()))?;
        request.headers_mut().insert("Authorization", auth);

        let (mut ws, _resp) = tokio::time::timeout(
            Duration::from_secs(6),
            tokio_tungstenite::connect_async(request),
        )
        .await
        .map_err(|_| AiError::Network("AssemblyAI handshake timeout".into()))?
        .map_err(map_handshake_error)?;

        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            ws.send(Message::Text(r#"{"type":"Terminate"}"#.into())),
        )
        .await;
        let _ = tokio::time::timeout(Duration::from_secs(1), ws.close(None)).await;
        Ok(format!(
            "AssemblyAI Streaming v3 authenticated ({} ms)",
            started.elapsed().as_millis()
        ))
    }

    /// Opens a streaming session. Audio chunks received on `audio_rx` are sent
    /// as binary frames; dropping the audio sender (or the handle) ends the
    /// session gracefully with `Terminate`.
    pub async fn connect(
        &self,
        audio_rx: mpsc::Receiver<Vec<u8>>,
    ) -> Result<(VoiceSessionHandle, mpsc::Receiver<VoiceEvent>), AiError> {
        let mut request = self
            .url
            .as_str()
            .into_client_request()
            .map_err(|e| AiError::WebSocket(format!("invalid voice URL: {e}")))?;
        // AssemblyAI v3 expects the raw API key (no "Bearer " prefix).
        let auth = HeaderValue::from_str(&self.api_key)
            .map_err(|_| AiError::WebSocket("API key contains invalid header characters".into()))?;
        request.headers_mut().insert("Authorization", auth);

        let (ws, _resp) =
            tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(request))
                .await
                .map_err(|_| AiError::Network("AssemblyAI connect timeout".into()))?
                .map_err(map_handshake_error)?;

        let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let (control_tx, control_rx) = mpsc::channel(8);
        let keyterms = self.keyterms.clone();
        let task = tokio::spawn(run_session(ws, audio_rx, control_rx, event_tx, keyterms));
        Ok((VoiceSessionHandle { control_tx, task }, event_rx))
    }
}

fn map_handshake_error(err: WsError) -> AiError {
    match err {
        WsError::Http(resp) => {
            let status = resp.status().as_u16();
            let body = resp
                .body()
                .as_ref()
                .map(|b| String::from_utf8_lossy(b).to_string())
                .unwrap_or_default();
            AiError::HttpStatus {
                provider: PROVIDER,
                status,
                body,
                retry_after_ms: None,
            }
        }
        WsError::Io(e) => AiError::Network(e.to_string()),
        other => AiError::WebSocket(other.to_string()),
    }
}

async fn send_event_bounded(
    event_tx: &mpsc::Sender<VoiceEvent>,
    ev: VoiceEvent,
    deadline: Option<tokio::time::Instant>,
) -> bool {
    match deadline {
        Some(dl) => matches!(
            tokio::time::timeout_at(dl, event_tx.send(ev)).await,
            Ok(Ok(()))
        ),
        None => matches!(
            tokio::time::timeout(Duration::from_secs(2), event_tx.send(ev)).await,
            Ok(Ok(()))
        ),
    }
}

async fn run_session<S>(
    mut ws: tokio_tungstenite::WebSocketStream<S>,
    mut audio_rx: mpsc::Receiver<Vec<u8>>,
    mut control_rx: mpsc::Receiver<Control>,
    event_tx: mpsc::Sender<VoiceEvent>,
    initial_keyterms: Vec<String>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    if !initial_keyterms.is_empty() {
        let payload = serde_json::json!({
            "type": "UpdateConfiguration",
            "keyterms_prompt": initial_keyterms,
        })
        .to_string();
        let send_res = tokio::time::timeout(TERMINATE_GRACE, ws.send(Message::Text(payload))).await;
        match send_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = send_event_bounded(
                    &event_tx,
                    VoiceEvent::Error {
                        message: format!("failed to send keyterms_prompt: {e}"),
                    },
                    None,
                )
                .await;
                return;
            }
            Err(_) => {
                let _ = send_event_bounded(
                    &event_tx,
                    VoiceEvent::Error {
                        message: "timed out sending keyterms_prompt".to_string(),
                    },
                    None,
                )
                .await;
                return;
            }
        }
    }

    let mut terminate_deadline: Option<tokio::time::Instant> = None;
    let mut audio_open = true;
    let mut control_open = true;
    let mut terminated_emitted = false;
    let grace = tokio::time::sleep(Duration::from_secs(365 * 24 * 3600));
    tokio::pin!(grace);

    macro_rules! begin_terminate {
        () => {
            if terminate_deadline.is_none() {
                let dl = tokio::time::Instant::now() + TERMINATE_GRACE;
                terminate_deadline = Some(dl);
                grace.as_mut().reset(dl);
                match tokio::time::timeout_at(
                    dl,
                    ws.send(Message::Text(r#"{"type":"Terminate"}"#.into())),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        tracing::debug!(error = %e, "failed to send Terminate");
                        break;
                    }
                    Err(_) => {
                        tracing::debug!("timed out sending Terminate; dropping socket");
                        break;
                    }
                }
            }
        };
    }

    loop {
        let terminating = terminate_deadline.is_some();
        tokio::select! {
            biased;

            _ = &mut grace, if terminating => {
                tracing::debug!("AssemblyAI did not confirm termination in time; closing");
                break;
            }

            ctrl = control_rx.recv(), if control_open => match ctrl {
                Some(Control::ForceEndpoint) => {
                    if !terminating {
                        let res = tokio::time::timeout(
                            TERMINATE_GRACE,
                            ws.send(Message::Text(r#"{"type":"ForceEndpoint"}"#.into())),
                        )
                        .await;
                        if !matches!(res, Ok(Ok(()))) {
                            let msg = match res {
                                Ok(Err(e)) => e.to_string(),
                                _ => "timed out sending ForceEndpoint".to_string(),
                            };
                            let _ = send_event_bounded(&event_tx, VoiceEvent::Error { message: msg }, terminate_deadline).await;
                            break;
                        }
                    }
                }
                Some(Control::UpdateKeyterms(terms)) => {
                    if !terminating {
                        let payload = serde_json::json!({
                            "type": "UpdateConfiguration",
                            "keyterms_prompt": terms,
                        })
                        .to_string();
                        let res = tokio::time::timeout(
                            TERMINATE_GRACE,
                            ws.send(Message::Text(payload)),
                        )
                        .await;
                        if !matches!(res, Ok(Ok(()))) {
                            let msg = match res {
                                Ok(Err(e)) => e.to_string(),
                                _ => "timed out sending UpdateConfiguration".to_string(),
                            };
                            let _ = send_event_bounded(&event_tx, VoiceEvent::Error { message: msg }, terminate_deadline).await;
                            break;
                        }
                    }
                }
                Some(Control::Terminate) => begin_terminate!(),
                None => {
                    control_open = false;
                    begin_terminate!();
                }
            },

            incoming = ws.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    if let Some(ev) = parse_assemblyai_message(&text) {
                        let is_term = ev == VoiceEvent::Terminated;
                        terminated_emitted |= is_term;
                        if !send_event_bounded(&event_tx, ev, terminate_deadline).await {
                            // Receiver dropped or stalled past shutdown deadline.
                            if terminate_deadline.is_some() {
                                break;
                            }
                            begin_terminate!();
                        }
                        if is_term {
                            break;
                        }
                    }
                }
                Some(Ok(Message::Close(frame))) => {
                    if let Some(f) = frame {
                        if f.code != CloseCode::Normal && !terminating {
                            let _ = send_event_bounded(
                                &event_tx,
                                VoiceEvent::Error {
                                    message: format!("connection closed ({}): {}", u16::from(f.code), f.reason),
                                },
                                terminate_deadline,
                            )
                            .await;
                        }
                    }
                    break;
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    let _ = send_event_bounded(
                        &event_tx,
                        VoiceEvent::Error { message: e.to_string() },
                        terminate_deadline,
                    )
                    .await;
                    break;
                }
                None => break,
            },

            chunk = audio_rx.recv(), if audio_open && !terminating => match chunk {
                Some(pcm) => {
                    if pcm.is_empty() {
                        continue;
                    }
                    // Allow Terminate control messages to interrupt a stalled audio write.
                    let mut should_terminate = false;
                    let mut deferred_ctrl: Option<Control> = None;
                    let mut write_err: Option<String> = None;
                    {
                        let send_fut = ws.send(Message::Binary(pcm));
                        tokio::pin!(send_fut);
                        tokio::select! {
                            biased;
                            ctrl = control_rx.recv(), if control_open => match ctrl {
                                Some(Control::Terminate) => {
                                    should_terminate = true;
                                }
                                None => {
                                    control_open = false;
                                    should_terminate = true;
                                }
                                Some(other) => {
                                    deferred_ctrl = Some(other);
                                    match tokio::time::timeout(TERMINATE_GRACE, &mut send_fut).await {
                                        Ok(Ok(())) => {}
                                        Ok(Err(e)) => write_err = Some(e.to_string()),
                                        Err(_) => write_err = Some("audio write timeout".to_string()),
                                    }
                                }
                            },
                            res = &mut send_fut => {
                                if let Err(e) = res {
                                    write_err = Some(e.to_string());
                                }
                            }
                        }
                    }
                    if let Some(msg) = write_err {
                        let _ = send_event_bounded(&event_tx, VoiceEvent::Error { message: msg }, terminate_deadline).await;
                        break;
                    }
                    if should_terminate {
                        begin_terminate!();
                    } else if let Some(ctrl) = deferred_ctrl {
                        match ctrl {
                            Control::ForceEndpoint => {
                                if let Err(e) = ws.send(Message::Text(r#"{"type":"ForceEndpoint"}"#.into())).await {
                                    let _ = send_event_bounded(&event_tx, VoiceEvent::Error { message: e.to_string() }, terminate_deadline).await;
                                    break;
                                }
                            }
                            Control::UpdateKeyterms(terms) => {
                                let payload = serde_json::json!({
                                    "type": "UpdateConfiguration",
                                    "keyterms_prompt": terms,
                                })
                                .to_string();
                                if let Err(e) = ws.send(Message::Text(payload)).await {
                                    let _ = send_event_bounded(&event_tx, VoiceEvent::Error { message: e.to_string() }, terminate_deadline).await;
                                    break;
                                }
                            }
                            Control::Terminate => begin_terminate!(),
                        }
                    }
                }
                None => {
                    audio_open = false;
                    begin_terminate!();
                }
            },
        }
    }

    let close_dl =
        terminate_deadline.unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(2));
    let _ = tokio::time::timeout_at(close_dl, ws.close(None)).await;
    if !terminated_emitted {
        let _ = send_event_bounded(&event_tx, VoiceEvent::Terminated, Some(close_dl)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    #[test]
    fn parses_begin_with_either_discriminator() {
        for key in ["type", "message_type"] {
            let raw =
                json!({ key: "Begin", "id": "sess-1", "expires_at": 1_700_000_000 }).to_string();
            assert_eq!(
                parse_assemblyai_message(&raw),
                Some(VoiceEvent::SessionStarted {
                    session_id: "sess-1".into()
                })
            );
        }
    }

    #[test]
    fn parses_turns() {
        let partial = json!({
            "type": "Turn", "turn_order": 3, "end_of_turn": false, "turn_is_formatted": false,
            "transcript": "open spot", "utterance": "", "words": []
        })
        .to_string();
        assert_eq!(
            parse_assemblyai_message(&partial),
            Some(VoiceEvent::PartialTranscript {
                text: "open spot".into(),
                turn_order: 3
            })
        );

        let final_utt = json!({
            "message_type": "Turn", "turn_order": 3, "end_of_turn": true, "turn_is_formatted": true,
            "transcript": "open spotify", "utterance": "Open Spotify.",
            "end_of_turn_confidence": 0.7,
            "words": [{"text": "Open", "confidence": 0.9}, {"text": "Spotify.", "confidence": 0.8}]
        })
        .to_string();
        match parse_assemblyai_message(&final_utt).unwrap() {
            VoiceEvent::FinalTranscript {
                text,
                formatted,
                confidence,
                turn_order,
            } => {
                assert_eq!(text, "Open Spotify.");
                assert!(formatted);
                assert!((confidence - 0.85).abs() < 1e-9);
                assert_eq!(turn_order, 3);
            }
            other => panic!("{other:?}"),
        }

        // Empty utterance → falls back to transcript; no words → end_of_turn_confidence.
        let final_tr = json!({
            "type": "Turn", "turn_order": 4, "end_of_turn": true,
            "transcript": "volume up", "utterance": "  ", "end_of_turn_confidence": 0.64
        })
        .to_string();
        assert_eq!(
            parse_assemblyai_message(&final_tr),
            Some(VoiceEvent::FinalTranscript {
                text: "volume up".into(),
                formatted: false,
                confidence: 0.64,
                turn_order: 4
            })
        );
    }

    #[test]
    fn parses_misc_messages() {
        assert_eq!(
            parse_assemblyai_message(r#"{"type":"SpeechStarted","timestamp":120}"#),
            Some(VoiceEvent::SpeechStarted)
        );
        assert_eq!(
            parse_assemblyai_message(r#"{"type":"Termination","audio_duration_seconds":3}"#),
            Some(VoiceEvent::Terminated)
        );
        assert_eq!(
            parse_assemblyai_message(r#"{"error":"Invalid API key"}"#),
            Some(VoiceEvent::Error {
                message: "Invalid API key".into()
            })
        );
        assert_eq!(parse_assemblyai_message(r#"{"type":"SomethingNew"}"#), None);
        assert_eq!(parse_assemblyai_message("not json"), None);
        assert_eq!(parse_assemblyai_message(r#"{"foo":1}"#), None);
    }

    #[test]
    fn client_requires_key_and_uses_config_url() {
        let mut cfg = Config::default();
        assert!(matches!(
            AssemblyAiClient::new(&cfg),
            Err(AiError::MissingApiKey(_))
        ));
        cfg.voice.api_key = "aai-key".into();
        let c = AssemblyAiClient::new(&cfg).unwrap();
        assert_eq!(
            c.url(),
            "wss://streaming.assemblyai.com/v3/ws?sample_rate=16000&speech_model=assemblyai-stt-3-7-realtime-agent&format_turns=true"
        );
    }

    #[derive(Default, Debug)]
    struct ServerLog {
        auth: Option<String>,
        path: String,
        binary: Vec<Vec<u8>>,
        texts: Vec<String>,
    }

    /// Mock AssemblyAI server: Begin → SpeechStarted → waits for 2 audio frames →
    /// partial Turn → waits for ForceEndpoint → final Turn → on Terminate sends
    /// Termination and closes.
    async fn spawn_mock_server() -> (String, Arc<Mutex<ServerLog>>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let log: Arc<Mutex<ServerLog>> = Arc::default();
        let log2 = log.clone();
        let task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let hlog = log2.clone();
            let mut ws = tokio_tungstenite::accept_hdr_async(
                stream,
                move |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                    let mut l = hlog.lock().unwrap();
                    l.auth = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    l.path = req.uri().to_string();
                    Ok(resp)
                },
            )
            .await
            .unwrap();

            ws.send(Message::Text(
                json!({"type": "Begin", "id": "sess-xyz", "expires_at": 0}).to_string(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({"type": "SpeechStarted", "timestamp": 10}).to_string(),
            ))
            .await
            .unwrap();

            let mut partial_sent = false;
            while let Some(Ok(msg)) = ws.next().await {
                match msg {
                    Message::Binary(b) => {
                        let n = {
                            let mut l = log2.lock().unwrap();
                            l.binary.push(b);
                            l.binary.len()
                        };
                        if n == 2 && !partial_sent {
                            partial_sent = true;
                            ws.send(Message::Text(
                                json!({"type": "Turn", "turn_order": 0, "end_of_turn": false,
                                       "transcript": "turn the volume", "utterance": "", "words": []})
                                .to_string(),
                            ))
                            .await
                            .unwrap();
                        }
                    }
                    Message::Text(t) => {
                        log2.lock().unwrap().texts.push(t.clone());
                        let v: Value = serde_json::from_str(&t).unwrap();
                        match v["type"].as_str().unwrap() {
                            "ForceEndpoint" => {
                                ws.send(Message::Text(
                                    json!({"type": "Turn", "turn_order": 0, "end_of_turn": true,
                                           "turn_is_formatted": true, "transcript": "turn the volume up",
                                           "utterance": "Turn the volume up.",
                                           "words": [{"text": "Turn", "confidence": 1.0}, {"text": "up.", "confidence": 0.5}]})
                                    .to_string(),
                                ))
                                .await
                                .unwrap();
                            }
                            "UpdateConfiguration" => {
                                // Accepted dynamically by AssemblyAI v3 streaming sessions.
                            }
                            "Terminate" => {
                                ws.send(Message::Text(
                                    json!({"type": "Termination", "audio_duration_seconds": 1})
                                        .to_string(),
                                ))
                                .await
                                .unwrap();
                                let _ = ws.close(None).await;
                                break;
                            }
                            other => panic!("unexpected control message {other}"),
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });
        (
            format!("ws://{addr}/v3/ws?sample_rate=16000&format_turns=true"),
            log,
            task,
        )
    }

    async fn next_event(rx: &mut mpsc::Receiver<VoiceEvent>) -> VoiceEvent {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for voice event")
            .expect("event channel closed")
    }

    #[tokio::test]
    async fn full_session_lifecycle_against_mock_server() {
        let (url, log, server) = spawn_mock_server().await;
        let client = AssemblyAiClient::with_url(url, "aai-secret-key").unwrap();
        let (audio_tx, audio_rx) = mpsc::channel::<Vec<u8>>(16);
        let (handle, mut events) = client.connect(audio_rx).await.unwrap();

        assert_eq!(
            next_event(&mut events).await,
            VoiceEvent::SessionStarted {
                session_id: "sess-xyz".into()
            }
        );
        assert_eq!(next_event(&mut events).await, VoiceEvent::SpeechStarted);

        // 50 ms of 16 kHz PCM16 = 1600 bytes per chunk.
        let chunk_a: Vec<u8> = (0..1600u32).map(|i| (i % 251) as u8).collect();
        let chunk_b: Vec<u8> = vec![0x7f; 1600];
        audio_tx.send(chunk_a.clone()).await.unwrap();
        audio_tx.send(Vec::new()).await.unwrap(); // empty chunks are skipped
        audio_tx.send(chunk_b.clone()).await.unwrap();

        assert_eq!(
            next_event(&mut events).await,
            VoiceEvent::PartialTranscript {
                text: "turn the volume".into(),
                turn_order: 0
            }
        );

        handle.force_endpoint().await.unwrap();
        match next_event(&mut events).await {
            VoiceEvent::FinalTranscript {
                text,
                formatted,
                confidence,
                turn_order,
            } => {
                assert_eq!(text, "Turn the volume up.");
                assert!(formatted);
                assert!((confidence - 0.75).abs() < 1e-9);
                assert_eq!(turn_order, 0);
            }
            other => panic!("{other:?}"),
        }

        handle.terminate().await.unwrap();
        assert_eq!(next_event(&mut events).await, VoiceEvent::Terminated);
        // Channel closes after termination.
        assert!(tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .is_none());
        tokio::time::timeout(Duration::from_secs(5), handle.join())
            .await
            .unwrap();
        server.await.unwrap();

        let l = log.lock().unwrap();
        assert_eq!(
            l.auth.as_deref(),
            Some("aai-secret-key"),
            "raw key, no Bearer prefix"
        );
        assert!(l.path.starts_with("/v3/ws?sample_rate=16000"));
        assert_eq!(l.binary, vec![chunk_a, chunk_b]);
        assert_eq!(
            l.texts,
            vec![r#"{"type":"ForceEndpoint"}"#, r#"{"type":"Terminate"}"#]
        );
        drop(audio_tx);
    }

    #[tokio::test]
    async fn dropping_audio_sender_terminates_session() {
        let (url, log, server) = spawn_mock_server().await;
        let client = AssemblyAiClient::with_url(url, "k").unwrap();
        let (audio_tx, audio_rx) = mpsc::channel::<Vec<u8>>(4);
        let (_handle, mut events) = client.connect(audio_rx).await.unwrap();
        assert!(matches!(
            next_event(&mut events).await,
            VoiceEvent::SessionStarted { .. }
        ));
        drop(audio_tx);
        loop {
            if next_event(&mut events).await == VoiceEvent::Terminated {
                break;
            }
        }
        server.await.unwrap();
        assert_eq!(log.lock().unwrap().texts, vec![r#"{"type":"Terminate"}"#]);
    }

    #[tokio::test]
    async fn handshake_rejection_maps_to_http_status() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let _ = tokio_tungstenite::accept_hdr_async(
                stream,
                |_req: &Request, _resp: Response| -> Result<Response, ErrorResponse> {
                    let mut err = ErrorResponse::new(Some("Unauthorized".to_string()));
                    *err.status_mut() =
                        tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED;
                    Err(err)
                },
            )
            .await;
        });
        let client = AssemblyAiClient::with_url(format!("ws://{addr}/v3/ws"), "bad").unwrap();
        let (_tx, rx) = mpsc::channel(1);
        let err = client.connect(rx).await.unwrap_err();
        assert!(
            matches!(err, AiError::HttpStatus { status: 401, .. }),
            "{err:?}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn sends_keyterms_prompt_on_connect_and_update() {
        let (url, log, server) = spawn_mock_server().await;
        let client = AssemblyAiClient::with_url(url, "k")
            .unwrap()
            .with_keyterms(vec!["Skysurf".into(), "SubQ".into(), "skysurf".into()]);
        let (_audio_tx, audio_rx) = mpsc::channel::<Vec<u8>>(4);
        let (handle, mut events) = client.connect(audio_rx).await.unwrap();
        assert!(matches!(
            next_event(&mut events).await,
            VoiceEvent::SessionStarted { .. }
        ));
        handle
            .update_keyterms(vec!["Experiential Labs".into()])
            .await
            .unwrap();
        handle.terminate().await.unwrap();
        loop {
            if next_event(&mut events).await == VoiceEvent::Terminated {
                break;
            }
        }
        server.await.unwrap();
        let texts = log.lock().unwrap().texts.clone();
        assert_eq!(texts.len(), 3);
        let first: serde_json::Value = serde_json::from_str(&texts[0]).unwrap();
        assert_eq!(first["type"], "UpdateConfiguration");
        assert_eq!(
            first["keyterms_prompt"],
            serde_json::json!(["Skysurf", "SubQ"])
        );
        let second: serde_json::Value = serde_json::from_str(&texts[1]).unwrap();
        assert_eq!(second["type"], "UpdateConfiguration");
        assert_eq!(
            second["keyterms_prompt"],
            serde_json::json!(["Experiential Labs"])
        );
        assert_eq!(texts[2], r#"{"type":"Terminate"}"#);
    }
}
