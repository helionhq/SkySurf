use crate::fast_path::{try_match_fast_path, FastPathMatch};
use skysurf_ai::{FastCommandHint, IntentRoute, SubqClient, TriageDecision};
use skysurf_core::{AgentAction, AgentMode, Config};
use std::time::Instant;
use tracing::{debug, warn};

/// Routing outcome deciding which tier handles the user's command.
#[derive(Debug, Clone)]
pub enum RoutePlan {
    /// Immediate abort requested by the user ("stop", "cancel").
    Cancel,
    /// Tier-0 or Tier-1 resolved a single instant OS action (zero LLM latency!).
    InstantAction {
        action: AgentAction,
        summary: String,
        tier_label: &'static str,
        elapsed_ms: u64,
    },
    /// Tier-2 DeepSeek V4.1 Flash vision/agent loop.
    AgentLoop {
        effective_mode: AgentMode,
        needs_screenshot: bool,
        needs_ui_tree: bool,
        quick_answer_only: bool,
        route_label: String,
        routing_ms: u64,
    },
}

/// Decides the fastest safe execution path for an utterance:
/// 1. Tier-0 local deterministic matcher (<1 ms, $0, 0 network calls).
/// 2. Tier-1 SubQ Snap 1.3 calibrated decision router (~80-180 ms, 0 output tokens).
/// 3. Local heuristic fallback if SubQ is unavailable/disabled.
pub async fn route_utterance(
    utterance: &str,
    active_mode: AgentMode,
    active_window: Option<&str>,
    open_windows: &[String],
    cfg: &Config,
    subq: Option<&SubqClient>,
) -> RoutePlan {
    let started = Instant::now();

    // Tier-0: zero-latency deterministic local fast path (disabled in Guide/DryRun for mutating commands)
    if let Some(m) = try_match_fast_path(utterance) {
        match m {
            FastPathMatch::Cancel => return RoutePlan::Cancel,
            FastPathMatch::Action { action, summary } => {
                if active_mode == AgentMode::Drive || !action.mutates_desktop() {
                    return RoutePlan::InstantAction {
                        action,
                        summary,
                        tier_label: "Fast local",
                        elapsed_ms: started.elapsed().as_millis() as u64,
                    };
                }
            }
        }
    }

    // Tier-1: SubQ Snap 1.3 decision model triage
    if let Some(client) = subq {
        match client
            .triage_command(utterance, active_window, open_windows)
            .await
        {
            Ok(decision) => {
                debug!(
                    route = ?decision.route,
                    route_conf = decision.route_confidence,
                    fast_cmd = ?decision.fast_command,
                    fast_conf = decision.fast_command_confidence,
                    needs_screenshot = decision.needs_screenshot,
                    elapsed_ms = decision.elapsed_ms,
                    "SubQ Snap 1.3 triage completed"
                );
                return interpret_subq_decision(decision, active_mode, cfg);
            }
            Err(err) => {
                warn!(error = %err, "SubQ Snap 1.3 triage failed; falling back to local heuristic router");
            }
        }
    }

    // Fallback heuristic routing when SubQ key is absent or request failed
    heuristic_route(utterance, active_mode, started.elapsed().as_millis() as u64)
}

fn interpret_subq_decision(d: TriageDecision, active_mode: AgentMode, cfg: &Config) -> RoutePlan {
    let min_conf = cfg.decision.fast_route_confidence.clamp(0.4, 0.99);

    // If SubQ confidently identified a direct single local command in Drive mode, execute with 0 LLM calls.
    // For ScrollUp/ScrollDown hints, require neither UI tree nor screenshot observation so
    // pane-targeted requests ("scroll down in the chat pane") go to the visual planner instead.
    let scroll_needs_context = matches!(
        d.fast_command,
        FastCommandHint::ScrollUp | FastCommandHint::ScrollDown
    ) && (d.needs_ui_tree || d.needs_screenshot);
    if active_mode == AgentMode::Drive
        && d.route == IntentRoute::FastLocalCommand
        && d.route_confidence >= min_conf
        && d.fast_command != FastCommandHint::None
        && d.fast_command_confidence >= min_conf
        && !scroll_needs_context
    {
        if let Some(action) = d.fast_command.to_action() {
            let summary = action.hud_label();
            return RoutePlan::InstantAction {
                action,
                summary,
                tier_label: "SubQ Snap",
                elapsed_ms: d.elapsed_ms,
            };
        }
    }

    // If user asked a "where is / show me how" question, switch turn into Guide (Annotate) mode
    let effective_mode = if active_mode == AgentMode::Drive
        && d.route == IntentRoute::GuideAnnotate
        && d.route_confidence >= 0.65
    {
        AgentMode::Guide
    } else {
        active_mode
    };

    // Only use tool-less quick_answer when neither screenshot nor UI tree inspection is needed.
    let quick_answer_only = d.route == IntentRoute::QuickAnswer
        && d.route_confidence >= 0.70
        && !d.needs_screenshot
        && !d.needs_ui_tree;

    let route_label = match (effective_mode, quick_answer_only) {
        (_, true) => format!("SubQ Snap · Quick answer ({}ms)", d.elapsed_ms),
        (AgentMode::Guide, _) => format!("SubQ Snap · Guide mode ({}ms)", d.elapsed_ms),
        (AgentMode::DryRun, _) => format!("SubQ Snap · Dry run ({}ms)", d.elapsed_ms),
        (AgentMode::Drive, _) => format!("SubQ Snap · Vision agent ({}ms)", d.elapsed_ms),
    };

    RoutePlan::AgentLoop {
        effective_mode,
        needs_screenshot: d.needs_screenshot || effective_mode == AgentMode::Guide,
        needs_ui_tree: d.needs_ui_tree || effective_mode == AgentMode::Guide,
        quick_answer_only,
        route_label,
        routing_ms: d.elapsed_ms,
    }
}

fn heuristic_route(utterance: &str, active_mode: AgentMode, routing_ms: u64) -> RoutePlan {
    let lower = utterance.trim().to_ascii_lowercase();

    let wants_guide = lower.starts_with("where is ")
        || lower.starts_with("where do i ")
        || lower.starts_with("where can i ")
        || lower.starts_with("show me where ")
        || lower.starts_with("point to ")
        || lower.starts_with("point out ")
        || lower.starts_with("circle ")
        || lower.starts_with("highlight ")
        || lower.starts_with("annotate ")
        || lower.contains("show me how to ");

    let effective_mode = if active_mode == AgentMode::Drive && wants_guide {
        AgentMode::Guide
    } else {
        active_mode
    };

    let quick_answer_only = !wants_guide
        && (lower.starts_with("what is ")
            || lower.starts_with("what's ")
            || lower.starts_with("who is ")
            || lower.starts_with("explain ")
            || lower.starts_with("how many "))
        && !lower.contains("open ")
        && !lower.contains("click ")
        && !lower.contains("type ");

    let needs_screenshot = !quick_answer_only
        || lower.contains("screen")
        || lower.contains("this")
        || lower.contains("here")
        || lower.contains("window")
        || lower.contains("error")
        || lower.contains("chart")
        || lower.contains("code");

    // If the question references the screen ("explain this", "what's this error"), keep tools
    // enabled so Skysurf can draw shapes and write multi-line explanations directly on screen.
    let quick_answer_only = quick_answer_only && !needs_screenshot;

    RoutePlan::AgentLoop {
        effective_mode,
        needs_screenshot,
        needs_ui_tree: !quick_answer_only,
        quick_answer_only,
        route_label: if effective_mode == AgentMode::Guide {
            "Local router · Guide mode".to_string()
        } else if quick_answer_only {
            "Local router · Quick answer".to_string()
        } else {
            "Local router · Vision agent".to_string()
        },
        routing_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fast_local_command_short_circuits_without_subq() {
        let cfg = Config::default();
        let plan = route_utterance("volume up", AgentMode::Drive, None, &[], &cfg, None).await;
        assert!(matches!(
            plan,
            RoutePlan::InstantAction {
                tier_label: "Fast local",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn heuristic_detects_guide_mode_for_where_is_questions() {
        let cfg = Config::default();
        let plan = route_utterance(
            "Where do I enable dark mode?",
            AgentMode::Drive,
            Some("Settings"),
            &[],
            &cfg,
            None,
        )
        .await;
        match plan {
            RoutePlan::AgentLoop {
                effective_mode,
                needs_screenshot,
                ..
            } => {
                assert_eq!(effective_mode, AgentMode::Guide);
                assert!(needs_screenshot);
            }
            other => panic!("expected AgentLoop Guide, got {other:?}"),
        }
    }
}
