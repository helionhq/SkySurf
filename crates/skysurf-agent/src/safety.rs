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

pub use skysurf_core::is_shell_interpreter_app;

/// What the platform determined an `OpenApp` would actually launch (Windows resolves friendly
/// names through aliases and Start-menu shortcuts whose targets the requested name cannot reveal).
#[derive(Debug, Clone, Copy)]
pub enum LaunchResolution<'a> {
    /// No platform resolution performed: classify the requested name only.
    RequestedNameOnly,
    /// Every candidate the launch may attempt, in order; `None` = target could not be determined
    /// (e.g. an unresolvable shortcut).
    Candidates(&'a [Option<String>]),
}

impl<'a> LaunchResolution<'a> {
    /// First resolved candidate target that is a shell/script interpreter, if any.
    pub fn interpreter_target(&self) -> Option<&'a str> {
        match self {
            Self::Candidates(c) => c
                .iter()
                .flatten()
                .map(String::as_str)
                .find(|t| is_shell_interpreter_app(t)),
            Self::RequestedNameOnly => None,
        }
    }

    /// True when some candidate the launch may reach has an undeterminable target.
    pub fn has_unresolvable(&self) -> bool {
        matches!(self, Self::Candidates(c) if c.iter().any(Option::is_none))
    }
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
    evaluate_action_safety_with_launch(
        user_goal,
        action,
        latest_screenshot_b64,
        ui_elements,
        active_window,
        cfg,
        subq,
        LaunchResolution::RequestedNameOnly,
    )
    .await
}

/// Like [`evaluate_action_safety`], additionally applying the shell/confirmation policy to the
/// platform-resolved launch target(s) of an `OpenApp` action.
#[allow(clippy::too_many_arguments)]
pub async fn evaluate_action_safety_with_launch(
    user_goal: &str,
    action: &AgentAction,
    latest_screenshot_b64: Option<&str>,
    ui_elements: &[UiElement],
    active_window: Option<&WindowInfo>,
    cfg: &Config,
    subq: Option<&SubqClient>,
    launch: LaunchResolution<'_>,
) -> SafetyVerdict {
    if !cfg.safety.require_confirm_high_risk {
        return SafetyVerdict::allow();
    }

    // Non-mutating / observation / annotation actions are always instant-safe
    if !action.mutates_desktop() {
        return SafetyVerdict::allow();
    }

    // Local fast heuristic check backed by trusted UIA & active-window metadata
    let local = quick_heuristic_risk_with_launch(action, ui_elements, active_window, launch);
    match local {
        LocalRisk::AlwaysSafe => SafetyVerdict::allow(),
        LocalRisk::DefinitelyHigh(reason) => SafetyVerdict {
            require_confirmation: true,
            risk_level: RiskLevel::High,
            reason,
        },
        LocalRisk::NeedsReview(hint) => {
            // An unverified click with no current screenshot of the target window cannot be
            // safely cleared by multimodal review: fail closed to user confirmation.
            let missing_visual_for_click =
                matches!(action, AgentAction::Click { .. }) && latest_screenshot_b64.is_none();
            // Escalate to SubQ Snap 1.3 multimodal safety gate if available
            if !missing_visual_for_click && cfg.decision.safety_gate_enabled {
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

/// Returns true when `text` contains a destructive shell command at a command-token
/// boundary, including destructive commands passed as arguments to recognized shell or script
/// interpreters (e.g. `powershell -Command "Remove-Item ..."` or `cmd /c del ...`), without
/// matching accidental substrings inside ordinary prose like `"board meeting"`.
fn contains_destructive_command(text: &str) -> bool {
    contains_destructive_command_inner(text, 0, false)
}

/// Result of scanning free-form command text for destructive commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandScan {
    /// No destructive command token at any boundary.
    Clean,
    /// A destructive token appears only after a delimiter that sits inside quoted literal text
    /// (e.g. `git commit -m "fix (del handling)"`), so it may be an argument rather than a command.
    Ambiguous,
    /// A destructive command at a real statement/block/subexpression boundary (or quoting could
    /// not be tracked reliably).
    Destructive,
}

/// Classifies command text: the naive delimiter scan decides whether anything destructive-looking
/// is present at all, and a quote-aware scan decides whether it is at a real command boundary.
/// The quote-aware pass can only downgrade `Destructive` to `Ambiguous` (review), never to `Clean`.
fn classify_command_text(text: &str) -> CommandScan {
    if !contains_destructive_command_inner(text, 0, false) {
        CommandScan::Clean
    } else if contains_destructive_command_inner(text, 0, true) {
        CommandScan::Destructive
    } else {
        CommandScan::Ambiguous
    }
}

const COMMAND_DELIMITERS: [char; 10] = ['\n', '\r', ';', '|', '&', '`', '{', '}', '(', ')'];

/// Splits `lower` on command delimiters that are OUTSIDE quoted literals, while still treating
/// `$( ... )` inside double quotes as an executable subexpression. Newlines always split and reset
/// quoting. Returns `None` when quoting cannot be tracked reliably (escaped quotes, backticks, or
/// unbalanced quotes) so callers fall back to the conservative naive split.
fn split_segments_quote_aware(lower: &str) -> Option<Vec<String>> {
    if lower.contains('`')
        || lower.contains("\\\"")
        || lower.contains("\\'")
        || lower.contains("^\"")
    {
        return None;
    }
    #[derive(Clone, Copy)]
    enum Ctx {
        Single,
        Double,
        SubExpr(u32),
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut stack: Vec<Ctx> = Vec::new();
    let chars: Vec<char> = lower.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\n' || ch == '\r' {
            out.push(std::mem::take(&mut cur));
            stack.clear();
            i += 1;
            continue;
        }
        match stack.last().copied() {
            Some(Ctx::Single) => {
                cur.push(ch);
                if ch == '\'' {
                    stack.pop();
                }
            }
            Some(Ctx::Double) => {
                if ch == '$' && chars.get(i + 1) == Some(&'(') {
                    cur.push('$');
                    out.push(std::mem::take(&mut cur));
                    stack.push(Ctx::SubExpr(1));
                    i += 2;
                    continue;
                }
                cur.push(ch);
                if ch == '"' {
                    stack.pop();
                }
            }
            top => {
                if ch == '"' {
                    stack.push(Ctx::Double);
                    cur.push(ch);
                } else if ch == '\'' {
                    stack.push(Ctx::Single);
                    cur.push(ch);
                } else if COMMAND_DELIMITERS.contains(&ch) {
                    out.push(std::mem::take(&mut cur));
                    if let Some(Ctx::SubExpr(d)) = top {
                        let next = match ch {
                            '(' => d + 1,
                            ')' => d - 1,
                            _ => d,
                        };
                        stack.pop();
                        if next > 0 {
                            stack.push(Ctx::SubExpr(next));
                        }
                    }
                } else {
                    cur.push(ch);
                }
            }
        }
        i += 1;
    }
    if !stack.is_empty() {
        // Unbalanced quoting / subexpression: cannot tell literal text from commands.
        return None;
    }
    out.push(cur);
    Some(out)
}

fn contains_destructive_command_inner(text: &str, depth: u8, quote_aware: bool) -> bool {
    if depth > 4 {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    // Split on statement, pipeline, subexpression, and block delimiters so destructive commands
    // inside PowerShell/shell blocks such as `if (Test-Path ...) { Remove-Item ... }` are always
    // inspected at their command-token boundary. In quote-aware mode, delimiters inside quoted
    // literals (other than `$( ... )` subexpressions) do not start new commands.
    let segments: Vec<String> = if quote_aware {
        match split_segments_quote_aware(&lower) {
            Some(segs) => segs,
            None => return contains_destructive_command_inner(text, depth, false),
        }
    } else {
        lower
            .split(COMMAND_DELIMITERS)
            .map(str::to_string)
            .collect()
    };
    for raw_segment in &segments {
        let mut s = raw_segment.trim();
        // Strip leading subshell / prompt / invocation markers (`$`, `.`, `@`, `!`) and quotes.
        s = s.trim_start_matches(['$', '.', '@', '!', ' ']);
        if (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
            || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
        {
            s = s[1..s.len() - 1].trim();
        }
        if s.is_empty() {
            continue;
        }
        // Unwrap leading shell/batch control-flow keywords (e.g. `then rm ...`, `do del ...`,
        // `if exist foo.txt del /f foo.txt`, `for %f in ... do del %f`).
        if let Some(after_do) = s.find(" do ") {
            let tail = s[after_do + 4..].trim();
            if !tail.is_empty() && contains_destructive_command_inner(tail, depth + 1, quote_aware)
            {
                return true;
            }
        }
        loop {
            let (kw, rest) = split_leading_token(s);
            match kw {
                "then" | "else" | "do" | "try" | "catch" | "finally" if !rest.is_empty() => {
                    s = rest;
                }
                "if" if !rest.is_empty() => {
                    // CMD `if [not] exist <path> <cmd>` or `if [not] defined <var> <cmd>`
                    let mut r = rest;
                    let (t1, r1) = split_leading_token(r);
                    if t1 == "not" && !r1.is_empty() {
                        r = r1;
                    }
                    let (cond, after_cond) = split_leading_token(r);
                    if matches!(cond, "exist" | "defined" | "errorlevel") && !after_cond.is_empty()
                    {
                        let (_arg, cmd_rest) = split_leading_token(after_cond);
                        if !cmd_rest.is_empty() {
                            s = cmd_rest;
                            continue;
                        }
                    }
                    break;
                }
                _ => break,
            }
        }
        if s.is_empty() {
            continue;
        }
        if DESTRUCTIVE_MULTIWORD_PATTERNS
            .iter()
            .any(|pat| s.starts_with(pat) || s.contains(&format!(" {pat}")))
        {
            return true;
        }
        // Extract the leading command token (preserving quoted executable paths like `"C:\...\powershell.exe"`).
        let (first_tok, rest) = split_leading_token(s);
        let stripped = first_tok
            .trim_matches(['"', '\''])
            .rsplit(['\\', '/'])
            .next()
            .unwrap_or(first_tok);
        let cmd_name = stripped.strip_suffix(".exe").unwrap_or(stripped);
        // Also handle `del/f` (slash switch glued directly to command).
        let cmd_base = cmd_name.split('/').next().unwrap_or(cmd_name);
        if DESTRUCTIVE_CMD_TOKENS.contains(&cmd_base) {
            return true;
        }

        // If the leading token is a recognized shell/script interpreter, inspect its arguments
        // for destructive or obfuscated/encoded commands.
        if is_shell_interpreter_app(first_tok) && !rest.is_empty() {
            let arg_tokens = split_shell_args(rest);
            if inspect_interpreter_args(&arg_tokens, depth + 1, quote_aware)
                != InterpreterArgsSafety::ClearlyNonDestructive
            {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterpreterArgsSafety {
    ClearlyNonDestructive,
    DestructiveOrOpaque,
}

fn split_leading_token(s: &str) -> (&str, &str) {
    let trimmed = s.trim_start();
    if let Some(quote) = trimmed.chars().next().filter(|c| *c == '"' || *c == '\'') {
        if let Some(end_rel) = trimmed[1..].find(quote) {
            let end = 1 + end_rel + 1;
            return (&trimmed[..end], trimmed[end..].trim_start());
        }
    }
    match trimmed.find(char::is_whitespace) {
        Some(idx) => (&trimmed[..idx], trimmed[idx..].trim_start()),
        None => (trimmed, ""),
    }
}

fn split_shell_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for ch in s.chars() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
            }
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
            }
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Inspects arguments passed to a shell/script interpreter. Returns `DestructiveOrOpaque`
/// whenever the arguments contain an encoded/script flag (`-enc`, `-EncodedCommand`, `-File`),
/// invoke a destructive command (recursively checked), or pass non-benign / ambiguous flags
/// whose payload cannot be reliably proven safe.
fn inspect_interpreter_args(
    args: &[String],
    depth: u8,
    quote_aware: bool,
) -> InterpreterArgsSafety {
    if args.is_empty() {
        return InterpreterArgsSafety::ClearlyNonDestructive;
    }
    let mut i = 0usize;
    let mut extracted_commands: Vec<String> = Vec::new();
    while i < args.len() {
        let raw = args[i].trim();
        let lower = raw.to_ascii_lowercase();
        // Obfuscated/encoded or external-script execution cannot be proven safe statically.
        if matches!(
            lower.as_str(),
            "-enc" | "-e" | "-ec" | "-encodedcommand" | "-encodedarguments" | "-file" | "-f" | "/f"
        ) || lower.starts_with("-enc")
            || lower.starts_with("-encoded")
        {
            return InterpreterArgsSafety::DestructiveOrOpaque;
        }
        // Known command-introducing switches: everything following is the command payload.
        if matches!(
            lower.as_str(),
            "-command" | "-c" | "/c" | "/k" | "--command"
        ) {
            let payload = args[i + 1..].join(" ");
            if payload.trim().is_empty() {
                return InterpreterArgsSafety::DestructiveOrOpaque;
            }
            extracted_commands.push(payload);
            break;
        }
        // Known benign PowerShell/CMD startup flags that take no value.
        if matches!(
            lower.as_str(),
            "-noprofile"
                | "-nop"
                | "-noninteractive"
                | "-noni"
                | "-nologo"
                | "-nol"
                | "-sta"
                | "-mta"
                | "/q"
                | "/d"
                | "/a"
                | "/u"
        ) {
            i += 1;
            continue;
        }
        // Known startup flags that consume one following value.
        if matches!(
            lower.as_str(),
            "-windowstyle" | "-w" | "-executionpolicy" | "-ep" | "-inputformat" | "-outputformat"
        ) {
            if lower == "-executionpolicy" || lower == "-ep" {
                // Changing execution policy (e.g. Bypass) warrants mandatory confirmation.
                return InterpreterArgsSafety::DestructiveOrOpaque;
            }
            i += 2;
            continue;
        }
        // Any remaining positional argument or unrecognized switch: treat as command payload
        // and check recursively; if ambiguous/non-readonly, keep in mandatory confirmation.
        let payload = args[i..].join(" ");
        extracted_commands.push(payload);
        break;
    }

    if extracted_commands.is_empty() {
        return InterpreterArgsSafety::ClearlyNonDestructive;
    }
    for cmd in extracted_commands {
        if contains_destructive_command_inner(&cmd, depth, quote_aware) {
            return InterpreterArgsSafety::DestructiveOrOpaque;
        }
        if !is_strictly_readonly_shell_command(&cmd) {
            // Cannot reliably prove an arbitrary interpreter command is non-destructive.
            return InterpreterArgsSafety::DestructiveOrOpaque;
        }
    }
    InterpreterArgsSafety::ClearlyNonDestructive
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

#[cfg(test)]
fn quick_heuristic_risk(
    action: &AgentAction,
    ui_elements: &[UiElement],
    active_window: Option<&WindowInfo>,
) -> LocalRisk {
    quick_heuristic_risk_with_launch(
        action,
        ui_elements,
        active_window,
        LaunchResolution::RequestedNameOnly,
    )
}

fn quick_heuristic_risk_with_launch(
    action: &AgentAction,
    ui_elements: &[UiElement],
    active_window: Option<&WindowInfo>,
    launch: LaunchResolution<'_>,
) -> LocalRisk {
    match action {
        AgentAction::Scroll { .. }
        | AgentAction::FocusWindow { .. }
        | AgentAction::OpenUrl { .. }
        | AgentAction::SetClipboard { .. }
        | AgentAction::MediaControl { .. } => LocalRisk::AlwaysSafe,

        AgentAction::OpenApp { name_or_path, args } => {
            let resolved_interpreter = launch.interpreter_target();
            if is_shell_interpreter_app(name_or_path) || resolved_interpreter.is_some() {
                let name_or_path = match resolved_interpreter {
                    Some(t) if !is_shell_interpreter_app(name_or_path) => {
                        format!("{name_or_path} (resolves to {t})")
                    }
                    _ => name_or_path.clone(),
                };
                if !args.is_empty() {
                    if inspect_interpreter_args(args, 0, false)
                        != InterpreterArgsSafety::ClearlyNonDestructive
                    {
                        return LocalRisk::DefinitelyHigh(format!(
                            "Interpreter command launch requires confirmation: {name_or_path} {}",
                            args.join(" ")
                        ));
                    }
                    return LocalRisk::NeedsReview(format!(
                        "Launching shell/script interpreter with arguments: {name_or_path} {}",
                        args.join(" ")
                    ));
                }
                return LocalRisk::NeedsReview(format!(
                    "Launching shell/script interpreter: {name_or_path}"
                ));
            }
            if launch.has_unresolvable() {
                return LocalRisk::NeedsReview(format!(
                    "Launch target of `{name_or_path}` could not be resolved and classified"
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
                    if classify_command_text(text) == CommandScan::Destructive {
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
            let scan = classify_command_text(command);
            if scan == CommandScan::Destructive {
                LocalRisk::DefinitelyHigh(format!("Destructive shell command: `{command}`"))
            } else if scan == CommandScan::Ambiguous {
                LocalRisk::NeedsReview(format!(
                    "Shell command with destructive-looking quoted text: `{command}`"
                ))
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

    fn run(cmd: &str) -> AgentAction {
        AgentAction::RunCommand {
            command: cmd.into(),
            shell: "powershell".into(),
        }
    }

    #[test]
    fn quoted_literal_parentheses_downgrade_to_review_but_real_blocks_stay_high() {
        // Literal text inside quotes is not a command boundary: review, not hard-High.
        for cmd in [
            "git commit -m \"fix (del handling)\"",
            "Write-Host 'Cleanup (rm old files)'",
            "echo \"a; rm -rf /\"",
        ] {
            assert!(
                matches!(
                    quick_heuristic_risk(&run(cmd), &[], None),
                    LocalRisk::NeedsReview(_)
                ),
                "{cmd} should need review"
            );
        }
        // Real subexpressions/blocks and unreliable quoting remain DefinitelyHigh.
        for cmd in [
            "Write-Output (Remove-Item C:\\x)",
            "echo \"$(rm -rf x)\"",
            "echo \\\"; rm -rf x",
            "echo \"unterminated; rm -rf x",
            "powershell -Command \"Get-Date; Remove-Item x\"",
            "if exist C:\\temp\\old.txt (del /f C:\\temp\\old.txt)",
        ] {
            assert!(
                matches!(
                    quick_heuristic_risk(&run(cmd), &[], None),
                    LocalRisk::DefinitelyHigh(_)
                ),
                "{cmd} should stay DefinitelyHigh"
            );
        }
    }

    #[test]
    fn open_app_policy_uses_resolved_launch_targets() {
        let action = AgentAction::OpenApp {
            name_or_path: "My Tools".into(),
            args: vec![],
        };
        assert!(matches!(
            quick_heuristic_risk(&action, &[], None),
            LocalRisk::AlwaysSafe
        ));
        let targets = vec![Some("C:\\Windows\\System32\\cmd.exe".to_string())];
        assert!(matches!(
            quick_heuristic_risk_with_launch(
                &action,
                &[],
                None,
                LaunchResolution::Candidates(&targets)
            ),
            LocalRisk::NeedsReview(_)
        ));
        let unresolved = vec![Some("notepad.exe".to_string()), None];
        assert!(matches!(
            quick_heuristic_risk_with_launch(
                &action,
                &[],
                None,
                LaunchResolution::Candidates(&unresolved)
            ),
            LocalRisk::NeedsReview(_)
        ));
        let safe = vec![Some("notepad.exe".to_string())];
        assert!(matches!(
            quick_heuristic_risk_with_launch(
                &action,
                &[],
                None,
                LaunchResolution::Candidates(&safe)
            ),
            LocalRisk::AlwaysSafe
        ));
        assert!(is_shell_interpreter_app("C:\\Users\\me\\Desktop\\run.bat"));
        assert!(is_shell_interpreter_app("payload.vbs"));
        assert!(!is_shell_interpreter_app("notepad.exe"));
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

        // Destructive interpreter invocations MUST map directly to DefinitelyHigh so SubQ cannot waive them.
        let open_ps_del = AgentAction::OpenApp {
            name_or_path: "powershell.exe".into(),
            args: vec!["-Command".into(), "Remove-Item -Recurse C:\\tmp".into()],
        };
        assert!(matches!(
            quick_heuristic_risk(&open_ps_del, &[], None),
            LocalRisk::DefinitelyHigh(_)
        ));
        let run_ps_del = AgentAction::RunCommand {
            command: "powershell -NoProfile -Command \"Remove-Item -Force foo.txt\"".into(),
            shell: "powershell".into(),
        };
        assert!(matches!(
            quick_heuristic_risk(&run_ps_del, &[], None),
            LocalRisk::DefinitelyHigh(_)
        ));
        let run_ps_enc = AgentAction::RunCommand {
            command: "powershell -EncodedCommand ZQBjAGgAbwA=".into(),
            shell: "powershell".into(),
        };
        assert!(matches!(
            quick_heuristic_risk(&run_ps_enc, &[], None),
            LocalRisk::DefinitelyHigh(_)
        ));
        let term_cmd_del = AgentAction::TypeText {
            text: "cmd /c del /f secret.txt".into(),
            submit: true,
        };
        assert!(matches!(
            quick_heuristic_risk(&term_cmd_del, &[], Some(&term)),
            LocalRisk::DefinitelyHigh(_)
        ));
        // Ordinary prose containing "rd" substring in a browser must remain AlwaysSafe.
        let browser = WindowInfo {
            hwnd: 55,
            title: "Docs".into(),
            process_name: "chrome.exe".into(),
            bounds: skysurf_core::Rect::new(0, 0, 1920, 1080),
            is_foreground: true,
            is_minimized: false,
        };
        let prose = AgentAction::TypeText {
            text: "board meeting".into(),
            submit: true,
        };
        assert!(matches!(
            quick_heuristic_risk(&prose, &[], Some(&browser)),
            LocalRisk::AlwaysSafe
        ));

        // Destructive commands inside PowerShell/batch blocks MUST remain DefinitelyHigh.
        let ps_if_block = AgentAction::RunCommand {
            command: "if (Test-Path 'C:\\temp\\old.txt') { Remove-Item 'C:\\temp\\old.txt' }"
                .into(),
            shell: "powershell".into(),
        };
        assert!(matches!(
            quick_heuristic_risk(&ps_if_block, &[], None),
            LocalRisk::DefinitelyHigh(_)
        ));
        let ps_foreach = AgentAction::RunCommand {
            command: "Get-ChildItem C:\\tmp | ForEach-Object { Remove-Item $_.FullName -Force }"
                .into(),
            shell: "powershell".into(),
        };
        assert!(matches!(
            quick_heuristic_risk(&ps_foreach, &[], None),
            LocalRisk::DefinitelyHigh(_)
        ));
        let cmd_if_exist = AgentAction::RunCommand {
            command: "if exist C:\\temp\\old.txt del /f C:\\temp\\old.txt".into(),
            shell: "cmd".into(),
        };
        assert!(matches!(
            quick_heuristic_risk(&cmd_if_exist, &[], None),
            LocalRisk::DefinitelyHigh(_)
        ));
        let cmd_for_do = AgentAction::RunCommand {
            command: "for %f in (*.tmp) do del /q %f".into(),
            shell: "cmd".into(),
        };
        assert!(matches!(
            quick_heuristic_risk(&cmd_for_do, &[], None),
            LocalRisk::DefinitelyHigh(_)
        ));
    }
}
