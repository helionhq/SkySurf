use regex::Regex;
use skysurf_core::{AgentAction, MediaCommand, WindowCommand};
use std::sync::OnceLock;

/// Result of Tier-0 deterministic local command parsing (<1ms, zero API calls).
#[derive(Debug, Clone, PartialEq)]
pub enum FastPathMatch {
    /// Execute a single instant OS action and finish immediately.
    Action {
        action: AgentAction,
        summary: String,
    },
    /// User asked to cancel/stop any active action.
    Cancel,
}

/// Attempts to parse an unmistakable, single-intent desktop command locally in <1ms.
/// Carefully defers compound commands ("open chrome and search for ...") to Tier-1 / Tier-2.
pub fn try_match_fast_path(raw_input: &str) -> Option<FastPathMatch> {
    let raw_stripped = strip_polite_wrappers(raw_input);
    // Strip terminal sentence punctuation BEFORE polite wrappers for command-only matching
    // (so "stop please!" -> "stop please" -> "stop"), while keeping `raw_stripped` intact for
    // URL and search payloads.
    let cmd_stripped =
        strip_polite_wrappers(raw_input.trim().trim_end_matches(['!', '.', '?', ',', ';']));
    let cleaned = normalize_command_words(&cmd_stripped);
    if cleaned.is_empty() {
        return None;
    }

    // Immediate abort/stop commands
    if matches!(
        cleaned.as_str(),
        "stop" | "cancel" | "abort" | "never mind" | "nevermind" | "stop skysurf" | "cancel that"
    ) {
        return Some(FastPathMatch::Cancel);
    }

    // Reject obvious multi-step / compound instructions so the full brain handles them
    if is_compound_request(&cleaned) {
        return None;
    }

    // Clear annotations
    if matches!(
        cleaned.as_str(),
        "clear annotations"
            | "clear overlay"
            | "hide annotations"
            | "remove annotations"
            | "clear highlights"
            | "clear drawings"
    ) {
        return Some(FastPathMatch::Action {
            action: AgentAction::ClearAnnotations,
            summary: "Cleared screen annotations".to_string(),
        });
    }

    // Volume & Media controls
    if let Some(m) = match_media(&cleaned) {
        return Some(m);
    }

    // Window management controls
    if let Some(m) = match_window(&cleaned) {
        return Some(m);
    }

    // Instant keyboard shortcuts / scrolling
    if let Some(m) = match_shortcut(&cleaned) {
        return Some(m);
    }

    // Instant web search preserving original query casing ("google ...", "search youtube for ...")
    if let Some(m) = match_web_search(&raw_stripped) {
        return Some(m);
    }

    // Instant URL open preserving original URL case & query ("open https://example.com/Docs/Start")
    if let Some(m) = match_open_url(&raw_stripped, &cleaned) {
        return Some(m);
    }

    // Instant known app open ("open notepad", "launch chrome", "open settings")
    if let Some(m) = match_open_known_app(&cleaned) {
        return Some(m);
    }

    None
}

/// Strips polite prefixes/suffixes case-insensitively while preserving the original
/// casing and punctuation of any embedded URL or search payload.
fn strip_polite_wrappers(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    loop {
        let lower = s.to_ascii_lowercase();
        let mut changed = false;
        for prefix in [
            "hey skysurf ",
            "skysurf ",
            "please ",
            "can you ",
            "could you ",
            "would you ",
            "just ",
        ] {
            if lower.starts_with(prefix) {
                s = s[prefix.len()..].trim_start().to_string();
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
    loop {
        let lower = s.to_ascii_lowercase();
        let mut changed = false;
        for suffix in [" please", " for me", " right now", " now"] {
            if lower.ends_with(suffix) {
                let keep = s.len() - suffix.len();
                s = s[..keep].trim_end().to_string();
                changed = true;
                break;
            }
        }
        if !changed {
            break;
        }
    }
    s
}

fn normalize_command_words(raw_stripped: &str) -> String {
    let s = raw_stripped
        .trim()
        .trim_end_matches(['.', '!', '?', ',', ';'])
        .to_ascii_lowercase();
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_compound_request(s: &str) -> bool {
    // Allow "play and pause" / "search for X and Y" only when explicitly matched elsewhere;
    // block multi-step verbs joined by "and then", "then", " and open", " and search", etc.
    if s.contains(" then ") || s.contains(" after that ") {
        return true;
    }
    let multi_step_connectors = [
        " and open ",
        " and go ",
        " and search ",
        " and click ",
        " and type ",
        " and play ",
        " and find ",
        " and close ",
        " and send ",
        " and write ",
        " and look ",
        " and check ",
        " and turn ",
        " and enable ",
        " and disable ",
        " and switch ",
        " and show ",
        " to find ",
        " to search ",
    ];
    multi_step_connectors.iter().any(|c| s.contains(c))
}

fn match_media(s: &str) -> Option<FastPathMatch> {
    let (cmd, repeat, summary) = match s {
        "volume up" | "turn up volume" | "turn up the volume" | "turn the volume up" | "louder"
        | "increase volume" | "raise volume" => (MediaCommand::VolumeUp, 3, "Turned volume up"),
        "volume down"
        | "turn down volume"
        | "turn down the volume"
        | "turn the volume down"
        | "quieter"
        | "lower volume"
        | "decrease volume"
        | "softer" => (MediaCommand::VolumeDown, 3, "Turned volume down"),
        "toggle mute" | "toggle audio mute" | "toggle sound mute" => {
            (MediaCommand::VolumeMute, 1, "Toggled audio mute")
        }
        "play pause" | "toggle play" | "toggle pause" | "toggle playback" => {
            (MediaCommand::PlayPause, 1, "Toggled play / pause")
        }
        "next track" | "next song" | "skip song" | "skip track" => {
            (MediaCommand::NextTrack, 1, "Skipped to next track")
        }
        "previous track" | "previous song" | "last song" | "prev track" => {
            (MediaCommand::PreviousTrack, 1, "Went to previous track")
        }
        _ => return None,
    };

    Some(FastPathMatch::Action {
        action: AgentAction::MediaControl {
            command: cmd,
            repeat,
        },
        summary: summary.to_string(),
    })
}

fn match_window(s: &str) -> Option<FastPathMatch> {
    let (cmd, summary) = match s {
        "minimize" | "minimize window" | "minimize this" | "minimize this window" => {
            (WindowCommand::Minimize, "Minimized window")
        }
        "maximize"
        | "maximize window"
        | "maximize this"
        | "maximize this window"
        | "full screen window"
        | "make window full screen" => (WindowCommand::Maximize, "Maximized window"),
        "restore window" | "unmaximize" | "unmaximize window" => {
            (WindowCommand::Restore, "Restored window")
        }
        "close window" | "close this window" | "close app" => {
            (WindowCommand::Close, "Closed window")
        }
        "snap left" | "snap window left" | "move window left" | "dock left" => {
            (WindowCommand::SnapLeft, "Snapped window left")
        }
        "snap right" | "snap window right" | "move window right" | "dock right" => {
            (WindowCommand::SnapRight, "Snapped window right")
        }
        "show desktop" | "minimize all" | "minimize everything" | "go to desktop" => {
            (WindowCommand::ShowDesktop, "Showing desktop")
        }
        "switch window" | "next window" | "alt tab" | "switch app" => {
            (WindowCommand::SwitchNext, "Switched window")
        }
        "lock screen" | "lock computer" | "lock pc" | "lock windows" => {
            (WindowCommand::LockScreen, "Locked screen")
        }
        _ => return None,
    };

    Some(FastPathMatch::Action {
        action: AgentAction::WindowControl { command: cmd },
        summary: summary.to_string(),
    })
}

fn match_shortcut(s: &str) -> Option<FastPathMatch> {
    if matches!(s, "scroll down" | "page down") {
        return Some(FastPathMatch::Action {
            action: AgentAction::Scroll {
                x: None,
                y: None,
                delta_y: -6,
                delta_x: 0,
            },
            summary: "Scrolled down".to_string(),
        });
    }
    if matches!(s, "scroll up" | "page up") {
        return Some(FastPathMatch::Action {
            action: AgentAction::Scroll {
                x: None,
                y: None,
                delta_y: 6,
                delta_x: 0,
            },
            summary: "Scrolled up".to_string(),
        });
    }

    let (keys, summary) = match s {
        "copy" | "copy that" | "copy this" => ("ctrl+c", "Copied selection"),
        "paste" | "paste that" | "paste here" => ("ctrl+v", "Pasted from clipboard"),
        "cut" | "cut that" => ("ctrl+x", "Cut selection"),
        "undo" | "undo that" => ("ctrl+z", "Undid last action"),
        "redo" | "redo that" => ("ctrl+y", "Redid action"),
        "select all" => ("ctrl+a", "Selected all"),
        "save" | "save file" => ("ctrl+s", "Saved file"),
        "new tab" | "open new tab" => ("ctrl+t", "Opened new tab"),
        "close tab" | "close this tab" => ("ctrl+w", "Closed tab"),
        "reopen tab" | "reopen closed tab" => ("ctrl+shift+t", "Reopened closed tab"),
        "refresh" | "reload" | "reload page" | "refresh page" => ("f5", "Refreshed"),
        "go back" | "navigate back" => ("alt+left", "Navigated back"),
        "go forward" | "navigate forward" => ("alt+right", "Navigated forward"),
        "take screenshot" | "screenshot" | "snip screen" => {
            ("win+shift+s", "Opened Snipping overlay")
        }
        "press enter" | "hit enter" => ("enter", "Pressed Enter"),
        "press escape" | "hit escape" => ("esc", "Pressed Escape"),
        _ => return None,
    };

    Some(FastPathMatch::Action {
        action: AgentAction::PressKeys {
            keys: keys.to_string(),
        },
        summary: summary.to_string(),
    })
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let lower = s.to_ascii_lowercase();
    lower.starts_with(prefix).then(|| &s[prefix.len()..])
}

fn match_web_search(raw_stripped: &str) -> Option<FastPathMatch> {
    let trimmed = raw_stripped.trim().trim_end_matches(['!', '?']);
    for prefix in ["google ", "search google for ", "search the web for "] {
        if let Some(query) = strip_prefix_ci(trimmed, prefix) {
            let q = query.trim();
            if !q.is_empty() {
                let encoded = url_encode_query(q);
                return Some(FastPathMatch::Action {
                    action: AgentAction::OpenUrl {
                        url: format!("https://www.google.com/search?q={encoded}"),
                    },
                    summary: format!("Searching Google for \"{q}\""),
                });
            }
        }
    }
    for prefix in ["search youtube for ", "youtube search "] {
        if let Some(query) = strip_prefix_ci(trimmed, prefix) {
            let q = query.trim();
            if !q.is_empty() {
                let encoded = url_encode_query(q);
                return Some(FastPathMatch::Action {
                    action: AgentAction::OpenUrl {
                        url: format!("https://www.youtube.com/results?search_query={encoded}"),
                    },
                    summary: format!("Searching YouTube for \"{q}\""),
                });
            }
        }
    }
    None
}

fn match_open_url(raw_stripped: &str, cleaned_lower: &str) -> Option<FastPathMatch> {
    static DOMAIN_RE: OnceLock<Regex> = OnceLock::new();
    let re = DOMAIN_RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:open|go to|visit|browse to)\s+((?:https?://)?[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+(?:/\S*)?)$")
            .expect("valid domain regex")
    });

    if let Some(caps) = re.captures(raw_stripped.trim()) {
        let raw_url = caps.get(1)?.as_str();
        let lower_url = raw_url.to_ascii_lowercase();
        let url = if lower_url.starts_with("http://") || lower_url.starts_with("https://") {
            raw_url.to_string()
        } else {
            format!("https://{raw_url}")
        };
        return Some(FastPathMatch::Action {
            action: AgentAction::OpenUrl { url },
            summary: format!("Opened {raw_url}"),
        });
    }

    // Friendly well-known single-site shortcuts
    let site = match cleaned_lower {
        "open youtube" | "go to youtube" => Some(("https://www.youtube.com", "YouTube")),
        "open gmail" | "go to gmail" => Some(("https://mail.google.com", "Gmail")),
        "open github" | "go to github" => Some(("https://github.com", "GitHub")),
        "open reddit" | "go to reddit" => Some(("https://www.reddit.com", "Reddit")),
        "open chatgpt" | "go to chatgpt" => Some(("https://chatgpt.com", "ChatGPT")),
        _ => None,
    };
    if let Some((url, name)) = site {
        return Some(FastPathMatch::Action {
            action: AgentAction::OpenUrl {
                url: url.to_string(),
            },
            summary: format!("Opened {name}"),
        });
    }

    None
}

fn match_open_known_app(s: &str) -> Option<FastPathMatch> {
    let target = s
        .strip_prefix("open ")
        .or_else(|| s.strip_prefix("launch "))
        .or_else(|| s.strip_prefix("start "))?;
    let target = target.trim().trim_start_matches("the ");

    let canonical = match target {
        "chrome" | "google chrome" => "chrome",
        "edge" | "microsoft edge" => "edge",
        "firefox" | "mozilla firefox" => "firefox",
        "brave" | "brave browser" => "brave",
        "notepad" => "notepad",
        "calculator" | "calc" => "calc",
        "settings" | "windows settings" | "system settings" => "settings",
        "explorer" | "file explorer" | "files" => "explorer",
        "terminal" | "windows terminal" => "wt",
        "powershell" => "powershell",
        "cmd" | "command prompt" => "cmd",
        "vscode" | "vs code" | "visual studio code" | "code" => "code",
        "spotify" => "spotify",
        "discord" => "discord",
        "slack" => "slack",
        "paint" | "ms paint" => "mspaint",
        "task manager" => "taskmgr",
        "snipping tool" => "snippingtool",
        "word" | "microsoft word" => "winword",
        "excel" | "microsoft excel" => "excel",
        "powerpoint" | "microsoft powerpoint" => "powerpnt",
        "outlook" | "microsoft outlook" => "outlook",
        "teams" | "microsoft teams" => "ms-teams",
        "steam" => "steam",
        "obs" | "obs studio" => "obs64",
        "vlc" => "vlc",
        _ => return None,
    };

    Some(FastPathMatch::Action {
        action: AgentAction::OpenApp {
            name_or_path: canonical.to_string(),
            args: Vec::new(),
        },
        summary: format!("Opened {target}"),
    })
}

fn url_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => {
                out.push_str(&format!("%{b:02X}"));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_simple_local_commands_instantly() {
        assert!(matches!(
            try_match_fast_path("Please turn the volume up!"),
            Some(FastPathMatch::Action {
                action: AgentAction::MediaControl {
                    command: MediaCommand::VolumeUp,
                    ..
                },
                ..
            })
        ));

        assert!(matches!(
            try_match_fast_path("open calculator"),
            Some(FastPathMatch::Action {
                action: AgentAction::OpenApp { name_or_path, .. },
                ..
            }) if name_or_path == "calc"
        ));

        assert!(matches!(
            try_match_fast_path("google weather in tokyo"),
            Some(FastPathMatch::Action {
                action: AgentAction::OpenUrl { url },
                ..
            }) if url.contains("weather+in+tokyo")
        ));

        assert!(matches!(
            try_match_fast_path("open https://example.com/Docs/ReportA?Tab=Overview"),
            Some(FastPathMatch::Action {
                action: AgentAction::OpenUrl { url },
                ..
            }) if url == "https://example.com/Docs/ReportA?Tab=Overview"
        ));

        assert!(matches!(
            try_match_fast_path("scroll down"),
            Some(FastPathMatch::Action {
                action: AgentAction::Scroll {
                    x: None,
                    y: None,
                    delta_y: -6,
                    ..
                },
                ..
            })
        ));

        assert!(matches!(
            try_match_fast_path("toggle mute"),
            Some(FastPathMatch::Action {
                action: AgentAction::MediaControl {
                    command: MediaCommand::VolumeMute,
                    ..
                },
                ..
            })
        ));

        assert!(matches!(
            try_match_fast_path("stop"),
            Some(FastPathMatch::Cancel)
        ));
        assert!(matches!(
            try_match_fast_path("stop please!"),
            Some(FastPathMatch::Cancel)
        ));
        assert!(matches!(
            try_match_fast_path("cancel, please."),
            Some(FastPathMatch::Cancel)
        ));
    }

    #[test]
    fn defers_compound_or_visual_commands_to_ai_tiers() {
        assert!(try_match_fast_path("mute").is_none());
        assert!(try_match_fast_path("unmute").is_none());
        assert!(try_match_fast_path("pause").is_none());
        assert!(try_match_fast_path("play").is_none());
        assert!(try_match_fast_path("open settings and turn on dark mode").is_none());
        assert!(try_match_fast_path("open chrome and search for flights to paris").is_none());
        assert!(try_match_fast_path("where is the export button?").is_none());
        assert!(try_match_fast_path("click the blue submit button").is_none());
    }
}
