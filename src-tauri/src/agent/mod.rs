//! The computer-use agent: providers, prompt, tools and the run loop.

pub mod chat;
pub mod codex;
pub mod engine;
pub mod prompt;
pub mod tools;

use crate::computer::Shot;
use serde_json::Value;

/// One tool call requested by the model.
#[derive(Clone, Debug)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args: Value,
}

/// What the model produced in one turn.
#[derive(Clone, Debug, Default)]
pub struct ModelTurn {
    pub calls: Vec<ToolCall>,
    /// Visible assistant text (final answer or progress note).
    pub text: String,
    /// Short reasoning summary, when the provider returns one.
    pub reasoning: String,
}

#[derive(Clone, Debug)]
pub struct ToolResult {
    pub call_id: String,
    pub text: String,
    pub is_error: bool,
    /// Image returned by the tool itself (zoom).
    pub image: Option<Shot>,
}

/// The current screen, sent after every batch of actions.
#[derive(Clone)]
pub struct Observation {
    pub shot: Shot,
    /// Interactive UI elements (Windows UI Automation), already in screenshot coordinates.
    pub elements: String,
    /// Active window title etc.
    pub context: String,
}

impl Observation {
    pub fn caption(&self) -> String {
        let mut s = format!("Current screen ({}x{}).", self.shot.width, self.shot.height);
        if !self.context.is_empty() {
            s.push(' ');
            s.push_str(&self.context);
        }
        if !self.elements.is_empty() {
            s.push_str("\nInteractive elements in the active window (center x,y):\n");
            s.push_str(&self.elements);
        }
        s
    }
}

/// A conversation with one provider. Follow-up commands in the same bar session continue it.
pub enum Session {
    Chat(chat::ChatSession),
    Codex(codex::CodexSession),
}

impl Session {
    pub fn add_user(&mut self, text: &str, obs: Option<&Observation>) {
        match self {
            Session::Chat(s) => s.add_user(text, obs),
            Session::Codex(s) => s.add_user(text, obs),
        }
    }

    pub fn add_results(
        &mut self,
        results: &[ToolResult],
        obs: Option<&Observation>,
        interjections: &[String],
    ) {
        match self {
            Session::Chat(s) => s.add_results(results, obs, interjections),
            Session::Codex(s) => s.add_results(results, obs, interjections),
        }
    }

    pub async fn next(&mut self) -> anyhow::Result<ModelTurn> {
        match self {
            Session::Chat(s) => s.next().await,
            Session::Codex(s) => s.next().await,
        }
    }
}

/// Formats interjections (speech/typing that arrived mid-task) as one user note.
pub fn interjection_text(interjections: &[String]) -> Option<String> {
    if interjections.is_empty() {
        return None;
    }
    Some(
        interjections
            .iter()
            .map(|t| format!("User says: {t}"))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n…[truncated {} bytes]", &s[..end], s.len() - end)
}
