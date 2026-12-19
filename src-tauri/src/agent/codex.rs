//! ChatGPT-subscription provider: the Codex Responses backend (`chatgpt.com/backend-api`),
//! authenticated with the "Sign in with ChatGPT" OAuth token. Request shape follows pi-ai.

use super::{interjection_text, truncate, ModelTurn, Observation, ToolCall, ToolResult};
use crate::codex_auth;
use crate::settings::SettingsStore;
use anyhow::{anyhow, bail, Result};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

const CODEX_URL: &str = "https://chatgpt.com/backend-api/codex/responses";
const KEEP_IMAGES: usize = 3;

pub struct CodexSession {
    http: reqwest::Client,
    store: Arc<SettingsStore>,
    model: String,
    effort: String,
    session_id: String,
    tools: Value,
    input: Vec<Value>,
}

impl CodexSession {
    pub fn new(
        store: Arc<SettingsStore>,
        model: &str,
        effort: &str,
        system: String,
        specs: &[(&str, &str, Value)],
    ) -> Self {
        let tools = Value::Array(
            specs
                .iter()
                .map(|(name, desc, params)| json!({"type": "function", "name": name, "description": desc, "parameters": params}))
                .collect(),
        );
        super::chat::ensure_crypto();
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(180))
                .connect_timeout(Duration::from_secs(15))
                .build()
                .expect("http client"),
            store,
            model: model.trim().to_string(),
            effort: effort.trim().to_string(),
            session_id: uuid::Uuid::new_v4().to_string(),
            tools,
            input: vec![
                json!({"role": "developer", "content": [{"type": "input_text", "text": system}]}),
            ],
        }
    }

    fn observation_parts(obs: &Observation, prefix: Option<String>) -> Vec<Value> {
        let mut text = prefix.map(|p| p + "\n\n").unwrap_or_default();
        text.push_str(&obs.caption());
        vec![
            json!({"type": "input_text", "text": text}),
            json!({"type": "input_image", "detail": "auto", "image_url": obs.shot.data_url()}),
        ]
    }

    pub fn add_user(&mut self, text: &str, obs: Option<&Observation>) {
        let content = match obs {
            Some(o) => Self::observation_parts(o, Some(text.to_string())),
            None => vec![json!({"type": "input_text", "text": text})],
        };
        self.input.push(json!({"role": "user", "content": content}));
        self.prune_images();
    }

    pub fn add_results(
        &mut self,
        results: &[ToolResult],
        obs: Option<&Observation>,
        interjections: &[String],
    ) {
        for r in results {
            let text = if r.is_error {
                format!("Error: {}", r.text)
            } else {
                r.text.clone()
            };
            let output = match &r.image {
                Some(img) => json!([
                    {"type": "input_text", "text": text},
                    {"type": "input_image", "detail": "high", "image_url": img.data_url()}
                ]),
                None => Value::String(text),
            };
            self.input.push(
                json!({"type": "function_call_output", "call_id": r.call_id, "output": output}),
            );
        }
        let note = interjection_text(interjections);
        match obs {
            Some(o) => self
                .input
                .push(json!({"role": "user", "content": Self::observation_parts(o, note)})),
            None => {
                if let Some(n) = note {
                    self.input.push(
                        json!({"role": "user", "content": [{"type": "input_text", "text": n}]}),
                    );
                }
            }
        }
        self.prune_images();
    }

    fn prune_images(&mut self) {
        let mut seen = 0usize;
        for item in self.input.iter_mut().rev() {
            let parts = match item.get_mut("content").and_then(|c| c.as_array_mut()) {
                Some(p) => p,
                None => match item.get_mut("output").and_then(|c| c.as_array_mut()) {
                    Some(p) => p,
                    None => continue,
                },
            };
            for part in parts.iter_mut().rev() {
                if part.get("type").and_then(|t| t.as_str()) == Some("input_image") {
                    seen += 1;
                    if seen > KEEP_IMAGES {
                        *part =
                            json!({"type": "input_text", "text": "[earlier screenshot omitted]"});
                    }
                }
            }
        }
    }

    async fn auth(&self, force_refresh: bool) -> Result<crate::settings::ChatgptAuth> {
        let mut auth = self.store.get().chatgpt.auth.ok_or_else(|| {
            anyhow!("Not signed in to ChatGPT. Open Skysurf → Settings → Sign in with ChatGPT.")
        })?;
        let changed = if force_refresh {
            codex_auth::refresh(&mut auth).await?;
            true
        } else {
            codex_auth::ensure_fresh(&mut auth).await?
        };
        if changed {
            let saved = auth.clone();
            let _ = self.store.update(|s| s.chatgpt.auth = Some(saved));
        }
        Ok(auth)
    }

    fn body(&self) -> Value {
        let mut body = json!({
            "model": self.model,
            "store": false,
            "stream": true,
            "input": self.input,
            "text": {"verbosity": "low"},
            "include": ["reasoning.encrypted_content"],
            "prompt_cache_key": self.session_id,
            "tool_choice": "auto",
            "parallel_tool_calls": true,
            "tools": self.tools,
        });
        if !self.effort.is_empty() {
            body["reasoning"] = json!({"effort": self.effort, "summary": "auto"});
        }
        body
    }

    pub async fn next(&mut self) -> Result<ModelTurn> {
        let mut attempt = 0u64;
        let mut refreshed = false;
        loop {
            attempt += 1;
            let auth = self.auth(false).await?;
            let res = self
                .http
                .post(CODEX_URL)
                .bearer_auth(&auth.access)
                .header("chatgpt-account-id", &auth.account_id)
                .header("originator", codex_auth::ORIGINATOR)
                .header(
                    "User-Agent",
                    format!(
                        "pi ({} skysurf/{})",
                        std::env::consts::OS,
                        env!("CARGO_PKG_VERSION")
                    ),
                )
                .header("OpenAI-Beta", "responses=experimental")
                .header("accept", "text/event-stream")
                .header("session-id", &self.session_id)
                .header("x-client-request-id", &self.session_id)
                .json(&self.body())
                .send()
                .await;
            let resp = match res {
                Ok(r) => r,
                Err(e) if attempt < 4 && (e.is_timeout() || e.is_connect()) => {
                    tokio::time::sleep(Duration::from_secs(attempt)).await;
                    continue;
                }
                Err(e) => bail!("Could not reach ChatGPT: {e}"),
            };
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                let detail = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| {
                        v.pointer("/error/message")
                            .or_else(|| v.get("detail"))
                            .and_then(|m| m.as_str())
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| truncate(&text, 300));
                match status.as_u16() {
                    401 if !refreshed => {
                        refreshed = true;
                        self.auth(true).await?;
                        continue;
                    }
                    401 | 403 => {
                        bail!("ChatGPT rejected the sign-in ({detail}). Sign in again in Settings.")
                    }
                    429 if detail.contains("usage") || detail.contains("limit") => {
                        bail!("You've hit your ChatGPT usage limit for now: {detail}")
                    }
                    429 | 500..=599 if attempt < 4 => {
                        tokio::time::sleep(Duration::from_secs(attempt * 2)).await;
                        continue;
                    }
                    _ => bail!("ChatGPT request failed ({status}): {detail}"),
                }
            }
            match self.read_stream(resp).await {
                Ok(turn) => return Ok(turn),
                Err(e) if attempt < 3 && e.to_string().contains("stream ended") => {
                    tokio::time::sleep(Duration::from_secs(attempt)).await;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn read_stream(&mut self, resp: reqwest::Response) -> Result<ModelTurn> {
        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut items: Vec<Value> = Vec::new();
        let mut reasoning = String::new();
        let mut completed = false;
        'outer: while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| anyhow!("ChatGPT stream ended early: {e}"))?;
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(idx) = buf.find("\n\n") {
                let event: String = buf.drain(..idx + 2).collect();
                let data: String = event
                    .lines()
                    .filter_map(|l| l.strip_prefix("data:"))
                    .map(str::trim)
                    .collect::<Vec<_>>()
                    .join("\n");
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(&data) else {
                    continue;
                };
                match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                    "response.output_item.done" => {
                        if let Some(item) = v.get("item") {
                            items.push(item.clone());
                        }
                    }
                    "response.reasoning_summary_text.delta" => {
                        if let Some(d) = v.get("delta").and_then(|d| d.as_str()) {
                            reasoning.push_str(d);
                        }
                    }
                    "response.completed" | "response.done" => {
                        completed = true;
                        break 'outer;
                    }
                    "response.incomplete" => {
                        completed = true;
                        break 'outer;
                    }
                    "response.failed" | "error" => {
                        let msg = v
                            .pointer("/response/error/message")
                            .or_else(|| v.pointer("/error/message"))
                            .or_else(|| v.get("message"))
                            .and_then(|m| m.as_str())
                            .unwrap_or("unknown error");
                        bail!("ChatGPT error: {msg}");
                    }
                    _ => {}
                }
            }
        }
        if !completed && items.is_empty() {
            bail!("ChatGPT stream ended before a response");
        }

        let mut turn = ModelTurn {
            reasoning,
            ..Default::default()
        };
        for item in &items {
            match item.get("type").and_then(|t| t.as_str()) {
                Some("function_call") => {
                    let call_id = item
                        .get("call_id")
                        .and_then(|c| c.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let name = item
                        .get("name")
                        .and_then(|c| c.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let args = item
                        .get("arguments")
                        .and_then(|a| a.as_str())
                        .and_then(|a| serde_json::from_str(a).ok())
                        .unwrap_or_else(|| json!({}));
                    turn.calls.push(ToolCall {
                        id: call_id,
                        name,
                        args,
                    });
                }
                Some("message") => {
                    if let Some(parts) = item.get("content").and_then(|c| c.as_array()) {
                        for p in parts {
                            if let Some(t) = p.get("text").and_then(|t| t.as_str()) {
                                turn.text.push_str(t);
                            }
                        }
                    }
                }
                _ => {}
            }
            // Replay everything (reasoning carries encrypted_content) so the model keeps context.
            self.input.push(item.clone());
        }
        Ok(turn)
    }
}

/// Fetches the model list available to this ChatGPT account (best effort).
pub async fn list_models(store: &SettingsStore) -> Result<Vec<String>> {
    let mut auth = store
        .get()
        .chatgpt
        .auth
        .ok_or_else(|| anyhow!("Not signed in"))?;
    if codex_auth::ensure_fresh(&mut auth).await? {
        let saved = auth.clone();
        let _ = store.update(|s| s.chatgpt.auth = Some(saved));
    }
    let resp = crate::agent::chat::http_client()
        .get("https://chatgpt.com/backend-api/codex/models?client_version=1.0.0")
        .bearer_auth(&auth.access)
        .header("chatgpt-account-id", &auth.account_id)
        .header("originator", codex_auth::ORIGINATOR)
        .send()
        .await?;
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    let mut ids: Vec<String> = v
        .get("models")
        .or_else(|| v.get("data"))
        .and_then(|m| m.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|m| {
                    m.get("slug")
                        .or_else(|| m.get("id"))
                        .and_then(|s| s.as_str())
                        .map(str::to_string)
                })
                .collect()
        })
        .unwrap_or_default();
    ids.dedup();
    Ok(ids)
}
