//! Experiential Labs DeepSeek V4.1 Flash client (OpenAI Chat Completions
//! compatible) with vision input, parallel tool calling, retry/backoff and an
//! automatic vision-unsupported fallback.

use crate::error::AiError;
use crate::http::{self, join_url};
use serde_json::{json, Map, Value};
use skysurf_core::{LlmConfig, ScreenFrame};
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Instant;

const PROVIDER: &str = "Experiential Labs";

/// Note substituted for image parts when no vision-capable model is available.
pub const VISION_UNAVAILABLE_NOTE: &str =
    "[Vision unavailable on this model; rely on UI Automation tree]";

/// Vision routing learned at runtime (avoids repeating a failing request).
const VISION_UNKNOWN: u8 = 0;
const VISION_USE_FALLBACK: u8 = 1;
const VISION_STRIP: u8 = 2;

// ---------------------------------------------------------------------------
// Message types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRole {
    System,
    User,
    Assistant,
    Tool,
}

impl ChatRole {
    pub fn as_str(self) -> &'static str {
        match self {
            ChatRole::System => "system",
            ChatRole::User => "user",
            ChatRole::Assistant => "assistant",
            ChatRole::Tool => "tool",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ContentPart {
    Text(String),
    /// `url` is a `data:image/jpeg;base64,...` URI (or an https URL).
    /// `detail` is the OpenAI image detail hint (`"low"`, `"high"`, `"auto"`).
    ImageDataUri {
        url: String,
        detail: Option<String>,
    },
}

impl ContentPart {
    pub fn text(text: impl Into<String>) -> Self {
        ContentPart::Text(text.into())
    }

    /// Image part from raw JPEG base64 (without the `data:` prefix).
    pub fn jpeg_base64(base64: &str, detail: Option<&str>) -> Self {
        ContentPart::ImageDataUri {
            url: format!("data:image/jpeg;base64,{base64}"),
            detail: detail.map(str::to_string),
        }
    }

    /// Image part from a captured screen frame.
    pub fn from_frame(frame: &ScreenFrame, detail: Option<&str>) -> Self {
        ContentPart::ImageDataUri {
            url: frame.to_data_uri(),
            detail: detail.map(str::to_string),
        }
    }

    pub fn is_image(&self) -> bool {
        matches!(self, ContentPart::ImageDataUri { .. })
    }

    fn to_json(&self) -> Value {
        match self {
            ContentPart::Text(t) => json!({ "type": "text", "text": t }),
            ContentPart::ImageDataUri { url, detail } => {
                let mut image = Map::new();
                image.insert("url".into(), Value::String(url.clone()));
                if let Some(d) = detail {
                    image.insert("detail".into(), Value::String(d.clone()));
                }
                json!({ "type": "image_url", "image_url": image })
            }
        }
    }
}

/// A tool call requested by the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallRequest {
    pub id: String,
    pub name: String,
    /// Raw JSON arguments string, as produced by the model.
    pub arguments: String,
}

impl ToolCallRequest {
    /// Parses this call into a Skysurf action.
    pub fn to_action(&self) -> Result<skysurf_core::AgentAction, AiError> {
        crate::tools::parse_tool_call_to_action(&self.name, &self.arguments)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: Vec<ContentPart>,
    /// Assistant-only: tool calls emitted on this turn.
    pub tool_calls: Vec<ToolCallRequest>,
    /// Tool-only: id of the call this result answers.
    pub tool_call_id: Option<String>,
    /// Tool-only: name of the tool that produced this result.
    pub name: Option<String>,
    /// Assistant-only: DeepSeek thinking trace, echoed back on tool-call turns.
    pub reasoning_content: Option<String>,
}

impl ChatMessage {
    fn base(role: ChatRole, content: Vec<ContentPart>) -> Self {
        Self {
            role,
            content,
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        }
    }

    pub fn system(text: impl Into<String>) -> Self {
        Self::base(ChatRole::System, vec![ContentPart::Text(text.into())])
    }

    pub fn user_text(text: impl Into<String>) -> Self {
        Self::base(ChatRole::User, vec![ContentPart::Text(text.into())])
    }

    pub fn user_multimodal(parts: Vec<ContentPart>) -> Self {
        Self::base(ChatRole::User, parts)
    }

    pub fn assistant(content: Option<String>, tool_calls: Vec<ToolCallRequest>) -> Self {
        let content = content
            .filter(|c| !c.is_empty())
            .map(|c| vec![ContentPart::Text(c)])
            .unwrap_or_default();
        Self {
            tool_calls,
            ..Self::base(ChatRole::Assistant, content)
        }
    }

    pub fn tool_result(
        tool_call_id: impl Into<String>,
        name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            tool_call_id: Some(tool_call_id.into()),
            name: Some(name.into()),
            ..Self::base(ChatRole::Tool, vec![ContentPart::Text(content.into())])
        }
    }

    /// Attaches the model's reasoning trace (for assistant tool-call turns).
    pub fn with_reasoning(mut self, reasoning: Option<String>) -> Self {
        self.reasoning_content = reasoning.filter(|r| !r.is_empty());
        self
    }

    /// Builds the assistant message to append to history from a response.
    pub fn from_response(resp: &LlmResponse) -> Self {
        Self::assistant(resp.content.clone(), resp.tool_calls.clone())
            .with_reasoning(resp.reasoning_content.clone())
    }

    pub fn has_images(&self) -> bool {
        self.content.iter().any(ContentPart::is_image)
    }

    /// Concatenated text content.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|p| match p {
                ContentPart::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Copy with every image replaced by [`VISION_UNAVAILABLE_NOTE`].
    fn without_images(&self) -> Self {
        let mut out = self.clone();
        if !self.has_images() {
            return out;
        }
        let mut parts: Vec<ContentPart> = Vec::with_capacity(self.content.len());
        let mut noted = false;
        for p in &self.content {
            match p {
                ContentPart::Text(_) => parts.push(p.clone()),
                ContentPart::ImageDataUri { .. } if !noted => {
                    parts.push(ContentPart::Text(VISION_UNAVAILABLE_NOTE.to_string()));
                    noted = true;
                }
                ContentPart::ImageDataUri { .. } => {}
            }
        }
        out.content = parts;
        out
    }

    /// OpenAI Chat Completions wire format.
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("role".into(), Value::String(self.role.as_str().into()));

        let content = if self.content.is_empty() {
            Value::Null
        } else if self.has_images() {
            Value::Array(self.content.iter().map(ContentPart::to_json).collect())
        } else {
            Value::String(self.text())
        };
        match self.role {
            // Assistant turns with only tool calls carry `content: null`.
            ChatRole::Assistant => {
                m.insert("content".into(), content);
            }
            _ => {
                let c = if content.is_null() {
                    Value::String(String::new())
                } else {
                    content
                };
                m.insert("content".into(), c);
            }
        }
        if let Some(r) = &self.reasoning_content {
            m.insert("reasoning_content".into(), Value::String(r.clone()));
        }
        if !self.tool_calls.is_empty() {
            let calls: Vec<Value> = self
                .tool_calls
                .iter()
                .map(|c| {
                    json!({
                        "id": c.id,
                        "type": "function",
                        "function": { "name": c.name, "arguments": c.arguments },
                    })
                })
                .collect();
            m.insert("tool_calls".into(), Value::Array(calls));
        }
        if let Some(id) = &self.tool_call_id {
            m.insert("tool_call_id".into(), Value::String(id.clone()));
        }
        if let Some(n) = &self.name {
            m.insert("name".into(), Value::String(n.clone()));
        }
        Value::Object(m)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct LlmResponse {
    pub content: Option<String>,
    pub reasoning_content: Option<String>,
    pub tool_calls: Vec<ToolCallRequest>,
    pub model_used: String,
    pub usage: Option<TokenUsage>,
    pub elapsed_ms: u64,
    pub finish_reason: Option<String>,
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Reusable, connection-pooled Experiential Labs client. Cheap to share via `Arc`.
#[derive(Debug)]
pub struct ExperientialClient {
    cfg: LlmConfig,
    http: reqwest::Client,
    endpoint: String,
    vision_mode: AtomicU8,
}

impl ExperientialClient {
    pub fn new(cfg: LlmConfig) -> Result<Self, AiError> {
        if cfg.api_key.trim().is_empty() {
            return Err(AiError::MissingApiKey(PROVIDER));
        }
        let endpoint = join_url(&cfg.base_url, "chat/completions")?;
        let http = http::build_client(cfg.timeout_secs)?;
        Ok(Self {
            cfg,
            http,
            endpoint,
            vision_mode: AtomicU8::new(VISION_UNKNOWN),
        })
    }

    pub fn config(&self) -> &LlmConfig {
        &self.cfg
    }

    fn fallback_model(&self) -> Option<&str> {
        let fb = self.cfg.vision_fallback_model.trim();
        (!fb.is_empty() && fb != self.cfg.model.trim()).then_some(fb)
    }

    /// Builds the JSON request body (exposed for diagnostics and tests).
    pub fn build_payload(
        &self,
        model: &str,
        messages: &[ChatMessage],
        tools: &[Value],
        allow_parallel_tool_calls: bool,
    ) -> Value {
        let mut body = Map::new();
        body.insert("model".into(), Value::String(model.to_string()));
        body.insert(
            "messages".into(),
            Value::Array(messages.iter().map(ChatMessage::to_json).collect()),
        );
        if !tools.is_empty() {
            body.insert("tools".into(), Value::Array(tools.to_vec()));
            body.insert("tool_choice".into(), Value::String("auto".into()));
            body.insert(
                "parallel_tool_calls".into(),
                Value::Bool(allow_parallel_tool_calls),
            );
        }
        body.insert("max_tokens".into(), json!(self.cfg.max_tokens.max(1)));
        let effort = self.cfg.reasoning_effort.trim().to_ascii_lowercase();
        if matches!(effort.as_str(), "none" | "low" | "high" | "max") {
            body.insert("reasoning_effort".into(), Value::String(effort.clone()));
            if effort == "none" {
                body.insert("thinking".into(), json!({ "type": "disabled" }));
            }
        }
        Value::Object(body)
    }

    async fn send_once(&self, body: &Value) -> Result<LlmResponse, AiError> {
        let text = http::post_json(
            &self.http,
            PROVIDER,
            &self.endpoint,
            &self.cfg.api_key,
            body,
        )
        .await?;
        parse_chat_response(&text)
    }

    async fn send_with_retry(
        &self,
        model: &str,
        messages: &[ChatMessage],
        tools: &[Value],
        parallel: bool,
    ) -> Result<LlmResponse, AiError> {
        let body = self.build_payload(model, messages, tools, parallel);
        let mut resp = http::with_retry(PROVIDER, || self.send_once(&body)).await?;
        if resp.model_used.is_empty() {
            resp.model_used = model.to_string();
        }
        Ok(resp)
    }

    /// Sends a chat completion. When images are rejected by the configured model,
    /// transparently retries on `vision_fallback_model`, and failing that strips
    /// images and continues with a text-only note.
    pub async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[Value],
        allow_parallel_tool_calls: bool,
    ) -> Result<LlmResponse, AiError> {
        let started = Instant::now();
        let has_images = messages.iter().any(ChatMessage::has_images);
        let primary = self.cfg.model.trim().to_string();

        let mode = if has_images {
            self.vision_mode.load(Ordering::Relaxed)
        } else {
            VISION_UNKNOWN
        };

        let result = match mode {
            VISION_USE_FALLBACK if self.fallback_model().is_some() => {
                let fb = self.fallback_model().unwrap_or(&primary).to_string();
                self.complete_on_fallback(&fb, &primary, messages, tools, allow_parallel_tool_calls)
                    .await
            }
            VISION_STRIP | VISION_USE_FALLBACK => {
                self.complete_stripped(&primary, messages, tools, allow_parallel_tool_calls)
                    .await
            }
            _ => {
                match self
                    .send_with_retry(&primary, messages, tools, allow_parallel_tool_calls)
                    .await
                {
                    Err(err) if has_images && is_vision_unsupported_error(&err) => {
                        tracing::warn!(model = %primary, error = %err, "model rejected image input");
                        match self.fallback_model().map(str::to_string) {
                            Some(fb) => {
                                let _ = self.vision_mode.compare_exchange(
                                    VISION_UNKNOWN,
                                    VISION_USE_FALLBACK,
                                    Ordering::Relaxed,
                                    Ordering::Relaxed,
                                );
                                self.complete_on_fallback(
                                    &fb,
                                    &primary,
                                    messages,
                                    tools,
                                    allow_parallel_tool_calls,
                                )
                                .await
                            }
                            None => {
                                self.vision_mode.store(VISION_STRIP, Ordering::Relaxed);
                                self.complete_stripped(
                                    &primary,
                                    messages,
                                    tools,
                                    allow_parallel_tool_calls,
                                )
                                .await
                            }
                        }
                    }
                    other => other,
                }
            }
        };

        result.map(|mut r| {
            r.elapsed_ms = started.elapsed().as_millis() as u64;
            r
        })
    }

    async fn complete_on_fallback(
        &self,
        fallback: &str,
        primary: &str,
        messages: &[ChatMessage],
        tools: &[Value],
        parallel: bool,
    ) -> Result<LlmResponse, AiError> {
        tracing::info!(fallback, "retrying with vision fallback model");
        match self
            .send_with_retry(fallback, messages, tools, parallel)
            .await
        {
            Err(err) if is_vision_unsupported_error(&err) => {
                tracing::warn!(model = %fallback, error = %err, "fallback model also rejected images");
                self.vision_mode.store(VISION_STRIP, Ordering::Relaxed);
                self.complete_stripped(primary, messages, tools, parallel)
                    .await
            }
            other => other,
        }
    }

    async fn complete_stripped(
        &self,
        model: &str,
        messages: &[ChatMessage],
        tools: &[Value],
        parallel: bool,
    ) -> Result<LlmResponse, AiError> {
        let stripped: Vec<ChatMessage> = messages.iter().map(ChatMessage::without_images).collect();
        match self
            .send_with_retry(model, &stripped, tools, parallel)
            .await
        {
            Err(err) if is_vision_unsupported_error(&err) => Err(AiError::VisionNotSupported {
                model: model.to_string(),
                detail: err.to_string(),
            }),
            other => other,
        }
    }

    /// Verifies the API key and connectivity.
    /// For Vercel AI Gateway (`ai-gateway.vercel.sh`), probes authenticated `GET /v1/credits`
    /// because `/v1/models` is public and does not validate keys. For other gateways, uses
    /// `GET /models` only for model discovery and always confirms API key authentication
    /// with a 1-token completion probe.
    pub async fn health_check(&self) -> Result<String, AiError> {
        let started = Instant::now();
        let is_vercel = reqwest::Url::parse(self.cfg.base_url.trim())
            .ok()
            .and_then(|u| {
                u.host_str()
                    .map(|h| h.eq_ignore_ascii_case("ai-gateway.vercel.sh"))
            })
            .unwrap_or(false);
        if is_vercel {
            let credits_url = join_url(&self.cfg.base_url, "credits")?;
            let resp = self
                .http
                .get(&credits_url)
                .bearer_auth(&self.cfg.api_key)
                .send()
                .await
                .map_err(AiError::from_reqwest)?;
            let body = http::read_response("Vercel AI Gateway", resp).await?;
            let ms = started.elapsed().as_millis();
            let balance = serde_json::from_str::<Value>(&body).ok().and_then(|v| {
                v.get("balance")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        v.get("balance")
                            .and_then(Value::as_f64)
                            .map(|n| format!("{n:.2}"))
                    })
            });
            return Ok(match balance {
                Some(b) => format!(
                    "Vercel AI Gateway OK (Token Pass / credits balance: ${b}, model `{}`) ({ms} ms)",
                    self.cfg.model
                ),
                None => format!(
                    "Vercel AI Gateway OK: API key accepted for `{}` ({ms} ms)",
                    self.cfg.model
                ),
            });
        }

        // Probe /models for optional catalog discovery (and fast 401/403 detection),
        // but never treat a 200 catalog response alone as proof of API key validity.
        let url = join_url(&self.cfg.base_url, "models")?;
        let models_result = async {
            let resp = self
                .http
                .get(&url)
                .bearer_auth(&self.cfg.api_key)
                .send()
                .await
                .map_err(AiError::from_reqwest)?;
            http::read_response(PROVIDER, resp).await
        }
        .await;

        let catalog_note = match models_result {
            Ok(body) => {
                let ids: Vec<String> = serde_json::from_str::<Value>(&body)
                    .ok()
                    .and_then(|v| v.get("data").and_then(Value::as_array).cloned())
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
                    .collect();
                if ids.is_empty() {
                    None
                } else if ids.iter().any(|id| id == &self.cfg.model) {
                    Some(format!("listed among {} models", ids.len()))
                } else {
                    Some(format!("not listed among {} catalog models", ids.len()))
                }
            }
            Err(
                err @ AiError::HttpStatus {
                    status: 401 | 403, ..
                },
            ) => return Err(err),
            Err(_) => None,
        };

        let mut body = self.build_payload(
            &self.cfg.model,
            &[ChatMessage::user_text("ping")],
            &[],
            false,
        );
        if let Some(obj) = body.as_object_mut() {
            obj.insert("max_tokens".into(), json!(1));
        }
        let resp = self.send_once(&body).await?;
        let model_name = if resp.model_used.is_empty() {
            &self.cfg.model
        } else {
            &resp.model_used
        };
        let ms = started.elapsed().as_millis();
        Ok(match catalog_note {
            Some(note) => format!("{PROVIDER} OK: `{model_name}` responded ({note}) ({ms} ms)"),
            None => format!("{PROVIDER} OK: `{model_name}` responded ({ms} ms)"),
        })
    }
}

/// True when an HTTP 400/422 body indicates image input is not supported.
pub fn is_vision_unsupported_error(err: &AiError) -> bool {
    match err {
        AiError::VisionNotSupported { .. } => true,
        AiError::HttpStatus {
            status: 400 | 422,
            body,
            ..
        } => body_mentions_vision_unsupported(body),
        _ => false,
    }
}

fn body_mentions_vision_unsupported(body: &str) -> bool {
    let b = body.to_ascii_lowercase();
    // Corrupt/malformed image payloads are transient input errors, not missing vision capability.
    let payload_data_error = [
        "corrupt",
        "cannot decode",
        "could not decode",
        "failed to decode",
        "malformed",
        "truncated",
        "too large",
        "exceeds maximum",
        "invalid base64",
        "invalid jpeg",
        "invalid png",
        "invalid image data",
        "invalid image:",
        "bad image",
    ]
    .iter()
    .any(|k| b.contains(k));
    if payload_data_error {
        return false;
    }
    let topic = [
        "image",
        "vision",
        "multimodal",
        "multi-modal",
        "multi_modal",
    ]
    .iter()
    .any(|k| b.contains(k));
    let capability_rejected = [
        "not support",
        "unsupported",
        "doesn't support",
        "does not support",
        "no support",
        "not allowed",
        "not available",
        "not enabled",
        "cannot read image",
        "can't read image",
        "cannot accept image",
        "can't accept image",
        "cannot process image",
        "can't process image",
        "unknown variant",
        "text-only",
        "text only",
        "only text",
        "only supports text",
    ]
    .iter()
    .any(|k| b.contains(k));
    topic && capability_rejected
}

fn opt_nonempty_str(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Array(parts) => {
            let joined: String = parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str).or_else(|| p.as_str()))
                .collect::<Vec<_>>()
                .join("");
            (!joined.is_empty()).then_some(joined)
        }
        _ => None,
    }
}

/// Parses an OpenAI-compatible chat completion body.
pub fn parse_chat_response(body: &str) -> Result<LlmResponse, AiError> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| AiError::Parse(format!("invalid chat completion JSON: {e}")))?;
    if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
        let msg = err
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| err.to_string());
        return Err(AiError::Parse(format!("provider error: {msg}")));
    }
    let choice = v
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .ok_or_else(|| AiError::Parse("chat completion has no choices".into()))?;
    let msg = choice
        .get("message")
        .filter(|m| m.is_object())
        .ok_or_else(|| AiError::Parse("chat completion choice has no message object".into()))?;

    let mut tool_calls = Vec::new();
    if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
        for (i, call) in calls.iter().enumerate() {
            let func = call.get("function").unwrap_or(call);
            let Some(name) = func.get("name").and_then(Value::as_str) else {
                continue;
            };
            let arguments = match func.get("arguments") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Null) | None => "{}".to_string(),
                Some(other) => other.to_string(),
            };
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("call_{i}"));
            tool_calls.push(ToolCallRequest {
                id,
                name: name.to_string(),
                arguments,
            });
        }
    }

    let usage = match v.get("usage").filter(|u| u.is_object()) {
        Some(u) => {
            let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
            let prompt = n("prompt_tokens");
            let completion = n("completion_tokens");
            let total = match u.get("total_tokens").and_then(Value::as_u64) {
                Some(t) => t,
                None => prompt
                    .checked_add(completion)
                    .ok_or_else(|| AiError::Parse("token usage total overflow".into()))?,
            };
            Some(TokenUsage {
                prompt_tokens: prompt,
                completion_tokens: completion,
                total_tokens: total,
            })
        }
        None => None,
    };

    Ok(LlmResponse {
        content: opt_nonempty_str(msg.get("content")),
        reasoning_content: opt_nonempty_str(
            msg.get("reasoning_content")
                .or_else(|| msg.get("reasoning")),
        ),
        tool_calls,
        model_used: v
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        usage,
        elapsed_ms: 0,
        finish_reason: choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{MockHttp, MockResponse};
    use skysurf_core::{AgentAction, MouseButton};

    fn cfg(base_url: &str) -> LlmConfig {
        LlmConfig {
            base_url: base_url.to_string(),
            api_key: "sk-test-123".to_string(),
            model: "deepseek-v4.1-flash-1214".to_string(),
            vision_fallback_model: "deepseek-v4.1-flash-1214".to_string(),
            reasoning_effort: "low".to_string(),
            max_tokens: 321,
            timeout_secs: 5,
            ..LlmConfig::default()
        }
    }

    fn ok_body(model: &str) -> String {
        json!({
            "id": "chatcmpl-1",
            "model": model,
            "choices": [{
                "index": 0,
                "finish_reason": "stop",
                "message": { "role": "assistant", "content": "ok" }
            }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12 }
        })
        .to_string()
    }

    fn vision_error() -> MockResponse {
        MockResponse::json(
            400,
            json!({"error": {"message": "This model does not support image input (image_url)", "type": "invalid_request_error"}})
                .to_string(),
        )
    }

    fn screenshot_messages() -> Vec<ChatMessage> {
        vec![
            ChatMessage::system("You are Skysurf."),
            ChatMessage::user_multimodal(vec![
                ContentPart::text("Open notepad"),
                ContentPart::jpeg_base64("QUJD", Some("low")),
            ]),
        ]
    }

    #[test]
    fn missing_key_is_rejected() {
        let mut c = cfg("http://127.0.0.1:1");
        c.api_key = "  ".into();
        assert!(matches!(
            ExperientialClient::new(c),
            Err(AiError::MissingApiKey(_))
        ));
    }

    #[test]
    fn message_wire_format() {
        let sys = ChatMessage::system("s").to_json();
        assert_eq!(sys, json!({"role": "system", "content": "s"}));

        let mm = screenshot_messages()[1].to_json();
        assert_eq!(
            mm["content"][0],
            json!({"type": "text", "text": "Open notepad"})
        );
        assert_eq!(
            mm["content"][1],
            json!({"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,QUJD", "detail": "low"}})
        );

        let asst = ChatMessage::assistant(
            None,
            vec![ToolCallRequest {
                id: "c1".into(),
                name: "click".into(),
                arguments: "{}".into(),
            }],
        )
        .with_reasoning(Some("thinking".into()))
        .to_json();
        assert_eq!(asst["content"], Value::Null);
        assert_eq!(asst["reasoning_content"], "thinking");
        assert_eq!(asst["tool_calls"][0]["type"], "function");
        assert_eq!(asst["tool_calls"][0]["function"]["name"], "click");

        let tool = ChatMessage::tool_result("c1", "click", "clicked").to_json();
        assert_eq!(
            tool,
            json!({"role": "tool", "content": "clicked", "tool_call_id": "c1", "name": "click"})
        );
    }

    #[test]
    fn strips_images_with_single_note() {
        let msg = ChatMessage::user_multimodal(vec![
            ContentPart::text("look"),
            ContentPart::jpeg_base64("A", None),
            ContentPart::jpeg_base64("B", None),
        ]);
        let s = msg.without_images();
        assert!(!s.has_images());
        assert_eq!(s.text(), format!("look\n{VISION_UNAVAILABLE_NOTE}"));
        assert_eq!(s.to_json()["content"], Value::String(s.text()));
    }

    #[test]
    fn vision_error_detection() {
        let mk = |status, body: &str| AiError::HttpStatus {
            provider: "p",
            status,
            body: body.into(),
            retry_after_ms: None,
        };
        assert!(is_vision_unsupported_error(&mk(
            400,
            "Model does not support image input"
        )));
        assert!(is_vision_unsupported_error(&mk(
            422,
            "unknown variant `image_url`, expected `text`"
        )));
        assert!(is_vision_unsupported_error(&mk(
            400,
            "Vision is not enabled for this model"
        )));
        assert!(!is_vision_unsupported_error(&mk(
            400,
            "max_tokens too large"
        )));
        assert!(!is_vision_unsupported_error(&mk(
            400,
            "Invalid image: corrupt JPEG"
        )));
        assert!(!is_vision_unsupported_error(&mk(
            500,
            "image not supported"
        )));
        assert!(!is_vision_unsupported_error(&mk(401, "invalid api key")));
    }

    #[test]
    fn payload_reasoning_effort_variants() {
        let base = cfg("https://x.example/v1");
        for (effort, expect_effort, expect_thinking) in [
            ("none", Some("none"), true),
            ("low", Some("low"), false),
            ("HIGH", Some("high"), false),
            ("max", Some("max"), false),
            ("medium", None, false),
            ("", None, false),
        ] {
            let mut c = base.clone();
            c.reasoning_effort = effort.into();
            let client = ExperientialClient::new(c).unwrap();
            let p = client.build_payload("m", &[ChatMessage::user_text("hi")], &[], true);
            assert_eq!(
                p.get("reasoning_effort").and_then(Value::as_str),
                expect_effort,
                "{effort}"
            );
            assert_eq!(p.get("thinking").is_some(), expect_thinking, "{effort}");
            if expect_thinking {
                assert_eq!(p["thinking"], json!({"type": "disabled"}));
            }
            // No tools → no tool fields.
            assert!(p.get("tools").is_none());
            assert!(p.get("tool_choice").is_none());
            assert!(p.get("parallel_tool_calls").is_none());
            assert_eq!(p["max_tokens"], 321);
        }
    }

    #[test]
    fn parses_loose_responses() {
        let body = json!({
            "choices": [{
                "message": {
                    "content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}],
                    "tool_calls": [
                        {"function": {"name": "wait", "arguments": {"ms": 100}}},
                        {"id": "", "function": {"name": "done"}},
                        {"id": "x", "function": {"arguments": "{}"}}
                    ]
                }
            }]
        })
        .to_string();
        let r = parse_chat_response(&body).unwrap();
        assert_eq!(r.content.as_deref(), Some("ab"));
        assert_eq!(r.tool_calls.len(), 2);
        assert_eq!(r.tool_calls[0].id, "call_0");
        assert_eq!(r.tool_calls[0].arguments, r#"{"ms":100}"#);
        assert_eq!(r.tool_calls[1].id, "call_1");
        assert_eq!(r.tool_calls[1].arguments, "{}");
        assert!(r.usage.is_none());
        assert!(parse_chat_response(r#"{"choices": []}"#).is_err());
        assert!(parse_chat_response(r#"{"choices": [{"message": null}]}"#).is_err());
        assert!(parse_chat_response("not json").is_err());
        assert!(parse_chat_response(r#"{"error": {"message": "boom"}}"#).is_err());
        // Explicit total_tokens succeeds even when prompt + completion would overflow u64.
        let explicit_total = json!({
            "choices": [{"message": {"content": "ok"}}],
            "usage": {"prompt_tokens": u64::MAX, "completion_tokens": 1, "total_tokens": 42}
        })
        .to_string();
        assert_eq!(
            parse_chat_response(&explicit_total)
                .unwrap()
                .usage
                .unwrap()
                .total_tokens,
            42
        );
        // Missing total_tokens returns parse error on overflow instead of panicking.
        let overflow_total = json!({
            "choices": [{"message": {"content": "ok"}}],
            "usage": {"prompt_tokens": u64::MAX, "completion_tokens": 1}
        })
        .to_string();
        assert!(parse_chat_response(&overflow_total).is_err());
    }

    #[tokio::test]
    async fn sends_auth_vision_payload_and_parses_parallel_tool_calls() {
        let response = json!({
            "id": "chatcmpl-42",
            "model": "deepseek-v4.1-flash-1214",
            "choices": [{
                "index": 0,
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "reasoning_content": "User wants notepad; open it then wait.",
                    "tool_calls": [
                        {"id": "call_a", "type": "function", "function": {"name": "open_app", "arguments": "{\"name_or_path\":\"notepad\"}"}},
                        {"id": "call_b", "type": "function", "function": {"name": "click", "arguments": "{\"x\":\"500\",\"y\":250,\"label\":\"Text area\"}"}}
                    ]
                }
            }],
            "usage": {"prompt_tokens": 1200, "completion_tokens": 40, "total_tokens": 1240}
        })
        .to_string();
        let server =
            MockHttp::start(move |_req, _i| MockResponse::json(200, response.clone())).await;
        let mut c = cfg(&format!("{}/v1/", server.base_url()));
        c.reasoning_effort = "none".into();
        let client = ExperientialClient::new(c).unwrap();
        let tools = crate::tools::all_tool_definitions(false);

        let resp = client
            .complete(&screenshot_messages(), &tools, true)
            .await
            .unwrap();

        // Response parsing.
        assert_eq!(resp.model_used, "deepseek-v4.1-flash-1214");
        assert_eq!(resp.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(resp.content, None);
        assert_eq!(
            resp.reasoning_content.as_deref(),
            Some("User wants notepad; open it then wait.")
        );
        assert_eq!(
            resp.usage,
            Some(TokenUsage {
                prompt_tokens: 1200,
                completion_tokens: 40,
                total_tokens: 1240
            })
        );
        assert_eq!(resp.tool_calls.len(), 2);
        assert_eq!(resp.tool_calls[0].id, "call_a");
        assert_eq!(
            resp.tool_calls[0].to_action().unwrap(),
            AgentAction::OpenApp {
                name_or_path: "notepad".into(),
                args: vec![]
            }
        );
        assert_eq!(
            resp.tool_calls[1].to_action().unwrap(),
            AgentAction::Click {
                x: 500.0,
                y: 250.0,
                button: MouseButton::Left,
                clicks: 1,
                label: Some("Text area".into())
            }
        );

        // Request verification.
        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let req = &reqs[0];
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/v1/chat/completions");
        assert_eq!(req.header("authorization"), Some("Bearer sk-test-123"));
        assert!(req
            .header("content-type")
            .unwrap()
            .starts_with("application/json"));
        let body = req.json();
        assert_eq!(body["model"], "deepseek-v4.1-flash-1214");
        assert_eq!(body["tool_choice"], "auto");
        assert_eq!(body["parallel_tool_calls"], true);
        assert_eq!(body["max_tokens"], 321);
        assert_eq!(body["reasoning_effort"], "none");
        assert_eq!(body["thinking"], json!({"type": "disabled"}));
        assert_eq!(body["tools"].as_array().unwrap().len(), tools.len());
        assert_eq!(
            body["messages"][0],
            json!({"role": "system", "content": "You are Skysurf."})
        );
        let img = &body["messages"][1]["content"][1];
        assert_eq!(img["type"], "image_url");
        assert_eq!(img["image_url"]["url"], "data:image/jpeg;base64,QUJD");
        assert_eq!(img["image_url"]["detail"], "low");
    }

    #[tokio::test]
    async fn reasoning_effort_low_does_not_disable_thinking_on_wire() {
        let server = MockHttp::start(|_r, _i| MockResponse::json(200, ok_body("m"))).await;
        let client = ExperientialClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        let resp = client
            .complete(
                &[ChatMessage::user_text("hi")],
                &crate::tools::guide_tool_definitions(),
                false,
            )
            .await
            .unwrap();
        assert_eq!(resp.content.as_deref(), Some("ok"));
        let body = server.requests()[0].json();
        assert_eq!(body["reasoning_effort"], "low");
        assert!(body.get("thinking").is_none());
        assert_eq!(body["parallel_tool_calls"], false);
    }

    #[tokio::test]
    async fn falls_back_to_vision_model_when_images_unsupported() {
        let server = MockHttp::start(|req, _i| {
            let body = req.json();
            if body["model"] == "deepseek-v4.1-flash-1214-uncensored-fast"
                && body.to_string().contains("image_url")
            {
                vision_error()
            } else {
                MockResponse::json(200, ok_body(body["model"].as_str().unwrap()))
            }
        })
        .await;
        let mut c = cfg(&format!("{}/v1", server.base_url()));
        c.model = "deepseek-v4.1-flash-1214-uncensored-fast".into();
        c.vision_fallback_model = "deepseek-v4.1-flash-1214".into();
        let client = ExperientialClient::new(c).unwrap();

        let resp = client
            .complete(&screenshot_messages(), &[], true)
            .await
            .unwrap();
        assert_eq!(resp.model_used, "deepseek-v4.1-flash-1214");

        let reqs = server.requests();
        assert_eq!(
            reqs.len(),
            2,
            "primary attempt + exactly one fallback attempt"
        );
        assert_eq!(
            reqs[0].json()["model"],
            "deepseek-v4.1-flash-1214-uncensored-fast"
        );
        assert_eq!(reqs[1].json()["model"], "deepseek-v4.1-flash-1214");
        // Fallback keeps the image.
        assert_eq!(
            reqs[1].json()["messages"][1]["content"][1]["type"],
            "image_url"
        );

        // Subsequent image turns go straight to the fallback model.
        client
            .complete(&screenshot_messages(), &[], true)
            .await
            .unwrap();
        let reqs = server.requests();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[2].json()["model"], "deepseek-v4.1-flash-1214");

        // Text-only turns still use the fast primary model.
        let r = client
            .complete(&[ChatMessage::user_text("hi")], &[], true)
            .await
            .unwrap();
        assert_eq!(r.model_used, "deepseek-v4.1-flash-1214-uncensored-fast");
    }

    #[tokio::test]
    async fn strips_images_when_no_fallback_configured() {
        let server = MockHttp::start(|req, _i| {
            let body = req.json();
            let has_image = body.to_string().contains("image_url");
            if has_image {
                vision_error()
            } else {
                MockResponse::json(200, ok_body(body["model"].as_str().unwrap()))
            }
        })
        .await;
        let mut c = cfg(&format!("{}/v1", server.base_url()));
        c.model = "deepseek-v4.1-flash-uncensored".into();
        c.vision_fallback_model = String::new();
        let client = ExperientialClient::new(c).unwrap();

        let resp = client
            .complete(&screenshot_messages(), &[], true)
            .await
            .unwrap();
        assert_eq!(resp.model_used, "deepseek-v4.1-flash-uncensored");
        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        let retried = reqs[1].json();
        assert_eq!(retried["model"], "deepseek-v4.1-flash-uncensored");
        assert_eq!(
            retried["messages"][1]["content"],
            Value::String(format!("Open notepad\n{VISION_UNAVAILABLE_NOTE}"))
        );
    }

    #[tokio::test]
    async fn strips_images_when_fallback_also_lacks_vision() {
        let server = MockHttp::start(|req, _i| {
            let body = req.json();
            if body.to_string().contains("image_url") {
                vision_error()
            } else {
                MockResponse::json(200, ok_body(body["model"].as_str().unwrap()))
            }
        })
        .await;
        let mut c = cfg(&format!("{}/v1", server.base_url()));
        c.model = "a".into();
        c.vision_fallback_model = "b".into();
        let client = ExperientialClient::new(c).unwrap();
        let resp = client
            .complete(&screenshot_messages(), &[], false)
            .await
            .unwrap();
        assert_eq!(resp.model_used, "a");
        let models: Vec<String> = server
            .requests()
            .iter()
            .map(|r| r.json()["model"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(models, ["a", "b", "a"]);
    }

    #[tokio::test]
    async fn same_fallback_model_does_not_loop() {
        // model == fallback → skip fallback, strip images directly.
        let server = MockHttp::start(|req, _i| {
            if req.json().to_string().contains("image_url") {
                vision_error()
            } else {
                MockResponse::json(200, ok_body("m"))
            }
        })
        .await;
        let client = ExperientialClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        client
            .complete(&screenshot_messages(), &[], false)
            .await
            .unwrap();
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn non_vision_400_is_not_retried() {
        let server = MockHttp::start(|_r, _i| {
            MockResponse::json(
                400,
                r#"{"error":{"message":"max_tokens is too large"}}"#.into(),
            )
        })
        .await;
        let client = ExperientialClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        let err = client
            .complete(&screenshot_messages(), &[], false)
            .await
            .unwrap_err();
        assert!(matches!(err, AiError::HttpStatus { status: 400, .. }));
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn retries_transient_errors_honouring_retry_after() {
        let server = MockHttp::start(|_r, i| match i {
            0 => MockResponse::json(429, r#"{"error":"rate limited"}"#.into())
                .header("retry-after-ms", "10"),
            1 => MockResponse::json(503, "overloaded".into()).header("retry-after", "0"),
            _ => MockResponse::json(200, ok_body("m")),
        })
        .await;
        let client = ExperientialClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        let resp = client
            .complete(&[ChatMessage::user_text("hi")], &[], false)
            .await
            .unwrap();
        assert_eq!(resp.content.as_deref(), Some("ok"));
        assert_eq!(server.requests().len(), 3);
    }

    #[tokio::test]
    async fn gives_up_after_two_retries() {
        let server = MockHttp::start(|_r, _i| {
            MockResponse::json(500, "boom".into()).header("retry-after-ms", "1")
        })
        .await;
        let client = ExperientialClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        let err = client
            .complete(&[ChatMessage::user_text("hi")], &[], false)
            .await
            .unwrap_err();
        assert!(matches!(err, AiError::HttpStatus { status: 500, .. }));
        assert_eq!(server.requests().len(), 3);
    }

    #[tokio::test]
    async fn health_check_uses_models_endpoint() {
        let server = MockHttp::start(|req, _i| {
            if req.path.ends_with("/models") {
                MockResponse::json(
                    200,
                    json!({"data": [{"id": "deepseek-v4.1-flash-1214"}, {"id": "other"}]})
                        .to_string(),
                )
            } else if req.path.ends_with("/chat/completions") {
                MockResponse::json(200, ok_body("deepseek-v4.1-flash-1214"))
            } else {
                MockResponse::json(500, "unexpected".into())
            }
        })
        .await;
        let client = ExperientialClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        let msg = client.health_check().await.unwrap();
        assert!(msg.contains("listed among 2 models"), "{msg}");
        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].method, "GET");
        assert_eq!(reqs[0].path, "/v1/models");
        assert_eq!(reqs[1].method, "POST");
        assert_eq!(reqs[1].path, "/v1/chat/completions");
        assert_eq!(reqs[1].header("authorization"), Some("Bearer sk-test-123"));
    }

    #[tokio::test]
    async fn health_check_rejects_public_models_when_completion_auth_fails() {
        let server = MockHttp::start(|req, _i| {
            if req.path.ends_with("/models") {
                MockResponse::json(200, json!({"data": []}).to_string())
            } else {
                MockResponse::json(401, r#"{"error":"invalid api key"}"#.into())
            }
        })
        .await;
        let client = ExperientialClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        let err = client.health_check().await.unwrap_err();
        assert!(matches!(err, AiError::HttpStatus { status: 401, .. }));
    }

    #[tokio::test]
    async fn health_check_falls_back_to_tiny_completion() {
        let server = MockHttp::start(|req, _i| {
            if req.path.ends_with("/models") {
                MockResponse::json(404, "not found".into())
            } else {
                MockResponse::json(200, ok_body("deepseek-v4.1-flash-1214"))
            }
        })
        .await;
        let client = ExperientialClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        let msg = client.health_check().await.unwrap();
        assert!(msg.contains("responded"), "{msg}");
        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[1].json()["max_tokens"], 1);
    }

    #[tokio::test]
    async fn health_check_reports_bad_key() {
        let server = MockHttp::start(|_r, _i| MockResponse::json(401, "invalid key".into())).await;
        let client = ExperientialClient::new(cfg(&format!("{}/v1", server.base_url()))).unwrap();
        let err = client.health_check().await.unwrap_err();
        assert!(matches!(err, AiError::HttpStatus { status: 401, .. }));
        assert_eq!(server.requests().len(), 1);
    }
}
