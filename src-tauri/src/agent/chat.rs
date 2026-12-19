//! OpenAI-compatible Chat Completions provider (Vercel AI Gateway, OpenRouter, OpenAI, ...).

use super::{interjection_text, truncate, ModelTurn, Observation, ToolCall, ToolResult};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::time::Duration;

/// How many screenshots stay in the history; older ones become a text placeholder.
const KEEP_IMAGES: usize = 3;

pub struct ChatSession {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    model: String,
    reasoning_effort: String,
    tools: Value,
    messages: Vec<Value>,
    /// Some gateways reject `reasoning_content` on replayed assistant messages.
    strip_reasoning: bool,
}

impl ChatSession {
    pub fn new(
        base_url: &str,
        api_key: &str,
        model: &str,
        reasoning_effort: &str,
        system: String,
        specs: &[(&str, &str, Value)],
    ) -> Self {
        let tools = Value::Array(
            specs
                .iter()
                .map(|(name, desc, params)| {
                    json!({"type": "function", "function": {"name": name, "description": desc, "parameters": params}})
                })
                .collect(),
        );
        Self {
            http: http_client(),
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.trim().to_string(),
            model: model.trim().to_string(),
            reasoning_effort: reasoning_effort.trim().to_string(),
            tools,
            messages: vec![json!({"role": "system", "content": system})],
            strip_reasoning: false,
        }
    }

    fn observation_parts(obs: &Observation, prefix: Option<String>) -> Vec<Value> {
        let mut text = prefix.map(|p| p + "\n\n").unwrap_or_default();
        text.push_str(&obs.caption());
        vec![
            json!({"type": "text", "text": text}),
            json!({"type": "image_url", "image_url": {"url": obs.shot.data_url()}}),
        ]
    }

    pub fn add_user(&mut self, text: &str, obs: Option<&Observation>) {
        let content = match obs {
            Some(o) => Value::Array(Self::observation_parts(o, Some(text.to_string()))),
            None => Value::String(text.to_string()),
        };
        self.messages
            .push(json!({"role": "user", "content": content}));
        self.prune_images();
    }

    pub fn add_results(
        &mut self,
        results: &[ToolResult],
        obs: Option<&Observation>,
        interjections: &[String],
    ) {
        let mut extra_images = Vec::new();
        for r in results {
            let text = if r.is_error {
                format!("Error: {}", r.text)
            } else {
                r.text.clone()
            };
            self.messages
                .push(json!({"role": "tool", "tool_call_id": r.call_id, "content": text}));
            if let Some(img) = &r.image {
                extra_images.push(img.clone());
            }
        }
        let note = interjection_text(interjections);
        if obs.is_some() || !extra_images.is_empty() || note.is_some() {
            let mut parts = Vec::new();
            for img in &extra_images {
                parts.push(json!({"type": "text", "text": "Zoomed view you requested:"}));
                parts.push(json!({"type": "image_url", "image_url": {"url": img.data_url()}}));
            }
            match obs {
                Some(o) => parts.extend(Self::observation_parts(o, note)),
                None => {
                    if let Some(n) = note {
                        parts.push(json!({"type": "text", "text": n}));
                    }
                }
            }
            self.messages
                .push(json!({"role": "user", "content": parts}));
        }
        self.prune_images();
    }

    fn prune_images(&mut self) {
        let mut seen = 0usize;
        for msg in self.messages.iter_mut().rev() {
            let Some(parts) = msg.get_mut("content").and_then(|c| c.as_array_mut()) else {
                continue;
            };
            for part in parts.iter_mut().rev() {
                if part.get("type").and_then(|t| t.as_str()) == Some("image_url") {
                    seen += 1;
                    if seen > KEEP_IMAGES {
                        *part = json!({"type": "text", "text": "[earlier screenshot omitted]"});
                    }
                }
            }
        }
    }

    fn request_body(&self) -> Value {
        let messages: Vec<Value> = if self.strip_reasoning {
            self.messages
                .iter()
                .map(|m| {
                    let mut m = m.clone();
                    if let Some(o) = m.as_object_mut() {
                        o.remove("reasoning_content");
                    }
                    m
                })
                .collect()
        } else {
            self.messages.clone()
        };
        let mut body = json!({
            "model": self.model,
            "messages": messages,
            "tools": self.tools,
            "tool_choice": "auto",
            "max_tokens": 4096,
            "stream": false,
        });
        if !self.reasoning_effort.is_empty() {
            body["reasoning_effort"] = json!(self.reasoning_effort);
        }
        body
    }

    pub async fn next(&mut self) -> Result<ModelTurn> {
        if self.api_key.is_empty() {
            bail!("No API key yet. Open Skysurf → Settings and paste your AI Gateway key.");
        }
        let url = format!("{}/chat/completions", self.base_url);
        let mut attempt = 0;
        let resp: Value = loop {
            attempt += 1;
            let res = self
                .http
                .post(&url)
                .bearer_auth(&self.api_key)
                .json(&self.request_body())
                .send()
                .await;
            match res {
                Ok(r) => {
                    let status = r.status();
                    let retry_after = r
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.parse::<u64>().ok());
                    let text = r.text().await.unwrap_or_default();
                    if status.is_success() {
                        match serde_json::from_str::<Value>(&text) {
                            Ok(v) if v.get("error").is_none() => break v,
                            Ok(v) => {
                                if attempt < 3 {
                                    tokio::time::sleep(Duration::from_secs(attempt)).await;
                                    continue;
                                }
                                bail!("Model error: {}", error_message(&v).unwrap_or(text));
                            }
                            Err(_) => bail!(
                                "Unexpected response from the AI gateway: {}",
                                truncate(&text, 300)
                            ),
                        }
                    }
                    let detail = serde_json::from_str::<Value>(&text)
                        .ok()
                        .and_then(|v| error_message(&v))
                        .unwrap_or_else(|| truncate(&text, 300));
                    match status.as_u16() {
                        401 | 403 => bail!("The AI Gateway rejected the API key ({detail}). Check it in Settings."),
                        404 => bail!("Model \"{}\" was not found ({detail}). Pick another model in Settings.", self.model),
                        400 if !self.strip_reasoning && self.messages.iter().any(|m| m.get("reasoning_content").is_some()) => {
                            self.strip_reasoning = true;
                            continue;
                        }
                        429 | 500..=599 if attempt < 4 => {
                            let wait = retry_after.unwrap_or(attempt * 2).min(20);
                            tokio::time::sleep(Duration::from_secs(wait)).await;
                            continue;
                        }
                        402 => bail!("The AI Gateway says your credits are used up ({detail})."),
                        _ => bail!("AI request failed ({status}): {detail}"),
                    }
                }
                Err(e) if attempt < 4 && (e.is_timeout() || e.is_connect() || e.is_request()) => {
                    tokio::time::sleep(Duration::from_secs(attempt)).await;
                    continue;
                }
                Err(e) => bail!("Could not reach the AI Gateway: {e}"),
            }
        };

        let msg = resp
            .pointer("/choices/0/message")
            .cloned()
            .ok_or_else(|| anyhow!("The model returned no message"))?;
        let text = match msg.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join(""),
            _ => String::new(),
        };
        let reasoning = msg
            .get("reasoning_content")
            .or_else(|| msg.get("reasoning"))
            .and_then(|r| r.as_str())
            .unwrap_or("")
            .to_string();
        let mut calls = Vec::new();
        let mut stored_calls = Vec::new();
        if let Some(tcs) = msg.get("tool_calls").and_then(|t| t.as_array()) {
            for (i, tc) in tcs.iter().enumerate() {
                let id = tc
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("call_{}_{}", self.messages.len(), i));
                let name = tc
                    .pointer("/function/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let raw_args = tc
                    .pointer("/function/arguments")
                    .cloned()
                    .unwrap_or(Value::Null);
                let (args, args_str) = match raw_args {
                    Value::String(s) => (parse_args(&s), s),
                    Value::Null => (json!({}), "{}".to_string()),
                    other => (other.clone(), other.to_string()),
                };
                stored_calls.push(json!({"id": id, "type": "function", "function": {"name": name, "arguments": args_str}}));
                calls.push(ToolCall { id, name, args });
            }
        }
        let mut stored = json!({"role": "assistant", "content": if text.is_empty() { Value::Null } else { Value::String(text.clone()) }});
        if !stored_calls.is_empty() {
            stored["tool_calls"] = Value::Array(stored_calls);
        }
        if let Some(rc) = msg.get("reasoning_content").filter(|v| v.is_string()) {
            stored["reasoning_content"] = rc.clone();
        }
        self.messages.push(stored);
        Ok(ModelTurn {
            calls,
            text,
            reasoning,
        })
    }
}

/// Tolerant JSON argument parsing (some models wrap JSON in code fences or add trailing text).
fn parse_args(s: &str) -> Value {
    let t = s
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();
    if t.is_empty() {
        return json!({});
    }
    if let Ok(v) = serde_json::from_str(t) {
        return v;
    }
    if let (Some(a), Some(b)) = (t.find('{'), t.rfind('}')) {
        if let Ok(v) = serde_json::from_str(&t[a..=b]) {
            return v;
        }
    }
    json!({})
}

fn error_message(v: &Value) -> Option<String> {
    v.pointer("/error/message")
        .or_else(|| v.get("message"))
        .or_else(|| v.get("error"))
        .and_then(|m| m.as_str())
        .map(str::to_string)
}

/// Installs the process-wide rustls crypto provider (ring). Safe to call repeatedly.
pub fn ensure_crypto() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        #[allow(deprecated)] // ring keeps Windows builds free of cmake/nasm
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

pub fn http_client() -> reqwest::Client {
    ensure_crypto();
    reqwest::Client::builder()
        .timeout(Duration::from_secs(120))
        .connect_timeout(Duration::from_secs(15))
        .user_agent(concat!("Skysurf/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("http client")
}

/// Lists model ids from an OpenAI-compatible `/models` endpoint.
pub async fn list_models(base_url: &str, api_key: &str) -> Result<Vec<String>> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut req = http_client().get(url);
    if !api_key.trim().is_empty() {
        req = req.bearer_auth(api_key.trim());
    }
    let resp = req.send().await?;
    let status = resp.status();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        bail!(
            "{} ({})",
            error_message(&v).unwrap_or_else(|| "request failed".into()),
            status
        );
    }
    let mut ids: Vec<String> = v
        .get("data")
        .and_then(|d| d.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|m| m.get("id").and_then(|i| i.as_str()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    Ok(ids)
}

/// Sends a tiny request to verify the key and model work.
pub async fn test_connection(base_url: &str, api_key: &str, model: &str) -> Result<String> {
    let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let body = json!({
        "model": model.trim(),
        "messages": [{"role": "user", "content": "Reply with the single word: ready"}],
        "max_tokens": 200,
    });
    let resp = http_client()
        .post(url)
        .bearer_auth(api_key.trim())
        .json(&body)
        .send()
        .await?;
    let status = resp.status();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        bail!(
            "{} ({})",
            error_message(&v).unwrap_or_else(|| "request failed".into()),
            status
        );
    }
    Ok(format!(
        "Connected to {}",
        v.get("model").and_then(|m| m.as_str()).unwrap_or(model)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computer::Shot;
    use std::sync::Arc;

    fn obs() -> Observation {
        Observation {
            shot: Shot {
                jpeg: Arc::new(vec![1, 2, 3]),
                width: 10,
                height: 10,
            },
            elements: String::new(),
            context: String::new(),
        }
    }

    #[test]
    fn prunes_old_screenshots() {
        let mut s = ChatSession::new("http://x", "k", "m", "", "sys".into(), &[]);
        s.add_user("hi", Some(&obs()));
        for i in 0..5 {
            s.messages.push(json!({"role": "assistant", "content": null, "tool_calls": [{"id": format!("c{i}"), "type": "function", "function": {"name": "wait", "arguments": "{}"}}]}));
            s.add_results(
                &[ToolResult {
                    call_id: format!("c{i}"),
                    text: "OK".into(),
                    is_error: false,
                    image: None,
                }],
                Some(&obs()),
                &[],
            );
        }
        let images = serde_json::to_string(&s.messages)
            .unwrap()
            .matches("image_url\"")
            .count();
        // each image part has "type":"image_url" and key "image_url"
        assert_eq!(images, KEEP_IMAGES * 2);
    }

    #[test]
    fn tolerant_args() {
        assert_eq!(parse_args("```json\n{\"x\":1}\n```"), json!({"x":1}));
        assert_eq!(parse_args("call: {\"x\":2} thanks"), json!({"x":2}));
        assert_eq!(parse_args(""), json!({}));
    }
}
