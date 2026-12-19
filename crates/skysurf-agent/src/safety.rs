use skysurf_ai::SubqClient;
use skysurf_core::{AgentAction, Config, RiskLevel, WindowCommand};
use tracing::warn;

/// Safety gate verdict before an action is executed.
#[derive(Debug, Clone)]
pub struct SafetyVerdict {
    pub require_confirmation: bool,
    pub risk_level: RiskLevel,
    pub reason: String,
}

impl SafetyVerdict {
    pub fn allow() -> Self {
        Self {
            require_confirmation: false,
            risk_level: RiskLevel::Safe,
            reason: "Safe action".to_string(),
        }
    }
}

/// Evaluates whether an action should pause for user confirmation.
/// Fast zero-latency local rules skip network calls for obviously safe actions,
/// and consult SubQ Snap 1.3 (multimodal!) for ambiguous/sensitive actions when configured.
pub async fn evaluate_action_safety(
    user_goal: &str,
    action: &AgentAction,
    latest_screenshot_b64: Option<&str>,
    cfg: &Config,
    subq: Option<&SubqClient>,
) -> SafetyVerdict {
    if !cfg.safety.require_confirm_high_risk {
        return SafetyVerdict::allow();
    }

    // Non-mutating / observation / annotation actions are always instant-safe
    if !action.mutates_desktop() {
        return SafetyVerdict::allow();
    }

    // Local fast heuristic check
    let local = quick_heuristic_risk(action);
    match local {
        LocalRisk::AlwaysSafe => SafetyVerdict::allow(),
        LocalRisk::DefinitelyHigh(reason) => SafetyVerdict {
            require_confirmation: true,
            risk_level: RiskLevel::High,
            reason,
        },
        LocalRisk::NeedsReview(hint) => {
            // Escalate to SubQ Snap 1.3 multimodal safety gate if available
            if cfg.decision.safety_gate_enabled {
                if let Some(client) = subq {
                    match client
                        .assess_action_risk(user_goal, action, latest_screenshot_b64)
                        .await
                    {
                        Ok(assessment) => {
                            return SafetyVerdict {
                                require_confirmation: assessment.require_confirmation,
                                risk_level: assessment.risk_level,
                                reason: assessment.reason,
                            };
                        }
                        Err(err) => {
                            warn!(error = %err, "SubQ safety gate failed; applying conservative local fallback");
                        }
                    }
                }
            }
            // Without SubQ, confirm shell commands and clearly sensitive clicks; allow ordinary typing
            let confirm = matches!(action, AgentAction::RunCommand { .. })
                || matches!(action, AgentAction::Click { .. });
            SafetyVerdict {
                require_confirmation: confirm,
                risk_level: if confirm {
                    RiskLevel::High
                } else {
                    RiskLevel::Caution
                },
                reason: hint,
            }
        }
    }
}

enum LocalRisk {
    AlwaysSafe,
    NeedsReview(String),
    DefinitelyHigh(String),
}

fn quick_heuristic_risk(action: &AgentAction) -> LocalRisk {
    match action {
        AgentAction::Scroll { .. }
        | AgentAction::FocusWindow { .. }
        | AgentAction::OpenApp { .. }
        | AgentAction::OpenUrl { .. }
        | AgentAction::SetClipboard { .. }
        | AgentAction::MediaControl { .. } => LocalRisk::AlwaysSafe,

        AgentAction::WindowControl {
            command: WindowCommand::Close | WindowCommand::LockScreen,
        } => LocalRisk::NeedsReview(format!("Window action: {}", action.hud_label())),
        AgentAction::WindowControl { .. } => LocalRisk::AlwaysSafe,

        AgentAction::PressKeys { keys } => {
            let k = keys.to_ascii_lowercase();
            if k.contains("alt+f4")
                || k.contains("shift+delete")
                || k.contains("shift+del")
                || k.contains("ctrl+alt+del")
            {
                LocalRisk::DefinitelyHigh(format!("Destructive shortcut: {keys}"))
            } else {
                LocalRisk::AlwaysSafe
            }
        }

        AgentAction::Click { label, .. } => {
            if let Some(lbl) = label {
                let l = lbl.to_ascii_lowercase();
                let high_words = [
                    "delete",
                    "remove permanently",
                    "empty trash",
                    "empty recycle",
                    "format",
                    "uninstall",
                    "pay now",
                    "place order",
                    "complete purchase",
                    "buy now",
                    "checkout",
                    "transfer money",
                    "wire transfer",
                ];
                if high_words.iter().any(|w| l.contains(w)) {
                    return LocalRisk::DefinitelyHigh(format!(
                        "High-impact click target: \"{lbl}\""
                    ));
                }
                let review_words = [
                    "send", "submit", "post", "publish", "confirm", "purchase", "buy", "pay",
                    "erase",
                ];
                if review_words.iter().any(|w| l.contains(w)) {
                    return LocalRisk::NeedsReview(format!(
                        "Potentially irreversible click: \"{lbl}\""
                    ));
                }
            }
            LocalRisk::AlwaysSafe
        }

        AgentAction::TypeText { text, submit } => {
            if *submit && text.len() > 20 {
                let lower = text.to_ascii_lowercase();
                if lower.contains("rm -rf") || lower.contains("del /f") || lower.contains("format ")
                {
                    return LocalRisk::DefinitelyHigh(
                        "Potentially destructive command input".to_string(),
                    );
                }
            }
            LocalRisk::AlwaysSafe
        }

        AgentAction::Drag { .. } => LocalRisk::AlwaysSafe,

        AgentAction::RunCommand { command, .. } => {
            let lower = command.to_ascii_lowercase();
            let destructive_patterns = [
                "remove-item",
                "rm ",
                "del ",
                "erase ",
                "rmdir",
                "rd ",
                "format-",
                "format ",
                "clear-disk",
                "stop-computer",
                "restart-computer",
                "shutdown",
                "reg delete",
                "taskkill",
                "stop-process",
                "set-executionpolicy",
                "net user",
                "cipher /w",
                "diskpart",
            ];
            if destructive_patterns.iter().any(|p| lower.contains(p)) {
                LocalRisk::DefinitelyHigh(format!("Destructive shell command: `{command}`"))
            } else if is_readonly_shell_command(&lower) {
                LocalRisk::AlwaysSafe
            } else {
                LocalRisk::NeedsReview(format!("Shell command execution: `{command}`"))
            }
        }

        _ => LocalRisk::AlwaysSafe,
    }
}

fn is_readonly_shell_command(lower: &str) -> bool {
    let trimmed = lower.trim();
    // Reject pipes/chains/redirections from auto-allow
    if trimmed.contains(';')
        || trimmed.contains("&&")
        || trimmed.contains('>')
        || trimmed.contains('|')
    {
        return false;
    }
    let safe_prefixes = [
        "get-childitem",
        "dir",
        "ls",
        "get-process",
        "get-date",
        "get-location",
        "pwd",
        "whoami",
        "hostname",
        "ipconfig",
        "systeminfo",
        "get-content",
        "get-item",
        "get-service",
        "get-volume",
        "get-clipboard",
    ];
    safe_prefixes
        .iter()
        .any(|p| trimmed == *p || trimmed.starts_with(&format!("{p} ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use skysurf_core::MouseButton;

    #[tokio::test]
    async fn destructive_shell_requires_confirmation() {
        let cfg = Config::default();
        let action = AgentAction::RunCommand {
            command: "Remove-Item -Recurse -Force C:\\Users\\me\\Downloads\\old".into(),
            shell: "powershell".into(),
        };
        let verdict = evaluate_action_safety("clean downloads", &action, None, &cfg, None).await;
        assert!(verdict.require_confirmation);
        assert_eq!(verdict.risk_level, RiskLevel::High);
    }

    #[tokio::test]
    async fn safe_click_and_readonly_command_skip_confirmation() {
        let cfg = Config::default();
        let click = AgentAction::Click {
            x: 500.0,
            y: 300.0,
            button: MouseButton::Left,
            clicks: 1,
            label: Some("Dark mode toggle".into()),
        };
        let v1 = evaluate_action_safety("enable dark mode", &click, None, &cfg, None).await;
        assert!(!v1.require_confirmation);

        let ls = AgentAction::RunCommand {
            command: "Get-ChildItem C:\\Users\\Public".into(),
            shell: "powershell".into(),
        };
        let v2 = evaluate_action_safety("list public files", &ls, None, &cfg, None).await;
        assert!(!v2.require_confirmation);
    }
}
