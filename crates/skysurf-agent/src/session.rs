use skysurf_ai::{ChatMessage, ChatRole, ContentPart, LlmResponse};
use skysurf_core::DesktopSnapshot;

/// Maximum number of full screenshots kept in active LLM message history.
/// Older screenshots are compacted to a one-line marker to keep TTFT fast and RAM tiny.
pub const MAX_ACTIVE_SCREENSHOTS: usize = 2;

/// Conversation state for a single Skysurf agent run.
#[derive(Debug, Default)]
pub struct AgentSession {
    messages: Vec<ChatMessage>,
}

impl AgentSession {
    pub fn new(system_prompt: String) -> Self {
        Self {
            messages: vec![ChatMessage::system(system_prompt)],
        }
    }

    pub fn messages(&self) -> &[ChatMessage] {
        &self.messages
    }

    /// Appends the initial user request along with desktop context and optional screenshot.
    pub fn push_initial_turn(&mut self, utterance: &str, snapshot: &DesktopSnapshot) {
        let mut parts = Vec::with_capacity(2);
        let text = format!(
            "User request: {utterance}\n\nCurrent desktop state:\n{}",
            snapshot.format_context_summary()
        );
        parts.push(ContentPart::text(text));
        if let Some(frame) = &snapshot.frame {
            parts.push(ContentPart::from_frame(frame, Some("auto")));
        }
        self.messages.push(ChatMessage::user_multimodal(parts));
        self.prune_old_screenshots();
    }

    /// Appends the assistant response (preserving DeepSeek reasoning_content & tool_calls).
    pub fn push_assistant_response(&mut self, response: &LlmResponse) {
        self.messages.push(ChatMessage::from_response(response));
    }

    /// Appends a tool execution result matching a specific `tool_call_id`.
    pub fn push_tool_result(&mut self, tool_call_id: &str, tool_name: &str, result_json: String) {
        self.messages.push(ChatMessage::tool_result(
            tool_call_id,
            tool_name,
            result_json,
        ));
    }

    /// Appends a refreshed desktop observation after a tool batch mutated the screen.
    pub fn push_screen_observation(&mut self, snapshot: &DesktopSnapshot, note: Option<&str>) {
        let mut parts = Vec::with_capacity(2);
        let mut header = String::from("Updated desktop state after actions:\n");
        if let Some(n) = note {
            header.push_str(n);
            header.push('\n');
        }
        header.push_str(&snapshot.format_context_summary());
        parts.push(ContentPart::text(header));
        if let Some(frame) = &snapshot.frame {
            parts.push(ContentPart::from_frame(frame, Some("auto")));
        }
        self.messages.push(ChatMessage::user_multimodal(parts));
        self.prune_old_screenshots();
    }

    /// Appends one or more screen observations from the same assistant turn in call order
    /// (for example multiple explicit `read_screen` crops and/or an automatic post-action
    /// refresh) in a single trailing user message so no requested capture is overwritten or
    /// suppressed while preserving the OpenAI `assistant -> tool... -> user` sequence.
    pub fn push_screen_observations(&mut self, observations: &[(DesktopSnapshot, Option<String>)]) {
        if observations.is_empty() {
            return;
        }
        let mut parts = Vec::with_capacity(observations.len() * 2);
        for (idx, (snapshot, note)) in observations.iter().enumerate() {
            let mut header = if idx == 0 {
                String::from("Updated desktop state after actions:\n")
            } else {
                String::from("\nAdditional desktop observation:\n")
            };
            if let Some(n) = note {
                header.push_str(n);
                header.push('\n');
            }
            header.push_str(&snapshot.format_context_summary());
            parts.push(ContentPart::text(header));
            if let Some(frame) = &snapshot.frame {
                parts.push(ContentPart::from_frame(frame, Some("auto")));
            }
        }
        self.messages.push(ChatMessage::user_multimodal(parts));
        self.prune_old_screenshots();
    }

    /// Injects a live mid-task voice barge-in correction from the user.
    pub fn inject_user_barge_in(&mut self, correction: &str) {
        self.messages.push(ChatMessage::user_text(format!(
            "[LIVE USER REDIRECT]: {correction}\nAdjust your plan immediately to follow this new instruction."
        )));
    }

    /// Strips image payloads from older user turns so at most `MAX_ACTIVE_SCREENSHOTS` image
    /// turns remain (always preserving every image in the newest user turn intact).
    fn prune_old_screenshots(&mut self) {
        let mut seen = 0usize;
        for msg in self.messages.iter_mut().rev() {
            if msg.role != ChatRole::User {
                continue;
            }
            let has_img = msg.content.iter().any(ContentPart::is_image);
            if !has_img {
                continue;
            }
            seen += 1;
            if seen > MAX_ACTIVE_SCREENSHOTS {
                for part in &mut msg.content {
                    if part.is_image() {
                        *part = ContentPart::text("[Earlier screenshot omitted for low latency]");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skysurf_core::{Rect, ScreenFrame};

    fn fake_snapshot() -> DesktopSnapshot {
        DesktopSnapshot {
            frame: Some(ScreenFrame {
                jpeg_bytes: vec![0xFF, 0xD8, 0xFF, 0xD9],
                image_width: 1280,
                image_height: 720,
                capture_bounds: Rect::new(0, 0, 1920, 1080),
                monitor_bounds: Rect::new(0, 0, 1920, 1080),
                display_epoch: 0,
                virtual_desktop: Rect::new(0, 0, 1920, 1080),
                luma_signature: vec![0; 144],
                capture_ms: 5,
            }),
            ..DesktopSnapshot::default()
        }
    }

    #[test]
    fn keeps_only_two_most_recent_screenshots() {
        let mut session = AgentSession::new("sys".into());
        session.push_initial_turn("open settings", &fake_snapshot());
        session.push_screen_observation(&fake_snapshot(), None);
        session.push_screen_observation(&fake_snapshot(), None);

        let image_count = session
            .messages()
            .iter()
            .flat_map(|m| m.content.iter())
            .filter(|p| p.is_image())
            .count();
        assert_eq!(image_count, MAX_ACTIVE_SCREENSHOTS);
    }
}
