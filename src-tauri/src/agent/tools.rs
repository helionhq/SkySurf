//! Tool definitions shared by every provider, and parsing of the model's calls into actions.

use crate::computer::{MouseBtn, ScrollDir};
use serde_json::{json, Value};

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Click {
        x: f64,
        y: f64,
        button: MouseBtn,
        count: u32,
        hold: String,
    },
    MoveMouse {
        x: f64,
        y: f64,
    },
    Drag {
        from: (f64, f64),
        to: (f64, f64),
    },
    Scroll {
        x: f64,
        y: f64,
        dir: ScrollDir,
        amount: i32,
    },
    TypeText {
        text: String,
        enter: bool,
    },
    PressKeys {
        keys: String,
        repeat: u32,
    },
    Wait {
        secs: f64,
    },
    Zoom {
        region: [f64; 4],
    },
    OpenApp {
        name: String,
    },
    OpenUrl {
        url: String,
    },
    RunShell {
        command: String,
    },
    Done {
        summary: String,
    },
}

impl Action {
    /// Short human label for the status pill.
    pub fn label(&self) -> String {
        fn clip(s: &str, n: usize) -> String {
            let s = s.trim().replace('\n', " ");
            if s.chars().count() > n {
                format!("{}…", s.chars().take(n).collect::<String>())
            } else {
                s
            }
        }
        match self {
            Action::Click {
                button: MouseBtn::Right,
                ..
            } => "Right-clicking".into(),
            Action::Click { count: 2, .. } => "Double-clicking".into(),
            Action::Click { count: 3, .. } => "Triple-clicking".into(),
            Action::Click { .. } => "Clicking".into(),
            Action::MoveMouse { .. } => "Moving the cursor".into(),
            Action::Drag { .. } => "Dragging".into(),
            Action::Scroll { dir, .. } => format!(
                "Scrolling {}",
                match dir {
                    ScrollDir::Up => "up",
                    ScrollDir::Down => "down",
                    ScrollDir::Left => "left",
                    ScrollDir::Right => "right",
                }
            ),
            Action::TypeText { .. } => "Typing".into(),
            Action::PressKeys { keys, .. } => format!("Pressing {}", pretty_keys(keys)),
            Action::Wait { .. } => "Waiting for the screen".into(),
            Action::Zoom { .. } => "Looking closer".into(),
            Action::OpenApp { name } => format!("Opening {}", clip(name, 40)),
            Action::OpenUrl { url } => format!("Opening {}", clip(url_host(url), 40)),
            Action::RunShell { .. } => "Running a command".into(),
            Action::Done { .. } => "Done".into(),
        }
    }

    pub fn icon(&self) -> &'static str {
        match self {
            Action::Click { .. } | Action::MoveMouse { .. } | Action::Drag { .. } => "cursor",
            Action::Scroll { .. } => "scroll",
            Action::TypeText { .. } => "type",
            Action::PressKeys { .. } => "key",
            Action::Wait { .. } => "wait",
            Action::Zoom { .. } => "zoom",
            Action::OpenApp { .. } | Action::OpenUrl { .. } => "open",
            Action::RunShell { .. } => "terminal",
            Action::Done { .. } => "done",
        }
    }

    /// True if the screen likely changed and needs a moment to settle before a screenshot.
    pub fn changes_screen(&self) -> bool {
        !matches!(
            self,
            Action::Zoom { .. } | Action::Done { .. } | Action::Wait { .. }
        )
    }
}

fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    host.strip_prefix("www.").unwrap_or(host)
}

fn pretty_keys(keys: &str) -> String {
    keys.split('+')
        .map(|k| {
            let k = k.trim();
            match k.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => "Ctrl".to_string(),
                "alt" => "Alt".to_string(),
                "shift" => "Shift".to_string(),
                "win" | "super" | "meta" | "windows" => "Win".to_string(),
                "return" | "enter" => "Enter".to_string(),
                "esc" | "escape" => "Esc".to_string(),
                _ if k.chars().count() == 1 => k.to_uppercase(),
                _ => {
                    let mut c = k.chars();
                    c.next()
                        .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                        .unwrap_or_default()
                }
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

/// Generic JSON-schema tool specs: (name, description, parameters).
pub fn tool_specs(
    allow_shell: bool,
    supports_zoom: bool,
) -> Vec<(&'static str, &'static str, Value)> {
    let xy = |desc: &str| {
        json!({
            "x": {"type": "number", "description": format!("X in screenshot pixels{desc}")},
            "y": {"type": "number", "description": format!("Y in screenshot pixels{desc}")},
        })
    };
    let mut click_props = xy(" (center of the target)");
    click_props["button"] = json!({"type": "string", "enum": ["left", "right", "middle"], "description": "Mouse button. Default left."});
    click_props["clicks"] = json!({"type": "integer", "enum": [1, 2, 3], "description": "1 = click, 2 = double-click, 3 = triple-click. Default 1."});
    click_props["hold_keys"] = json!({"type": "string", "description": "Optional modifier keys held during the click, e.g. \"ctrl\" or \"shift\"."});

    let mut scroll_props = xy(" where the wheel should scroll");
    scroll_props["direction"] = json!({"type": "string", "enum": ["up", "down", "left", "right"]});
    scroll_props["amount"] = json!({"type": "integer", "description": "Wheel notches, 1-15. About 3 notches is one third of a page. Default 5."});

    let mut tools = vec![
        (
            "click",
            "Move the mouse to (x, y) and click. Coordinates are pixels in the most recent screenshot.",
            json!({"type": "object", "properties": click_props, "required": ["x", "y"]}),
        ),
        (
            "type_text",
            "Type text at the current keyboard focus (click the field first if it is not focused). Set press_enter to submit afterwards.",
            json!({"type": "object", "properties": {
                "text": {"type": "string"},
                "press_enter": {"type": "boolean", "description": "Press Enter after typing. Default false."}
            }, "required": ["text"]}),
        ),
        (
            "press_keys",
            "Press a key or shortcut, e.g. \"enter\", \"esc\", \"tab\", \"ctrl+l\", \"ctrl+shift+t\", \"alt+tab\", \"win\", \"win+d\", \"alt+f4\", \"volumeup\", \"playpause\".",
            json!({"type": "object", "properties": {
                "keys": {"type": "string"},
                "repeat": {"type": "integer", "description": "How many times to press it. Default 1."}
            }, "required": ["keys"]}),
        ),
        (
            "scroll",
            "Scroll the mouse wheel at (x, y).",
            json!({"type": "object", "properties": scroll_props, "required": ["x", "y", "direction"]}),
        ),
        (
            "drag",
            "Press the left button at (from_x, from_y), drag to (to_x, to_y) and release. For sliders, moving windows, selecting text, drag-and-drop.",
            json!({"type": "object", "properties": {
                "from_x": {"type": "number"}, "from_y": {"type": "number"},
                "to_x": {"type": "number"}, "to_y": {"type": "number"}
            }, "required": ["from_x", "from_y", "to_x", "to_y"]}),
        ),
        (
            "move_mouse",
            "Move the mouse to (x, y) without clicking, e.g. to reveal a hover menu or tooltip.",
            json!({"type": "object", "properties": xy(""), "required": ["x", "y"]}),
        ),
        (
            "open_app",
            "Launch an installed app by name (e.g. \"Spotify\", \"Settings\", \"Notepad\", \"File Explorer\", \"Microsoft Edge\"), or bring it to the front if already open. Much faster than clicking through the Start menu.",
            json!({"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}),
        ),
        (
            "open_url",
            "Open a URL in the default browser, a file or folder path in its default app, or a URI like ms-settings:display or mailto:.",
            json!({"type": "object", "properties": {"url": {"type": "string"}}, "required": ["url"]}),
        ),
        (
            "wait",
            "Wait for something to load before looking again.",
            json!({"type": "object", "properties": {"seconds": {"type": "number", "description": "0.5 to 10"}}, "required": ["seconds"]}),
        ),
        (
            "done",
            "Finish. Call this when the task is complete, when you have answered the question, when you need the user's input, or when the request was not meant for you. The summary is shown and spoken to the user.",
            json!({"type": "object", "properties": {
                "summary": {"type": "string", "description": "One or two short sentences: what you did, the answer, or the question you need answered. Use \"(ignored)\" if the input was not a request for you."}
            }, "required": ["summary"]}),
        ),
    ];
    if supports_zoom {
        tools.push((
            "zoom",
            "Look at a region of the screen at full resolution to read small text. Region corners are screenshot pixels.",
            json!({"type": "object", "properties": {
                "x0": {"type": "number"}, "y0": {"type": "number"},
                "x1": {"type": "number"}, "y1": {"type": "number"}
            }, "required": ["x0", "y0", "x1", "y1"]}),
        ));
    }
    if allow_shell {
        tools.push((
            "run_powershell",
            "Run a PowerShell command and get its output (60 s limit). Great for files and folders, system info, settings, launching things with Start-Process, and anything faster done by command than by clicking.",
            json!({"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}),
        ));
    }
    tools
}

fn num(v: &Value, key: &str) -> Option<f64> {
    match v.get(key)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn req_num(v: &Value, key: &str) -> Result<f64, String> {
    num(v, key).ok_or_else(|| format!("missing number `{key}`"))
}

fn string(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(|s| s.as_str()).map(str::to_string)
}

/// Parses one tool call. Accepts `coordinate: [x, y]` as an alternative to `x`/`y`.
pub fn parse_call(name: &str, args: &Value) -> Result<Action, String> {
    let point = |prefix: &str| -> Result<(f64, f64), String> {
        if prefix.is_empty() {
            if let Some(arr) = args.get("coordinate").and_then(|c| c.as_array()) {
                if arr.len() == 2 {
                    if let (Some(x), Some(y)) = (arr[0].as_f64(), arr[1].as_f64()) {
                        return Ok((x, y));
                    }
                }
            }
            Ok((req_num(args, "x")?, req_num(args, "y")?))
        } else {
            Ok((
                req_num(args, &format!("{prefix}_x"))?,
                req_num(args, &format!("{prefix}_y"))?,
            ))
        }
    };
    let action = match name {
        "click" | "left_click" | "double_click" | "right_click" | "triple_click" => {
            let (x, y) = point("")?;
            let button = match (name, string(args, "button").as_deref()) {
                ("right_click", _) | (_, Some("right")) => MouseBtn::Right,
                (_, Some("middle")) => MouseBtn::Middle,
                _ => MouseBtn::Left,
            };
            let count = match name {
                "double_click" => 2,
                "triple_click" => 3,
                _ => num(args, "clicks")
                    .map(|c| c as u32)
                    .unwrap_or(1)
                    .clamp(1, 3),
            };
            Action::Click {
                x,
                y,
                button,
                count,
                hold: string(args, "hold_keys").unwrap_or_default(),
            }
        }
        "move_mouse" | "mouse_move" => {
            let (x, y) = point("")?;
            Action::MoveMouse { x, y }
        }
        "drag" | "left_click_drag" => Action::Drag {
            from: point("from")?,
            to: point("to")?,
        },
        "scroll" => {
            let (x, y) = point("")?;
            let dir = match string(args, "direction")
                .or_else(|| string(args, "scroll_direction"))
                .as_deref()
            {
                Some("up") => ScrollDir::Up,
                Some("left") => ScrollDir::Left,
                Some("right") => ScrollDir::Right,
                Some("down") | None => ScrollDir::Down,
                Some(other) => return Err(format!("unknown scroll direction `{other}`")),
            };
            let amount = num(args, "amount")
                .or_else(|| num(args, "scroll_amount"))
                .unwrap_or(5.0) as i32;
            Action::Scroll {
                x,
                y,
                dir,
                amount: amount.clamp(1, 30),
            }
        }
        "type_text" | "type" => Action::TypeText {
            text: string(args, "text").ok_or("missing `text`")?,
            enter: args
                .get("press_enter")
                .and_then(|b| b.as_bool())
                .unwrap_or(false),
        },
        "press_keys" | "key" => Action::PressKeys {
            keys: string(args, "keys")
                .or_else(|| string(args, "text"))
                .ok_or("missing `keys`")?,
            repeat: num(args, "repeat")
                .map(|r| r as u32)
                .unwrap_or(1)
                .clamp(1, 50),
        },
        "wait" => Action::Wait {
            secs: num(args, "seconds")
                .or_else(|| num(args, "duration"))
                .unwrap_or(1.0)
                .clamp(0.2, 15.0),
        },
        "zoom" => Action::Zoom {
            region: [
                req_num(args, "x0")?,
                req_num(args, "y0")?,
                req_num(args, "x1")?,
                req_num(args, "y1")?,
            ],
        },
        "open_app" => Action::OpenApp {
            name: string(args, "name").ok_or("missing `name`")?,
        },
        "open_url" => Action::OpenUrl {
            url: string(args, "url").ok_or("missing `url`")?,
        },
        "run_powershell" | "run_shell" => Action::RunShell {
            command: string(args, "command").ok_or("missing `command`")?,
        },
        "done" => Action::Done {
            summary: string(args, "summary").unwrap_or_default(),
        },
        other => return Err(format!("unknown tool `{other}`")),
    };
    Ok(action)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_click_variants() {
        let a = parse_call("click", &json!({"x": 10, "y": "20.5", "clicks": 2})).unwrap();
        assert_eq!(
            a,
            Action::Click {
                x: 10.0,
                y: 20.5,
                button: MouseBtn::Left,
                count: 2,
                hold: String::new()
            }
        );
        let b = parse_call("right_click", &json!({"coordinate": [5, 6]})).unwrap();
        assert!(matches!(
            b,
            Action::Click {
                button: MouseBtn::Right,
                ..
            }
        ));
        assert!(parse_call("click", &json!({"x": 1})).is_err());
    }

    #[test]
    fn parses_misc() {
        assert_eq!(
            parse_call("press_keys", &json!({"keys": "ctrl+s"})).unwrap(),
            Action::PressKeys {
                keys: "ctrl+s".into(),
                repeat: 1
            }
        );
        assert!(matches!(
            parse_call("scroll", &json!({"x":1,"y":2,"direction":"up"})).unwrap(),
            Action::Scroll {
                dir: ScrollDir::Up,
                amount: 5,
                ..
            }
        ));
        assert!(parse_call("fly", &json!({})).is_err());
        assert_eq!(
            Action::PressKeys {
                keys: "ctrl+shift+t".into(),
                repeat: 1
            }
            .label(),
            "Pressing Ctrl+Shift+T"
        );
    }
}
