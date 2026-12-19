use skysurf_ai::SubqClient;
use skysurf_core::{AgentAction, Config, RiskLevel, UiElement, WindowCommand, WindowInfo};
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

/// Returns true if `name_or_path` resolves to a shell, script host, or command-execution utility
/// that must be governed by `safety.allow_shell_tool` and shell confirmation rules.
pub fn is_shell_interpreter_app(name_or_path: &str) -> bool {
    let trimmed = name_or_path.trim().trim_matches('"').trim_matches('\'');
    let file_part = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    let lower = file_part.to_ascii_lowercase();
    let stem = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".com"))
        .or_else(|| lower.strip_suffix(".bat"))
        .or_else(|| lower.strip_suffix(".cmd"))
        .unwrap_or(&lower);
    matches!(
        stem,
        "cmd"
            | "powershell"
            | "pwsh"
            | "wscript"
            | "cscript"
            | "mshta"
            | "wt"
            | "windowsterminal"
            | "bash"
            | "sh"
            | "wsl"
            | "wslg"
            | "python"
            | "python3"
            | "py"
            | "node"
            | "rundll32"
            | "regsvr32"
            | "msiexec"
            | "schtasks"
            | "sc"
            | "net"
            | "netsh"
            | "reg"
            | "certutil"
            | "bitsadmin"
    )
}

fn is_terminal_window(win: Option<&WindowInfo>) -> bool {
    let Some(w) = win else {
        return false;
    };
    let proc_lower = w.process_name.to_ascii_lowercase();
    let stem = proc_lower.strip_suffix(".exe").unwrap_or(&proc_lower);
    matches!(
        stem,
        "cmd"
            | "powershell"
            | "pwsh"
            | "windowsterminal"
            | "wt"
            | "conhost"
            | "mintty"
            | "alacritty"
            | "wezterm-gui"
            | "wezterm"
            | "kitty"
            | "bash"
            | "wsl"
    )
}

/// Evaluates whether an action should pause for user confirmation.
/// Fast zero-latency local rules skip network calls ONLY when trusted evidence (structured
/// safe operations or matched Windows UI Automation metadata) establishes safety, and consult
/// SubQ Snap 1.3 (multimodal!) for ambiguous/unverified/sensitive actions when configured.
pub async fn evaluate_action_safety(
    user_goal: &str,
    action: &AgentAction,
    latest_screenshot_b64: Option<&str>,
    ui_elements: &[UiElement],
    active_window: Option<&WindowInfo>,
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

    // Local fast heuristic check backed by trusted UIA & active-window metadata
    let local = quick_heuristic_risk(action, ui_elements, active_window);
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
            // Without a SubQ verdict, confirm any action that was flagged for review
            // (shell commands, unverified/sensitive clicks, window close, interpreter launches,
            // terminal submissions).
            let confirm = matches!(
                action,
                AgentAction::RunCommand { .. }
                    | AgentAction::Click { .. }
                    | AgentAction::OpenApp { .. }
                    | AgentAction::TypeText { .. }
                    | AgentAction::WindowControl {
                        command: WindowCommand::Close | WindowCommand::LockScreen
                    }
            );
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

const HIGH_CLICK_WORDS: &[&str] = &[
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

const REVIEW_CLICK_WORDS: &[&str] = &[
    "send", "submit", "post", "publish", "confirm", "purchase", "buy", "pay", "erase", "remove",
    "reset", "clear", "ok", "yes", "allow", "grant", "accept",
];

const DESTRUCTIVE_CMD_TOKENS: &[&str] = &[
    "remove-item",
    "rm",
    "del",
    "erase",
    "rmdir",
    "rd",
    "format",
    "format-volume",
    "clear-disk",
    "stop-computer",
    "restart-computer",
    "shutdown",
    "taskkill",
    "stop-process",
    "set-executionpolicy",
    "diskpart",
];

const DESTRUCTIVE_MULTIWORD_PATTERNS: &[&str] = &[
    "reg delete",
    "net user",
    "cipher /w",
    "drop table",
    "drop database",
];

/// Returns true only when `text` contains a destructive shell command at a command-token
/// boundary (not as an accidental substring inside ordinary words like `"board meeting"`).
fn contains_destructive_command(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    for segment in lower.split(['\n', '\r', ';', '|', '&', '`']) {
        let mut s = segment.trim();
        // Strip leading subshell / prompt markers (`$(`, `(`, `&`, `.`)
        s = s.trim_start_matches(['(', '$', ' ']);
        if s.is_empty() {
            continue;
        }
        if DESTRUCTIVE_MULTIWORD_PATTERNS
            .iter()
            .any(|pat| s.starts_with(pat) || s.contains(&format!(" {pat}")))
        {
            return true;
        }
        // Extract the leading command token up to whitespace or switch delimiter (`/` or `-` for `del/`).
        let token_end = s
            .find(|c: char| c.is_whitespace() || c == '/')
            .unwrap_or(s.len());
        let first_tok = &s[..token_end];
        let cmd_name = first_tok
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(first_tok)
            .strip_suffix(".exe")
            .unwrap_or(first_tok);
        if DESTRUCTIVE_CMD_TOKENS.contains(&cmd_name) {
            return true;
        }
    }
    false
}

/// Finds the closest trusted UIA element whose bounding box covers `(x, y)` (or center within 18 grid units).
fn find_trusted_ui_target(ui_elements: &[UiElement], x: f32, y: f32) -> Option<&UiElement> {
    let mut best: Option<(&UiElement, f32)> = None;
    for el in ui_elements {
        let nx = el.norm_x as f32;
        let ny = el.norm_y as f32;
        let nw = el.norm_w as f32;
        let nh = el.norm_h as f32;
        let cx = el.center_x as f32;
        let cy = el.center_y as f32;
        let in_box = x >= nx - 4.0 && x <= nx + nw + 4.0 && y >= ny - 4.0 && y <= ny + nh + 4.0;
        let dist2 = (x - cx).powi(2) + (y - cy).powi(2);
        if (in_box || dist2 <= 18.0 * 18.0) && best.is_none_or(|(_, d)| dist2 < d) {
            best = Some((el, dist2));
        }
    }
    best.map(|(el, _)| el)
}

/// Normalizes a shortcut chord identically to Windows key parsing so whitespace and left/right
/// modifier spellings produce the same classification verdict.
fn normalized_shortcut_tokens(keys: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in keys.split('+') {
        let t = raw.trim().to_ascii_lowercase().replace([' ', '_', '-'], "");
        if t.is_empty() {
            continue;
        }
        let canon = match t.as_str() {
            "control" | "ctl" | "lctrl" | "rctrl" | "leftctrl" | "rightctrl" | "lcontrol"
            | "rcontrol" => "ctrl".to_string(),
            "menu" | "option" | "menualt" | "lalt" | "ralt" | "leftalt" | "rightalt" | "lmenu"
            | "rmenu" | "altgr" => "alt".to_string(),
            "lshift" | "rshift" | "leftshift" | "rightshift" => "shift".to_string(),
            "windows" | "super" | "meta" | "cmd" | "command" | "os" | "lwin" | "rwin"
            | "leftwin" | "rightwin" => "win".to_string(),
            "del" => "delete".to_string(),
            other => other.to_string(),
        };
        if !out.contains(&canon) {
            out.push(canon);
        }
    }
    out.sort();
    out
}

fn quick_heuristic_risk(
    action: &AgentAction,
    ui_elements: &[UiElement],
    active_window: Option<&WindowInfo>,
) -> LocalRisk {
    match action {
        AgentAction::Scroll { .. }
        | AgentAction::FocusWindow { .. }
        | AgentAction::OpenUrl { .. }
        | AgentAction::SetClipboard { .. }
        | AgentAction::MediaControl { .. } => LocalRisk::AlwaysSafe,

        AgentAction::OpenApp { name_or_path, args } => {
            if is_shell_interpreter_app(name_or_path) {
                let joined = format!("{name_or_path} {}", args.join(" "));
                if contains_destructive_command(&joined) {
                    return LocalRisk::DefinitelyHigh(format!(
                        "Destructive interpreter launch: {name_or_path} {}",
                        args.join(" ")
                    ));
                }
                if !args.is_empty() {
                    return LocalRisk::NeedsReview(format!(
                        "Launching shell/script interpreter with arguments: {name_or_path} {}",
                        args.join(" ")
                    ));
                }
                return LocalRisk::NeedsReview(format!(
                    "Launching shell/script interpreter: {name_or_path}"
                ));
            }
            LocalRisk::AlwaysSafe
        }

        AgentAction::WindowControl {
            command: WindowCommand::Close | WindowCommand::LockScreen,
        } => LocalRisk::NeedsReview(format!("Window action: {}", action.confirmation_summary())),
        AgentAction::WindowControl { .. } => LocalRisk::AlwaysSafe,

        AgentAction::PressKeys { keys } => {
            let norm = normalized_shortcut_tokens(keys);
            let is_alt_f4 = norm.as_slice() == ["alt", "f4"];
            let is_shift_del = norm.as_slice() == ["delete", "shift"];
            let is_ctrl_alt_del = norm.as_slice() == ["alt", "ctrl", "delete"];
            if is_alt_f4 || is_shift_del || is_ctrl_alt_del {
                LocalRisk::DefinitelyHigh(format!("Destructive shortcut: {keys}"))
            } else {
                LocalRisk::AlwaysSafe
            }
        }

        AgentAction::Click { x, y, label, .. } => {
            // 1. Check model-supplied label for high-risk or review indicators.
            if let Some(lbl) = label.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let l = lbl.to_ascii_lowercase();
                if HIGH_CLICK_WORDS.iter().any(|w| l.contains(w)) {
                    return LocalRisk::DefinitelyHigh(format!(
                        "High-impact click target: \"{lbl}\""
                    ));
                }
                if REVIEW_CLICK_WORDS.iter().any(|w| l.contains(w)) {
                    return LocalRisk::NeedsReview(format!(
                        "Potentially irreversible click: \"{lbl}\""
                    ));
                }
            }

            // 2. Verify against trusted Windows UI Automation control metadata at (x, y).
            if let Some(el) = find_trusted_ui_target(ui_elements, *x, *y) {
                let trusted_name = el.name.trim().to_ascii_lowercase();
                if HIGH_CLICK_WORDS.iter().any(|w| trusted_name.contains(w)) {
                    return LocalRisk::DefinitelyHigh(format!(
                        "High-impact UI control: {} \"{}\"",
                        el.role, el.name
                    ));
                }
                if REVIEW_CLICK_WORDS.iter().any(|w| trusted_name.contains(w)) {
                    return LocalRisk::NeedsReview(format!(
                        "Potentially irreversible UI control: {} \"{}\"",
                        el.role, el.name
                    ));
                }
                // Trusted benign navigation/input/toggle controls can proceed immediately.
                let safe_role = matches!(
                    el.role.as_str(),
                    "Edit"
                        | "Document"
                        | "TabItem"
                        | "TreeItem"
                        | "ListItem"
                        | "ComboBox"
                        | "Slider"
                        | "CheckBox"
                        | "RadioButton"
                        | "ToggleButton"
                ) || (el.role == "Button" && !trusted_name.is_empty());
                if safe_role {
                    return LocalRisk::AlwaysSafe;
                }
            }

            // 3. Unverified click target (no trusted UIA match): route through multimodal SubQ review
            // or require confirmation when review cannot establish safety.
            LocalRisk::NeedsReview(format!(
                "Unverified click target: {}",
                action.confirmation_summary()
            ))
        }

        AgentAction::TypeText { text, submit } => {
            let submits = *submit || text.contains('\n') || text.contains('\r');
            if submits {
                if is_terminal_window(active_window) {
                    if contains_destructive_command(text) {
                        return LocalRisk::DefinitelyHigh(format!(
                            "Potentially destructive terminal command: \"{}\"",
                            text.replace('\r', "").replace('\n', "\\n")
                        ));
                    }
                    return LocalRisk::NeedsReview(format!(
                        "Submitting command in terminal window: \"{}\"",
                        text.replace('\r', "").replace('\n', "\\n")
                    ));
                }
                // Outside a known non-terminal window (unknown foreground window), route
                // command-boundary destructive strings through review rather than ignoring them,
                // while ordinary browser/editor text like "board meeting" stays AlwaysSafe.
                if active_window.is_none() && contains_destructive_command(text) {
                    return LocalRisk::NeedsReview(format!(
                        "Command-like submitted input with unknown active window: \"{}\"",
                        text.replace('\r', "").replace('\n', "\\n")
                    ));
                }
            }
            LocalRisk::AlwaysSafe
        }

        AgentAction::Drag { .. } => LocalRisk::AlwaysSafe,

        AgentAction::RunCommand { command, .. } => {
            if contains_destructive_command(command) {
                LocalRisk::DefinitelyHigh(format!("Destructive shell command: `{command}`"))
            } else if is_strictly_readonly_shell_command(command) {
                LocalRisk::AlwaysSafe
            } else {
                LocalRisk::NeedsReview(format!("Shell command execution: `{command}`"))
            }
        }

        _ => LocalRisk::AlwaysSafe,
    }
}

/// Only allows exact parameterless read-only inspection commands with zero arguments and zero
/// shell metacharacters. Any free-form shell command or expression (`$(...)`, pipes, args)
/// stays in the review / confirmation path.
fn is_strictly_readonly_shell_command(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.chars().any(|c| {
        matches!(
            c,
            ';' | '|'
                | '&'
                | '>'
                | '<'
                | '$'
                | '`'
                | '('
                | ')'
                | '{'
                | '}'
                | '\n'
                | '\r'
                | '%'
                | '!'
                | '"'
                | '\''
        )
    }) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "get-date" | "get-location" | "pwd" | "whoami" | "hostname" | "ipconfig" | "systeminfo"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use skysurf_core::{MouseButton, Rect};

    fn dark_mode_toggle_ui() -> UiElement {
        UiElement {
            id: "e1".into(),
            name: "Dark mode".into(),
            role: "ToggleButton".into(),
            norm_x: 470,
            norm_y: 280,
            norm_w: 60,
            norm_h: 40,
            center_x: 500,
            center_y: 300,
            enabled: true,
            focused: false,
            value: None,
        }
    }

    #[tokio::test]
    async fn destructive_shell_requires_confirmation() {
        let cfg = Config::default();
        let action = AgentAction::RunCommand {
            command: "Remove-Item -Recurse -Force C:\\Users\\me\\Downloads\\old".into(),
            shell: "powershell".into(),
        };
        let verdict =
            evaluate_action_safety("clean downloads", &action, None, &[], None, &cfg, None).await;
        assert!(verdict.require_confirmation);
        assert_eq!(verdict.risk_level, RiskLevel::High);
    }

    #[tokio::test]
    async fn powershell_subexpression_and_freeform_shell_require_confirmation() {
        let cfg = Config::default();
        let injected = AgentAction::RunCommand {
            command: "Get-Date $(Start-Process calc.exe)".into(),
            shell: "powershell".into(),
        };
        let v = evaluate_action_safety("check date", &injected, None, &[], None, &cfg, None).await;
        assert!(v.require_confirmation);

        let freeform = AgentAction::RunCommand {
            command: "Get-ChildItem C:\\Users\\Public".into(),
            shell: "powershell".into(),
        };
        let v2 = evaluate_action_safety("list files", &freeform, None, &[], None, &cfg, None).await;
        assert!(v2.require_confirmation);
    }

    #[tokio::test]
    async fn safe_trusted_click_and_strict_readonly_command_skip_confirmation() {
        let cfg = Config::default();
        let click = AgentAction::Click {
            x: 500.0,
            y: 300.0,
            button: MouseButton::Left,
            clicks: 1,
            label: Some("Dark mode toggle".into()),
        };
        let v1 = evaluate_action_safety(
            "enable dark mode",
            &click,
            None,
            &[dark_mode_toggle_ui()],
            None,
            &cfg,
            None,
        )
        .await;
        assert!(!v1.require_confirmation);

        let exact_ro = AgentAction::RunCommand {
            command: "Get-Date".into(),
            shell: "powershell".into(),
        };
        let v2 =
            evaluate_action_safety("what time is it", &exact_ro, None, &[], None, &cfg, None).await;
        assert!(!v2.require_confirmation);
    }

    #[tokio::test]
    async fn unverified_click_short_destructive_type_and_spaced_alt_f4_require_confirmation() {
        let cfg = Config::default();
        // Unlabeled click with no trusted UIA target requires confirmation when SubQ unavailable.
        let unverified = AgentAction::Click {
            x: 500.0,
            y: 300.0,
            button: MouseButton::Left,
            clicks: 1,
            label: None,
        };
        assert!(
            evaluate_action_safety("click icon", &unverified, None, &[], None, &cfg, None)
                .await
                .require_confirmation
        );

        // Ordinary browser search text containing "rd " inside "board meeting" must stay safe.
        let browser = WindowInfo {
            hwnd: 2,
            title: "Chrome".into(),
            process_name: "chrome.exe".into(),
            bounds: Rect::new(0, 0, 1280, 720),
            is_foreground: true,
            is_minimized: false,
        };
        let board_meeting = AgentAction::TypeText {
            text: "board meeting".into(),
            submit: true,
        };
        assert!(
            !evaluate_action_safety(
                "search",
                &board_meeting,
                None,
                &[],
                Some(&browser),
                &cfg,
                None
            )
            .await
            .require_confirmation
        );

        // Short destructive TypeText with submit or embedded newline in terminal requires confirmation.
        let term = WindowInfo {
            hwnd: 1,
            title: "Command Prompt".into(),
            process_name: "cmd.exe".into(),
            bounds: Rect::new(0, 0, 800, 600),
            is_foreground: true,
            is_minimized: false,
        };
        let short_del = AgentAction::TypeText {
            text: "del /f C:\\x".into(),
            submit: true,
        };
        assert!(
            evaluate_action_safety("type", &short_del, None, &[], Some(&term), &cfg, None)
                .await
                .require_confirmation
        );
        let nl_del = AgentAction::TypeText {
            text: "rm -rf /\n".into(),
            submit: false,
        };
        assert!(
            evaluate_action_safety("type", &nl_del, None, &[], Some(&term), &cfg, None)
                .await
                .require_confirmation
        );

        let term_cmd = AgentAction::TypeText {
            text: "whoami".into(),
            submit: true,
        };
        assert!(
            evaluate_action_safety("run", &term_cmd, None, &[], Some(&term), &cfg, None)
                .await
                .require_confirmation
        );

        // Spaced / side-specific Alt+F4 and WindowCommand::Close require confirmation.
        let spaced_f4 = AgentAction::PressKeys {
            keys: " LAlt + F4 ".into(),
        };
        assert!(
            evaluate_action_safety("close", &spaced_f4, None, &[], None, &cfg, None)
                .await
                .require_confirmation
        );
        let win_close = AgentAction::WindowControl {
            command: WindowCommand::Close,
        };
        assert!(
            evaluate_action_safety("close", &win_close, None, &[], None, &cfg, None)
                .await
                .require_confirmation
        );

        // OpenApp targeting powershell with args requires confirmation.
        let open_ps = AgentAction::OpenApp {
            name_or_path: "C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe".into(),
            args: vec!["-Command".into(), "calc".into()],
        };
        assert!(is_shell_interpreter_app("powershell.exe"));
        assert!(
            evaluate_action_safety("open ps", &open_ps, None, &[], None, &cfg, None)
                .await
                .require_confirmation
        );
    }
}
