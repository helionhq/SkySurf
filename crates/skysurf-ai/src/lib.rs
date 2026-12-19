//! Skysurf AI provider clients:
//!
//! * [`experiential`] — Experiential Labs DeepSeek V4.1 Flash (vision + parallel
//!   tool calling, automatic vision fallback).
//! * [`subq`] — SubQ Snap 1.3 Decisions API (triage, safety gate, verification).
//! * [`assemblyai`] — AssemblyAI Streaming v3 real-time speech-to-text.
//! * [`tools`] — OpenAI tool schemas and tool-call → [`skysurf_core::AgentAction`] parsing.

pub mod assemblyai;
pub mod error;
pub mod experiential;
mod http;
pub mod subq;
pub mod tools;

#[cfg(test)]
pub(crate) mod test_support;

pub use assemblyai::{
    parse_assemblyai_message, AssemblyAiClient, VoiceControlHandle, VoiceEvent, VoiceSessionHandle,
};
pub use error::AiError;
pub use experiential::{
    is_vision_unsupported_error, parse_chat_response, ChatMessage, ChatRole, ContentPart,
    ExperientialClient, LlmResponse, TokenUsage, ToolCallRequest, VISION_UNAVAILABLE_NOTE,
};
pub use subq::{
    parse_subq_error, Answer, FastCommandHint, IntentRoute, Question, QuestionType, RiskAssessment,
    SubqClient, SubqErrorDetail, SubqImage, SystemOneRequest, SystemOneResponse, TriageDecision,
    NOUL_THRESHOLD, RISK_SEVERITY_LEVELS,
};
pub use tools::{
    all_tool_definitions, guide_tool_definitions, parse_tool_call_to_action, tool_name,
    GUIDE_TOOL_NAMES,
};
