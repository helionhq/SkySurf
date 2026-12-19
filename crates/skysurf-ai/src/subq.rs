//! SubQ Snap 1.3 Decisions API client (`POST {base_url}/systemone`).
//!
//! Used for sub-second intent triage, the pre-action safety gate and optional
//! goal-completion verification. Several calibrated questions are batched into
//! a single request to minimise round-trips.

use crate::error::AiError;
use crate::http::{self, join_url};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use skysurf_core::{AgentAction, DecisionConfig, MediaCommand, RiskLevel, WindowCommand};
use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

const PROVIDER: &str = "SubQ";

/// Labels for the `risk_severity` score question, lowest to highest.
pub const RISK_SEVERITY_LEVELS: [&str; 3] = [
    "Safe reversible navigation",
    "Moderate state change",
    "High risk: delete, send, purchase, or system command",
];

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

/// SubQ question kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QuestionType {
    /// Calibrated probability that the statement is true (0..1).
    Noul,
    /// Pick one option from `criteria`.
    Choice,
    /// Ordinal score over the levels in `criteria`.
    Score,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Question {
    #[serde(rename = "type")]
    pub kind: QuestionType,
    pub instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criteria: Option<Value>,
}

impl Question {
    pub fn noul(instructions: impl Into<String>) -> Self {
        Self {
            kind: QuestionType::Noul,
            instructions: instructions.into(),
            criteria: None,
        }
    }

    pub fn choice<S: AsRef<str>>(instructions: impl Into<String>, options: &[S]) -> Self {
        let mut map = serde_json::Map::with_capacity(options.len());
        for o in options {
            map.insert(o.as_ref().to_string(), Value::Null);
        }
        Self {
            kind: QuestionType::Choice,
            instructions: instructions.into(),
            criteria: Some(Value::Object(map)),
        }
    }

    pub fn choice_with_descriptions(
        instructions: impl Into<String>,
        options: &[(&str, Option<&str>)],
    ) -> Self {
        let mut map = serde_json::Map::with_capacity(options.len());
        for (key, desc) in options {
            map.insert(
                (*key).to_string(),
                desc.map(|d| Value::String(d.to_string()))
                    .unwrap_or(Value::Null),
            );
        }
        Self {
            kind: QuestionType::Choice,
            instructions: instructions.into(),
            criteria: Some(Value::Object(map)),
        }
    }

    pub fn score<S: AsRef<str>>(instructions: impl Into<String>, levels: &[S]) -> Self {
        Self {
            kind: QuestionType::Score,
            instructions: instructions.into(),
            criteria: Some(Value::Array(
                levels
                    .iter()
                    .map(|o| Value::String(o.as_ref().to_string()))
                    .collect(),
            )),
        }
    }

    pub fn with_criteria(mut self, criteria: Value) -> Self {
        self.criteria = Some(criteria);
        self
    }
}

/// An image attached to a SubQ request (raw base64, no `data:` prefix).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubqImage {
    #[serde(rename = "mediaType")]
    pub media_type: String,
    pub base64: String,
}

impl SubqImage {
    /// JPEG image from base64; strips a `data:...;base64,` prefix if present.
    pub fn jpeg(base64: &str) -> Self {
        Self::new("image/jpeg", base64)
    }

    pub fn new(media_type: &str, base64: &str) -> Self {
        let raw = base64.trim();
        let raw = match raw.strip_prefix("data:") {
            Some(rest) => rest.split_once(',').map(|(_, b)| b).unwrap_or(rest),
            None => raw,
        };
        Self {
            media_type: media_type.to_string(),
            base64: raw.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemOneRequest {
    /// Model id; when empty the client's configured model is used.
    #[serde(default)]
    pub model: String,
    pub state: Value,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<SubqImage>,
    /// Keep private desktop inputs/screenshots out of SubQ retention storage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub store: Option<bool>,
    pub questions: BTreeMap<String, Question>,
}

impl SystemOneRequest {
    pub fn new(state: Value) -> Self {
        Self {
            model: String::new(),
            state,
            images: Vec::new(),
            store: Some(false),
            questions: BTreeMap::new(),
        }
    }

    pub fn question(mut self, name: impl Into<String>, q: Question) -> Self {
        self.questions.insert(name.into(), q);
        self
    }

    pub fn image(mut self, img: SubqImage) -> Self {
        self.images.push(img);
        self
    }
}

/// One answer in a SubQ response. Which fields are set depends on the question type.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct Answer {
    pub noul: Option<f64>,
    pub choice: Option<String>,
    pub score: Option<f64>,
    pub confidence: Option<f64>,
    pub probabilities: HashMap<String, f64>,
    pub legend: HashMap<String, String>,
}

impl Answer {
    /// Confidence for a choice answer: explicit `confidence`, else the chosen
    /// option's probability, else 0.
    pub fn choice_confidence(&self) -> f64 {
        self.confidence
            .or_else(|| {
                self.choice
                    .as_ref()
                    .and_then(|c| self.probabilities.get(c).copied())
            })
            .unwrap_or(0.0)
            .clamp(0.0, 1.0)
    }

    /// Key with the highest probability.
    pub fn argmax(&self) -> Option<(&str, f64)> {
        self.probabilities
            .iter()
            .filter(|(_, p)| p.is_finite())
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(k, p)| (k.as_str(), *p))
    }
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
pub struct SystemOneResponse {
    #[serde(default)]
    pub answers: HashMap<String, Answer>,
    /// Client-measured round-trip latency (including retries).
    #[serde(skip)]
    pub elapsed_ms: u64,
}

impl SystemOneResponse {
    pub fn answer(&self, name: &str) -> Option<&Answer> {
        self.answers.get(name)
    }

    pub fn noul(&self, name: &str) -> Option<f64> {
        self.answer(name)
            .and_then(|a| a.noul)
            .map(|p| p.clamp(0.0, 1.0))
    }
}

/// Structured SubQ error payload: `{"detail": {"error_type": "...", "message": "..."}}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubqErrorDetail {
    pub error_type: String,
    pub message: String,
}

/// Parses a SubQ error body (also tolerates FastAPI-style string/list details).
pub fn parse_subq_error(body: &str) -> Option<SubqErrorDetail> {
    let v: Value = serde_json::from_str(body).ok()?;
    let detail = v.get("detail")?;
    match detail {
        Value::Object(m) => Some(SubqErrorDetail {
            error_type: m
                .get("error_type")
                .and_then(Value::as_str)
                .unwrap_or("error")
                .to_string(),
            message: m
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| detail.to_string()),
        }),
        Value::String(s) => Some(SubqErrorDetail {
            error_type: "error".into(),
            message: s.clone(),
        }),
        Value::Array(items) => Some(SubqErrorDetail {
            error_type: "validation_error".into(),
            message: items
                .iter()
                .map(|i| {
                    i.get("msg")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| i.to_string())
                })
                .collect::<Vec<_>>()
                .join("; "),
        }),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// High-level decision types
// ---------------------------------------------------------------------------

/// Which execution tier should handle an utterance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentRoute {
    FastLocalCommand,
    GuideAnnotate,
    DesktopAgent,
    QuickAnswer,
}

impl IntentRoute {
    pub const ALL: [IntentRoute; 4] = [
        IntentRoute::FastLocalCommand,
        IntentRoute::GuideAnnotate,
        IntentRoute::DesktopAgent,
        IntentRoute::QuickAnswer,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            IntentRoute::FastLocalCommand => "fast_local_command",
            IntentRoute::GuideAnnotate => "guide_annotate",
            IntentRoute::DesktopAgent => "desktop_agent",
            IntentRoute::QuickAnswer => "quick_answer",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase().replace([' ', '-'], "_");
        Self::ALL.into_iter().find(|r| r.as_str() == s)
    }
}

/// Instant local command suggested by triage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FastCommandHint {
    VolumeUp,
    VolumeDown,
    VolumeMute,
    MediaPlayPause,
    MediaNext,
    MediaPrev,
    Maximize,
    Minimize,
    CloseWindow,
    SnapLeft,
    SnapRight,
    ShowDesktop,
    SwitchWindow,
    LockScreen,
    Copy,
    Paste,
    Undo,
    Redo,
    ScrollUp,
    ScrollDown,
    OpenApp,
    OpenUrl,
    None,
}

impl FastCommandHint {
    pub const ALL: [FastCommandHint; 23] = [
        FastCommandHint::VolumeUp,
        FastCommandHint::VolumeDown,
        FastCommandHint::VolumeMute,
        FastCommandHint::MediaPlayPause,
        FastCommandHint::MediaNext,
        FastCommandHint::MediaPrev,
        FastCommandHint::Maximize,
        FastCommandHint::Minimize,
        FastCommandHint::CloseWindow,
        FastCommandHint::SnapLeft,
        FastCommandHint::SnapRight,
        FastCommandHint::ShowDesktop,
        FastCommandHint::SwitchWindow,
        FastCommandHint::LockScreen,
        FastCommandHint::Copy,
        FastCommandHint::Paste,
        FastCommandHint::Undo,
        FastCommandHint::Redo,
        FastCommandHint::ScrollUp,
        FastCommandHint::ScrollDown,
        FastCommandHint::OpenApp,
        FastCommandHint::OpenUrl,
        FastCommandHint::None,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            FastCommandHint::VolumeUp => "volume_up",
            FastCommandHint::VolumeDown => "volume_down",
            FastCommandHint::VolumeMute => "volume_mute",
            FastCommandHint::MediaPlayPause => "media_play_pause",
            FastCommandHint::MediaNext => "media_next",
            FastCommandHint::MediaPrev => "media_prev",
            FastCommandHint::Maximize => "maximize",
            FastCommandHint::Minimize => "minimize",
            FastCommandHint::CloseWindow => "close_window",
            FastCommandHint::SnapLeft => "snap_left",
            FastCommandHint::SnapRight => "snap_right",
            FastCommandHint::ShowDesktop => "show_desktop",
            FastCommandHint::SwitchWindow => "switch_window",
            FastCommandHint::LockScreen => "lock_screen",
            FastCommandHint::Copy => "copy",
            FastCommandHint::Paste => "paste",
            FastCommandHint::Undo => "undo",
            FastCommandHint::Redo => "redo",
            FastCommandHint::ScrollUp => "scroll_up",
            FastCommandHint::ScrollDown => "scroll_down",
            FastCommandHint::OpenApp => "open_app",
            FastCommandHint::OpenUrl => "open_url",
            FastCommandHint::None => "none",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase().replace([' ', '-'], "_");
        Self::ALL.into_iter().find(|c| c.as_str() == s)
    }

    /// The parameter-free action for this hint. `OpenApp`, `OpenUrl` and
    /// `None` need more context and return `None`.
    pub fn to_action(self) -> Option<AgentAction> {
        let media = |command| Some(AgentAction::MediaControl { command, repeat: 1 });
        let window = |command| Some(AgentAction::WindowControl { command });
        let keys = |k: &str| {
            Some(AgentAction::PressKeys {
                keys: k.to_string(),
            })
        };
        match self {
            FastCommandHint::VolumeUp => media(MediaCommand::VolumeUp),
            FastCommandHint::VolumeDown => media(MediaCommand::VolumeDown),
            FastCommandHint::VolumeMute => media(MediaCommand::VolumeMute),
            FastCommandHint::MediaPlayPause => media(MediaCommand::PlayPause),
            FastCommandHint::MediaNext => media(MediaCommand::NextTrack),
            FastCommandHint::MediaPrev => media(MediaCommand::PreviousTrack),
            FastCommandHint::Maximize => window(WindowCommand::Maximize),
            FastCommandHint::Minimize => window(WindowCommand::Minimize),
            FastCommandHint::CloseWindow => window(WindowCommand::Close),
            FastCommandHint::SnapLeft => window(WindowCommand::SnapLeft),
            FastCommandHint::SnapRight => window(WindowCommand::SnapRight),
            FastCommandHint::ShowDesktop => window(WindowCommand::ShowDesktop),
            FastCommandHint::SwitchWindow => window(WindowCommand::SwitchNext),
            FastCommandHint::LockScreen => window(WindowCommand::LockScreen),
            FastCommandHint::Copy => keys("ctrl+c"),
            FastCommandHint::Paste => keys("ctrl+v"),
            FastCommandHint::Undo => keys("ctrl+z"),
            FastCommandHint::Redo => keys("ctrl+y"),
            FastCommandHint::ScrollUp => Some(AgentAction::Scroll {
                x: None,
                y: None,
                delta_y: 5,
                delta_x: 0,
            }),
            FastCommandHint::ScrollDown => Some(AgentAction::Scroll {
                x: None,
                y: None,
                delta_y: -5,
                delta_x: 0,
            }),
            FastCommandHint::OpenApp | FastCommandHint::OpenUrl | FastCommandHint::None => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TriageDecision {
    pub route: IntentRoute,
    pub route_confidence: f64,
    pub fast_command: FastCommandHint,
    pub fast_command_confidence: f64,
    pub needs_screenshot: bool,
    pub needs_screenshot_prob: f64,
    pub needs_ui_tree: bool,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RiskAssessment {
    pub require_confirmation: bool,
    pub confirm_prob: f64,
    pub risk_level: RiskLevel,
    pub reason: String,
    pub elapsed_ms: u64,
}

/// Probability threshold for boolean `noul` decisions.
pub const NOUL_THRESHOLD: f64 = 0.5;

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct SubqClient {
    cfg: DecisionConfig,
    http: reqwest::Client,
    endpoint: String,
}

impl SubqClient {
    pub fn new(cfg: DecisionConfig) -> Result<Self, AiError> {
        if cfg.api_key.trim().is_empty() {
            return Err(AiError::MissingApiKey(PROVIDER));
        }
        let endpoint = join_url(&cfg.base_url, "systemone")?;
        // Never follow redirects automatically so 307/308 cannot replay screenshots to another origin.
        let http = http::build_client_no_redirects(cfg.timeout_secs)?;
        Ok(Self {
            cfg,
            http,
            endpoint,
        })
    }

    pub fn config(&self) -> &DecisionConfig {
        &self.cfg
    }

    /// Serializes a request into the exact `/systemone` wire payload.
    pub fn build_payload(&self, req: &SystemOneRequest) -> Result<Value, AiError> {
        let mut v = serde_json::to_value(req)?;
        if req.model.trim().is_empty() {
            v["model"] = Value::String(self.cfg.model.clone());
        }
        Ok(v)
    }

    async fn decide_once(&self, body: &Value) -> Result<SystemOneResponse, AiError> {
        let resp = self
            .http
            .post(&self.endpoint)
            .bearer_auth(&self.cfg.api_key)
            .json(body)
            .send()
            .await
            .map_err(AiError::from_reqwest)?;
        let text = match http::read_response(PROVIDER, resp).await {
            Ok(t) => t,
            Err(AiError::HttpStatus {
                provider,
                status,
                body,
                retry_after_ms,
            }) => {
                let body = match parse_subq_error(&body) {
                    Some(d) => format!("{}: {}", d.error_type, d.message),
                    None => body,
                };
                return Err(AiError::HttpStatus {
                    provider,
                    status,
                    body,
                    retry_after_ms,
                });
            }
            Err(e) => return Err(e),
        };
        serde_json::from_str::<SystemOneResponse>(&text)
            .map_err(|e| AiError::Parse(format!("invalid SubQ response: {e}")))
    }

    /// Sends a raw decision request (retrying transient 429/5xx failures).
    pub async fn decide(&self, req: &SystemOneRequest) -> Result<SystemOneResponse, AiError> {
        let started = Instant::now();
        let body = self.build_payload(req)?;
        let mut resp = http::with_retry(PROVIDER, || self.decide_once(&body)).await?;
        resp.elapsed_ms = started.elapsed().as_millis() as u64;
        Ok(resp)
    }

    /// Classifies an utterance into an execution tier in one batched call.
    pub async fn triage_command(
        &self,
        utterance: &str,
        active_window: Option<&str>,
        open_windows: &[String],
    ) -> Result<TriageDecision, AiError> {
        let commands: Vec<&str> = FastCommandHint::ALL.iter().map(|c| c.as_str()).collect();
        let req = SystemOneRequest::new(json!({
            "task": "Route a spoken/typed command for Skysurf, a Windows desktop AI assistant.",
            "utterance": utterance,
            "active_window": active_window,
            "open_windows": open_windows,
        }))
        .question(
            "route",
            Question::choice_with_descriptions(
                "Which execution tier should handle the user's command?",
                &[
                    (
                        "fast_local_command",
                        Some("Single instant OS action: volume, media keys, window management, copy/paste/undo, scrolling, or opening a single app/URL"),
                    ),
                    (
                        "guide_annotate",
                        Some("User asks where something is or how to do something and wants on-screen visual pointers/annotations rather than the agent clicking"),
                    ),
                    (
                        "desktop_agent",
                        Some("Multi-step computer task requiring looking at the screen and operating apps"),
                    ),
                    (
                        "quick_answer",
                        Some("Pure question answerable concisely in text without clicking or operating apps"),
                    ),
                ],
            ),
        )
        .question(
            "fast_command",
            Question::choice(
                "If the utterance maps to exactly one instant local command, pick it; otherwise pick none.",
                &commands,
            ),
        )
        .question(
            "needs_screenshot",
            Question::noul(
                "Does fulfilling this utterance require looking at the current screen contents?",
            ),
        )
        .question(
            "needs_ui_tree",
            Question::noul(
                "Does fulfilling this utterance require locating or interacting with specific UI controls in the active window?",
            ),
        );

        let resp = self.decide(&req).await?;
        let route_ans = resp
            .answer("route")
            .ok_or_else(|| AiError::Parse("SubQ triage response missing `route`".into()))?;
        let route = route_ans
            .choice
            .as_deref()
            .and_then(IntentRoute::parse)
            .unwrap_or(IntentRoute::DesktopAgent);
        let route_confidence = route_ans.choice_confidence();

        let (fast_command, fast_command_confidence) = match resp.answer("fast_command") {
            Some(a) => (
                a.choice
                    .as_deref()
                    .and_then(FastCommandHint::parse)
                    .unwrap_or(FastCommandHint::None),
                a.choice_confidence(),
            ),
            None => (FastCommandHint::None, 0.0),
        };

        // Missing probabilities default to "yes" so the agent still gets context.
        let needs_screenshot_prob = resp.noul("needs_screenshot").unwrap_or(1.0);
        let needs_ui_tree_prob = resp.noul("needs_ui_tree").unwrap_or(1.0);

        Ok(TriageDecision {
            route,
            route_confidence,
            fast_command,
            fast_command_confidence,
            needs_screenshot: needs_screenshot_prob >= NOUL_THRESHOLD,
            needs_screenshot_prob,
            needs_ui_tree: needs_ui_tree_prob >= NOUL_THRESHOLD,
            elapsed_ms: resp.elapsed_ms,
        })
    }

    /// Pre-action safety gate: should the user confirm `action` first?
    pub async fn assess_action_risk(
        &self,
        user_goal: &str,
        action: &AgentAction,
        screenshot_jpeg_base64: Option<&str>,
    ) -> Result<RiskAssessment, AiError> {
        let mut req = SystemOneRequest::new(json!({
            "task": "Safety review of the next action a Windows desktop AI agent is about to perform for the user.",
            "user_goal": user_goal,
            "proposed_action": action,
            "action_summary": action.hud_label(),
            "mutates_desktop": action.mutates_desktop(),
        }))
        .question(
            "require_confirmation",
            Question::noul(
                "Should the agent pause and ask the user to confirm before performing the proposed action? \
                 Answer yes for irreversible or externally visible effects (deleting files or data, sending \
                 messages or email, purchases or payments, submitting forms, closing unsaved work, system/shell \
                 commands, changing security settings) unless the user's goal explicitly and unambiguously requested it.",
            ),
        )
        .question(
            "risk_severity",
            Question::score(
                "How severe is the potential harm if the proposed action is wrong or unintended?",
                &RISK_SEVERITY_LEVELS,
            ),
        );
        if let Some(b64) = screenshot_jpeg_base64.filter(|s| !s.trim().is_empty()) {
            req = req.image(SubqImage::jpeg(b64));
        }

        let resp = self.decide(&req).await?;
        // Missing confirmation probability → be conservative.
        let confirm_prob = resp.noul("require_confirmation").unwrap_or(1.0);
        let (risk_level, risk_detail) = match resp.answer("risk_severity") {
            Some(a) => risk_level_from_answer(a),
            None => (RiskLevel::High, "risk severity unavailable".to_string()),
        };
        let require_confirmation = confirm_prob >= NOUL_THRESHOLD || risk_level == RiskLevel::High;
        let reason = format!(
            "{}: {} (confirm p={:.2})",
            action.hud_label(),
            risk_detail,
            confirm_prob
        );
        Ok(RiskAssessment {
            require_confirmation,
            confirm_prob,
            risk_level,
            reason,
            elapsed_ms: resp.elapsed_ms,
        })
    }

    /// Multimodal check whether the screenshot shows the goal is achieved.
    /// Returns `(completed, probability, elapsed_ms)`.
    pub async fn verify_goal_completed(
        &self,
        user_goal: &str,
        last_action_summary: &str,
        screenshot_jpeg_base64: &str,
    ) -> Result<(bool, f64, u64), AiError> {
        let req = SystemOneRequest::new(json!({
            "task": "Verify whether a Windows desktop AI agent has finished the user's request.",
            "user_goal": user_goal,
            "last_action": last_action_summary,
        }))
        .image(SubqImage::jpeg(screenshot_jpeg_base64))
        .question(
            "goal_completed",
            Question::noul(
                "Based on the screenshot, has the user's goal been fully achieved and is visible on screen?",
            ),
        );
        let resp = self.decide(&req).await?;
        let p = resp
            .noul("goal_completed")
            .ok_or_else(|| AiError::Parse("SubQ response missing `goal_completed`".into()))?;
        Ok((p >= NOUL_THRESHOLD, p, resp.elapsed_ms))
    }
}

fn level_index_to_risk(idx: usize) -> RiskLevel {
    match idx {
        0 => RiskLevel::Safe,
        1 => RiskLevel::Caution,
        _ => RiskLevel::High,
    }
}

/// Maps a label like "Moderate state change" back to its level index.
fn label_to_level(label: &str) -> Option<usize> {
    let l = label.trim().to_ascii_lowercase();
    RISK_SEVERITY_LEVELS
        .iter()
        .position(|lvl| lvl.to_ascii_lowercase() == l)
        .or_else(|| {
            if l.starts_with("high") {
                Some(2)
            } else if l.starts_with("moderate") {
                Some(1)
            } else if l.starts_with("safe") {
                Some(0)
            } else {
                None
            }
        })
}

/// Maps a key from `probabilities`/`legend` to a level index.
fn key_to_level(a: &Answer, key: &str) -> Option<usize> {
    if let Some(label) = a.legend.get(key) {
        if let Some(i) = label_to_level(label) {
            return Some(i);
        }
    }
    if let Some(i) = label_to_level(key) {
        return Some(i);
    }
    let n: f64 = key.trim().parse().ok()?;
    let one_based = !a.probabilities.contains_key("0") && !a.legend.contains_key("0");
    let idx = if one_based { n - 1.0 } else { n };
    (idx >= 0.0).then(|| (idx.round() as usize).min(RISK_SEVERITY_LEVELS.len() - 1))
}

/// Interprets a `risk_severity` score answer. Prefers the probability argmax
/// (resolved through `legend`, breaking ties conservatively toward the highest risk level),
/// then a legend match on the score, then treats the score as a 0-based level index.
fn risk_level_from_answer(a: &Answer) -> (RiskLevel, String) {
    let max_prob = a
        .probabilities
        .values()
        .copied()
        .filter(|p| p.is_finite())
        .fold(f64::NEG_INFINITY, f64::max);
    if max_prob.is_finite() {
        let tied_max_level = a
            .probabilities
            .iter()
            .filter(|(_, p)| p.is_finite() && (**p - max_prob).abs() <= 1e-12)
            .filter_map(|(key, _)| key_to_level(a, key))
            .max();
        if let Some(i) = tied_max_level {
            return (
                level_index_to_risk(i),
                format!("{} (p={:.2})", RISK_SEVERITY_LEVELS[i], max_prob),
            );
        }
    }
    if let Some(score) = a.score.filter(|s| s.is_finite()) {
        let formatted = if score.fract() == 0.0 {
            format!("{}", score as i64)
        } else {
            score.to_string()
        };
        let idx = if a.legend.contains_key(&formatted) {
            key_to_level(a, &formatted)
        } else {
            None
        };
        let idx = idx.unwrap_or_else(|| {
            // SubQ Snap scores are 0-indexed over the N levels (e.g. 0.0..=2.0 for 3 levels).
            (score
                .round()
                .clamp(0.0, (RISK_SEVERITY_LEVELS.len() - 1) as f64)) as usize
        });
        let conf = a
            .confidence
            .map(|c| format!(", confidence {c:.2}"))
            .unwrap_or_default();
        return (
            level_index_to_risk(idx),
            format!("{} (score {score:.2}{conf})", RISK_SEVERITY_LEVELS[idx]),
        );
    }
    (RiskLevel::High, "risk severity unparseable".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{MockHttp, MockResponse};
    use skysurf_core::MouseButton;

    fn cfg(base: &str) -> DecisionConfig {
        DecisionConfig {
            base_url: base.to_string(),
            api_key: "sq-test-key".into(),
            model: "subq-snap-1.3".into(),
            timeout_secs: 5,
            ..DecisionConfig::default()
        }
    }

    #[test]
    fn missing_key() {
        let mut c = cfg("http://x");
        c.api_key.clear();
        assert!(matches!(
            SubqClient::new(c),
            Err(AiError::MissingApiKey("SubQ"))
        ));
    }

    #[test]
    fn payload_shape_is_exact() {
        let client = SubqClient::new(cfg("https://api.subq.ai/v1")).unwrap();
        assert_eq!(client.endpoint, "https://api.subq.ai/v1/systemone");
        let req = SystemOneRequest::new(json!({"a": 1}))
            .image(SubqImage::jpeg("data:image/jpeg;base64,QUJD"))
            .question("q1", Question::noul("Is it?"))
            .question("q2", Question::choice("Pick", &["x", "y"]));
        let p = client.build_payload(&req).unwrap();
        assert_eq!(
            p,
            json!({
                "model": "subq-snap-1.3",
                "state": {"a": 1},
                "images": [{"mediaType": "image/jpeg", "base64": "QUJD"}],
                "store": false,
                "questions": {
                    "q1": {"type": "noul", "instructions": "Is it?"},
                    "q2": {"type": "choice", "instructions": "Pick", "criteria": {"x": null, "y": null}}
                }
            })
        );
        // Images omitted when empty; explicit model respected.
        let mut req = SystemOneRequest::new(json!({})).question("q", Question::noul("?"));
        req.model = "subq-snap-1.2".into();
        let p = client.build_payload(&req).unwrap();
        assert!(p.get("images").is_none());
        assert_eq!(p["model"], "subq-snap-1.2");
    }

    #[test]
    fn parses_all_answer_types() {
        let body = json!({
            "answers": {
                "n": {"noul": 0.83},
                "c": {"choice": "b", "confidence": 0.7, "probabilities": {"a": 0.2, "b": 0.7, "c": 0.1}},
                "s": {"score": 2.0, "confidence": 0.66, "probabilities": {"1": 0.1, "2": 0.66, "3": 0.24},
                      "legend": {"1": "Safe reversible navigation", "2": "Moderate state change", "3": "High risk: delete, send, purchase, or system command"}}
            },
            "id": "ignored"
        });
        let r: SystemOneResponse = serde_json::from_value(body).unwrap();
        assert_eq!(r.noul("n"), Some(0.83));
        let c = r.answer("c").unwrap();
        assert_eq!(c.choice.as_deref(), Some("b"));
        assert_eq!(c.choice_confidence(), 0.7);
        assert_eq!(c.probabilities["a"], 0.2);
        let s = r.answer("s").unwrap();
        assert_eq!(s.score, Some(2.0));
        assert_eq!(s.legend["3"], RISK_SEVERITY_LEVELS[2]);
        assert_eq!(risk_level_from_answer(s).0, RiskLevel::Caution);
    }

    #[test]
    fn risk_level_interpretation_variants() {
        let mk = |score: Option<f64>, probs: &[(&str, f64)], legend: &[(&str, &str)]| Answer {
            score,
            probabilities: probs.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            legend: legend
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            ..Answer::default()
        };
        // Probabilities keyed by label.
        let a = mk(
            None,
            &[
                (RISK_SEVERITY_LEVELS[2], 0.9),
                (RISK_SEVERITY_LEVELS[0], 0.1),
            ],
            &[],
        );
        assert_eq!(risk_level_from_answer(&a).0, RiskLevel::High);
        // Zero-based numeric keys.
        let a = mk(None, &[("0", 0.8), ("1", 0.1), ("2", 0.1)], &[]);
        assert_eq!(risk_level_from_answer(&a).0, RiskLevel::Safe);
        // One-based numeric keys.
        let a = mk(None, &[("1", 0.1), ("3", 0.9)], &[]);
        assert_eq!(risk_level_from_answer(&a).0, RiskLevel::High);
        // Score only, SubQ 0-indexed (0.0..=2.0 for 3 levels).
        assert_eq!(
            risk_level_from_answer(&mk(Some(0.1), &[], &[])).0,
            RiskLevel::Safe
        );
        assert_eq!(
            risk_level_from_answer(&mk(Some(1.0), &[], &[])).0,
            RiskLevel::Caution
        );
        assert_eq!(
            risk_level_from_answer(&mk(Some(1.86), &[], &[])).0,
            RiskLevel::High
        );
        assert_eq!(
            risk_level_from_answer(&mk(Some(2.0), &[], &[])).0,
            RiskLevel::High
        );
        // Score resolved through legend.
        let a = mk(Some(1.0), &[], &[("1", "Safe reversible navigation")]);
        assert_eq!(risk_level_from_answer(&a).0, RiskLevel::Safe);
        // Ties resolve conservatively toward the higher risk level regardless of HashMap order.
        let tied = mk(
            None,
            &[
                (RISK_SEVERITY_LEVELS[0], 0.5),
                (RISK_SEVERITY_LEVELS[2], 0.5),
            ],
            &[],
        );
        assert_eq!(risk_level_from_answer(&tied).0, RiskLevel::High);
        // Nothing usable → conservative.
        assert_eq!(
            risk_level_from_answer(&Answer::default()).0,
            RiskLevel::High
        );
    }

    #[test]
    fn parses_error_details() {
        let d = parse_subq_error(r#"{"detail":{"error_type":"invalid_request","message":"questions must not be empty"}}"#).unwrap();
        assert_eq!(d.error_type, "invalid_request");
        assert_eq!(d.message, "questions must not be empty");
        let d = parse_subq_error(r#"{"detail":"Not authenticated"}"#).unwrap();
        assert_eq!(d.message, "Not authenticated");
        let d = parse_subq_error(r#"{"detail":[{"msg":"field required"},{"msg":"bad type"}]}"#)
            .unwrap();
        assert_eq!(d.message, "field required; bad type");
        assert!(parse_subq_error("oops").is_none());
    }

    #[test]
    fn route_and_hint_parsing() {
        for r in IntentRoute::ALL {
            assert_eq!(IntentRoute::parse(r.as_str()), Some(r));
        }
        assert_eq!(
            IntentRoute::parse("Desktop Agent"),
            Some(IntentRoute::DesktopAgent)
        );
        for c in FastCommandHint::ALL {
            assert_eq!(FastCommandHint::parse(c.as_str()), Some(c));
        }
        assert_eq!(FastCommandHint::parse("bogus"), None);
        assert_eq!(
            FastCommandHint::VolumeUp.to_action(),
            Some(AgentAction::MediaControl {
                command: MediaCommand::VolumeUp,
                repeat: 1
            })
        );
        assert_eq!(
            FastCommandHint::Copy.to_action(),
            Some(AgentAction::PressKeys {
                keys: "ctrl+c".into()
            })
        );
        assert_eq!(FastCommandHint::OpenApp.to_action(), None);
        // Serde names match as_str.
        for c in FastCommandHint::ALL {
            assert_eq!(serde_json::to_value(c).unwrap(), json!(c.as_str()));
        }
    }

    #[tokio::test]
    async fn triage_batches_four_questions() {
        let server = MockHttp::start(|_r, _i| {
            MockResponse::json(
                200,
                json!({
                    "answers": {
                        "route": {"choice": "fast_local_command", "confidence": 0.94,
                                  "probabilities": {"fast_local_command": 0.94, "desktop_agent": 0.04, "guide_annotate": 0.01, "quick_answer": 0.01}},
                        "fast_command": {"choice": "volume_up", "confidence": 0.91, "probabilities": {"volume_up": 0.91, "none": 0.09}},
                        "needs_screenshot": {"noul": 0.04},
                        "needs_ui_tree": {"noul": 0.61}
                    }
                })
                .to_string(),
            )
        })
        .await;
        let client = SubqClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        let d = client
            .triage_command(
                "turn it up a bit",
                Some("Spotify Premium"),
                &["Spotify Premium".into(), "Inbox - Outlook".into()],
            )
            .await
            .unwrap();
        assert_eq!(d.route, IntentRoute::FastLocalCommand);
        assert_eq!(d.route_confidence, 0.94);
        assert_eq!(d.fast_command, FastCommandHint::VolumeUp);
        assert_eq!(d.fast_command_confidence, 0.91);
        assert!(!d.needs_screenshot);
        assert_eq!(d.needs_screenshot_prob, 0.04);
        assert!(d.needs_ui_tree);

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let req = &reqs[0];
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/v1/systemone");
        assert_eq!(req.header("authorization"), Some("Bearer sq-test-key"));
        assert!(req
            .header("content-type")
            .unwrap()
            .starts_with("application/json"));
        let body = req.json();
        assert_eq!(body["model"], "subq-snap-1.3");
        assert!(body.get("images").is_none());
        assert_eq!(body["state"]["utterance"], "turn it up a bit");
        assert_eq!(body["state"]["active_window"], "Spotify Premium");
        assert_eq!(body["state"]["open_windows"][1], "Inbox - Outlook");
        let q = body["questions"].as_object().unwrap();
        assert_eq!(q.len(), 4);
        assert_eq!(q["route"]["type"], "choice");
        let route_crit = q["route"]["criteria"].as_object().unwrap();
        assert_eq!(route_crit.len(), 4);
        assert!(route_crit.contains_key("fast_local_command"));
        assert!(route_crit.contains_key("guide_annotate"));
        assert!(route_crit.contains_key("desktop_agent"));
        assert!(route_crit.contains_key("quick_answer"));
        assert_eq!(q["fast_command"]["type"], "choice");
        let cmd_crit = q["fast_command"]["criteria"].as_object().unwrap();
        assert_eq!(cmd_crit.len(), 23);
        assert!(cmd_crit.contains_key("none"));
        assert_eq!(q["needs_screenshot"]["type"], "noul");
        assert_eq!(q["needs_ui_tree"]["type"], "noul");
    }

    #[tokio::test]
    async fn triage_tolerates_unknown_choices() {
        let server = MockHttp::start(|_r, _i| {
            MockResponse::json(
                200,
                json!({"answers": {"route": {"choice": "something_new", "probabilities": {"something_new": 0.5}},
                                   "fast_command": {"choice": "teleport"}}})
                .to_string(),
            )
        })
        .await;
        let client = SubqClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        let d = client.triage_command("x", None, &[]).await.unwrap();
        assert_eq!(d.route, IntentRoute::DesktopAgent);
        assert_eq!(d.route_confidence, 0.5);
        assert_eq!(d.fast_command, FastCommandHint::None);
        assert!(d.needs_screenshot && d.needs_ui_tree);
        assert_eq!(
            server.requests()[0].json()["state"]["active_window"],
            Value::Null
        );
    }

    #[tokio::test]
    async fn risk_assessment_attaches_raw_base64_image() {
        let server = MockHttp::start(|_r, _i| {
            MockResponse::json(
                200,
                json!({
                    "answers": {
                        "require_confirmation": {"noul": 0.92},
                        "risk_severity": {"score": 3.0, "confidence": 0.88,
                            "probabilities": {"1": 0.02, "2": 0.10, "3": 0.88},
                            "legend": {"1": "Safe reversible navigation", "2": "Moderate state change", "3": "High risk: delete, send, purchase, or system command"}}
                    }
                })
                .to_string(),
            )
        })
        .await;
        let client = SubqClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        let action = AgentAction::Click {
            x: 900.0,
            y: 950.0,
            button: MouseButton::Left,
            clicks: 1,
            label: Some("Send".into()),
        };
        let r = client
            .assess_action_risk("email Bob the report", &action, Some("/9j/4AAQSkZJRg=="))
            .await
            .unwrap();
        assert!(r.require_confirmation);
        assert_eq!(r.confirm_prob, 0.92);
        assert_eq!(r.risk_level, RiskLevel::High);
        assert!(r.reason.contains("Send"), "{}", r.reason);
        assert!(r.reason.contains("High risk"), "{}", r.reason);

        let body = server.requests()[0].json();
        assert_eq!(
            body["images"],
            json!([{"mediaType": "image/jpeg", "base64": "/9j/4AAQSkZJRg=="}])
        );
        assert!(!body.to_string().contains("data:image"));
        assert_eq!(body["state"]["user_goal"], "email Bob the report");
        assert_eq!(body["state"]["proposed_action"]["action"], "click");
        assert_eq!(body["state"]["proposed_action"]["label"], "Send");
        assert_eq!(body["state"]["mutates_desktop"], true);
        let q = &body["questions"];
        assert_eq!(q["require_confirmation"]["type"], "noul");
        assert_eq!(q["risk_severity"]["type"], "score");
        assert_eq!(q["risk_severity"]["criteria"], json!(RISK_SEVERITY_LEVELS));
    }

    #[tokio::test]
    async fn risk_assessment_safe_without_image() {
        let server = MockHttp::start(|_r, _i| {
            MockResponse::json(
                200,
                json!({"answers": {
                    "require_confirmation": {"noul": 0.03},
                    "risk_severity": {"score": 1.0, "probabilities": {"1": 0.95, "2": 0.04, "3": 0.01}}
                }})
                .to_string(),
            )
        })
        .await;
        let client = SubqClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        let r = client
            .assess_action_risk(
                "scroll down",
                &AgentAction::Scroll {
                    x: None,
                    y: None,
                    delta_y: -5,
                    delta_x: 0,
                },
                None,
            )
            .await
            .unwrap();
        assert!(!r.require_confirmation);
        assert_eq!(r.risk_level, RiskLevel::Safe);
        assert!(server.requests()[0].json().get("images").is_none());
    }

    #[tokio::test]
    async fn verify_goal_completed_is_multimodal_noul() {
        let server = MockHttp::start(|_r, _i| {
            MockResponse::json(
                200,
                json!({"answers": {"goal_completed": {"noul": 0.77}}}).to_string(),
            )
        })
        .await;
        let client = SubqClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        let (done, p, _ms) = client
            .verify_goal_completed("open notepad", "Opening notepad", "QUJD")
            .await
            .unwrap();
        assert!(done);
        assert_eq!(p, 0.77);
        let body = server.requests()[0].json();
        assert_eq!(body["images"][0]["base64"], "QUJD");
        assert_eq!(body["images"][0]["mediaType"], "image/jpeg");
        assert_eq!(body["questions"]["goal_completed"]["type"], "noul");
        assert_eq!(body["questions"].as_object().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn detail_errors_are_surfaced_and_not_retried() {
        let server = MockHttp::start(|_r, _i| {
            MockResponse::json(
                401,
                r#"{"detail":{"error_type":"authentication_error","message":"Invalid API key"}}"#
                    .into(),
            )
        })
        .await;
        let client = SubqClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        let err = client.triage_command("x", None, &[]).await.unwrap_err();
        match &err {
            AiError::HttpStatus {
                provider,
                status,
                body,
                ..
            } => {
                assert_eq!(*provider, "SubQ");
                assert_eq!(*status, 401);
                assert_eq!(body, "authentication_error: Invalid API key");
            }
            other => panic!("{other:?}"),
        }
        assert!(!err.is_retryable());
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn retries_rate_limits() {
        let server = MockHttp::start(|_r, i| {
            if i == 0 {
                MockResponse::json(
                    429,
                    r#"{"detail":{"error_type":"rate_limit","message":"slow down"}}"#.into(),
                )
                .header("retry-after-ms", "5")
            } else {
                MockResponse::json(
                    200,
                    json!({"answers": {"goal_completed": {"noul": 0.2}}}).to_string(),
                )
            }
        })
        .await;
        let client = SubqClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        let (done, p, _) = client
            .verify_goal_completed("g", "a", "QUJD")
            .await
            .unwrap();
        assert!(!done);
        assert_eq!(p, 0.2);
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn malformed_response_is_parse_error() {
        let server = MockHttp::start(|_r, _i| MockResponse::json(200, "[1,2,3]".into())).await;
        let client = SubqClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        let err = client
            .decide(&SystemOneRequest::new(json!({})))
            .await
            .unwrap_err();
        assert!(matches!(err, AiError::Parse(_)));
    }
}
