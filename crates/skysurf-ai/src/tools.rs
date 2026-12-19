//! OpenAI-compatible tool schemas for every Skysurf desktop tool, plus a
//! forgiving parser that turns LLM tool calls into [`AgentAction`]s.

use crate::error::AiError;
use serde_json::{json, Map, Value};
use skysurf_core::{
    AgentAction, AnnotationColor, AnnotationKind, MediaCommand, MouseButton, WindowCommand,
};

/// Minimum / maximum `wait` duration accepted from the model.
pub const WAIT_MIN_MS: u64 = 50;
pub const WAIT_MAX_MS: u64 = 5_000;
/// Upper bound on the normalized screen grid.
pub const GRID_MAX: f32 = 1000.0;
/// Upper bound on `media_control.repeat`.
pub const MEDIA_REPEAT_MAX: u8 = 20;

/// Names of every tool exposed in Guide/Annotate mode.
pub const GUIDE_TOOL_NAMES: &[&str] = &[
    "annotate",
    "clear_annotations",
    "read_screen",
    "list_windows",
    "move_mouse",
    "wait",
    "done",
];

// ---------------------------------------------------------------------------
// Schema construction
// ---------------------------------------------------------------------------

fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": properties,
                "required": required,
            }
        }
    })
}

fn coord(desc: &str) -> Value {
    json!({
        "type": "number",
        "minimum": 0,
        "maximum": 1000,
        "description": desc,
    })
}

fn label_prop() -> Value {
    json!({
        "type": "string",
        "description": "Short description of the target element (2-5 words), shown on the HUD and agent cursor.",
    })
}

fn str_enum(values: &[&str], desc: &str) -> Value {
    json!({ "type": "string", "enum": values, "description": desc })
}

const GRID_NOTE: &str = "Coordinates use a normalized 0..1000 grid over the captured screen (0,0 = top-left, 1000,1000 = bottom-right).";

fn def_click() -> Value {
    tool(
        "click",
        &format!("Click at a screen position. {GRID_NOTE}"),
        json!({
            "x": coord("Horizontal position, 0..1000."),
            "y": coord("Vertical position, 0..1000."),
            "button": str_enum(&["left", "right", "middle"], "Mouse button (default left)."),
            "clicks": { "type": "integer", "enum": [1, 2], "description": "1 = single click, 2 = double click (default 1)." },
            "label": label_prop(),
        }),
        &["x", "y"],
    )
}

fn def_move_mouse() -> Value {
    tool(
        "move_mouse",
        &format!("Move the cursor to point at something without clicking. {GRID_NOTE}"),
        json!({
            "x": coord("Horizontal position, 0..1000."),
            "y": coord("Vertical position, 0..1000."),
            "label": label_prop(),
        }),
        &["x", "y"],
    )
}

fn def_drag() -> Value {
    tool(
        "drag",
        &format!("Press the left button at one point, drag, and release at another. {GRID_NOTE}"),
        json!({
            "from_x": coord("Start X, 0..1000."),
            "from_y": coord("Start Y, 0..1000."),
            "to_x": coord("End X, 0..1000."),
            "to_y": coord("End Y, 0..1000."),
            "label": label_prop(),
        }),
        &["from_x", "from_y", "to_x", "to_y"],
    )
}

fn def_type_text() -> Value {
    tool(
        "type_text",
        "Type text into the focused control.",
        json!({
            "text": { "type": "string", "description": "Exact text to type." },
            "submit": { "type": "boolean", "description": "Press Enter after typing (default false)." },
        }),
        &["text"],
    )
}

fn def_press_keys() -> Value {
    tool(
        "press_keys",
        "Press a key or key combination.",
        json!({
            "keys": { "type": "string", "description": "Combination joined with '+', e.g. \"ctrl+c\", \"alt+tab\", \"enter\", \"win+r\", \"esc\"." },
        }),
        &["keys"],
    )
}

fn def_scroll() -> Value {
    tool(
        "scroll",
        &format!(
            "Scroll the mouse wheel. Provide both `x` and `y` to scroll over a specific target, or omit both to scroll under the current pointer. {GRID_NOTE}"
        ),
        json!({
            "x": coord("Optional horizontal position to scroll over, 0..1000 (must be paired with `y`)."),
            "y": coord("Optional vertical position to scroll over, 0..1000 (must be paired with `x`)."),
            "delta_y": { "type": "integer", "description": "Wheel notches: positive scrolls up, negative scrolls down (e.g. -5)." },
            "delta_x": { "type": "integer", "description": "Horizontal notches: positive scrolls right, negative left (default 0)." },
        }),
        &["delta_y"],
    )
}

fn def_open_app() -> Value {
    tool(
        "open_app",
        "Launch an application by name (e.g. \"notepad\", \"chrome\", \"Spotify\") or full path.",
        json!({
            "name_or_path": { "type": "string", "description": "Application name, executable or absolute path." },
            "args": { "type": "array", "items": { "type": "string" }, "description": "Optional command-line arguments." },
        }),
        &["name_or_path"],
    )
}

fn def_open_url() -> Value {
    tool(
        "open_url",
        "Open a URL in the default browser.",
        json!({ "url": { "type": "string", "description": "Absolute URL, e.g. https://example.com." } }),
        &["url"],
    )
}

fn def_focus_window() -> Value {
    tool(
        "focus_window",
        "Bring an open window to the foreground by (partial, case-insensitive) title.",
        json!({ "title_query": { "type": "string", "description": "Substring of the window title or process name." } }),
        &["title_query"],
    )
}

fn def_list_windows() -> Value {
    tool(
        "list_windows",
        "List visible top-level windows with titles and process names.",
        json!({}),
        &[],
    )
}

fn def_get_clipboard() -> Value {
    tool(
        "get_clipboard",
        "Read the current clipboard text.",
        json!({}),
        &[],
    )
}

fn def_set_clipboard() -> Value {
    tool(
        "set_clipboard",
        "Replace the clipboard contents with text.",
        json!({ "text": { "type": "string", "description": "Text to place on the clipboard." } }),
        &["text"],
    )
}

fn def_annotate() -> Value {
    tool(
        "annotate",
        &format!(
            "Draw translucent shapes or write multi-line floating text notes directly on the user's screen. Use freely whenever explaining something on screen, walking through steps, reviewing code/charts/UI, highlighting bugs, or answering visual questions. {GRID_NOTE}"
        ),
        json!({
            "kind": str_enum(&["highlight_box", "circle", "arrow", "callout", "spotlight"], "Annotation shape. Use `callout` to write multi-line floating text explanations pinned to (x, y)."),
            "x": coord("Anchor X (box/spotlight/circle center, arrow start, callout pin), 0..1000."),
            "y": coord("Anchor Y (box/spotlight/circle center, arrow start, callout pin), 0..1000."),
            "width": { "type": "number", "description": "Box/spotlight width or circle radius in grid units (default 90)." },
            "height": { "type": "number", "description": "Box/spotlight height in grid units (default 45)." },
            "to_x": coord("Arrow end X, 0..1000 (arrow only)."),
            "to_y": coord("Arrow end Y, 0..1000 (arrow only)."),
            "label": { "type": "string", "description": "Text written on screen (short caption on shapes, or multi-line explanation up to ~8 lines using \\n on `callout`)." },
            "color": str_enum(&["cyan", "amber", "emerald", "coral", "violet", "white"], "Color (default cyan; use white for minimal glass look)."),
            "duration_ms": { "type": "integer", "minimum": 0, "description": "Lifetime before fading; 0 = stays until cleared (default 15000 for reading)." },
        }),
        &["kind", "x", "y"],
    )
}

fn def_clear_annotations() -> Value {
    tool(
        "clear_annotations",
        "Remove all on-screen annotations.",
        json!({}),
        &[],
    )
}

fn def_read_screen() -> Value {
    tool(
        "read_screen",
        &format!("Capture a fresh screenshot and UI element tree (when `region` is supplied, captures a zoomed screenshot of that region; all action coordinates remain on the 0..1000 full-monitor grid). {GRID_NOTE}"),
        json!({
            "region": {
                "type": "array",
                "items": { "type": "number", "minimum": 0, "maximum": 1000 },
                "minItems": 4,
                "maxItems": 4,
                "description": "Optional [x, y, w, h] region on the 0..1000 grid for a zoomed crop (UI element tree is scoped to the crop); omit for the full screen.",
            },
        }),
        &[],
    )
}

fn def_run_command() -> Value {
    tool(
        "run_command",
        "Run a shell command and return its output. Use only when no GUI action is suitable.",
        json!({
            "command": { "type": "string", "description": "Command line to execute." },
            "shell": str_enum(&["powershell", "cmd"], "Shell to use (default powershell)."),
        }),
        &["command"],
    )
}

fn def_media_control() -> Value {
    tool(
        "media_control",
        "Press a hardware media / volume key.",
        json!({
            "command": str_enum(
                &["volume_up", "volume_down", "volume_mute", "play_pause", "next_track", "previous_track"],
                "Media key to press.",
            ),
            "repeat": { "type": "integer", "minimum": 1, "maximum": MEDIA_REPEAT_MAX, "description": "Number of presses (default 1)." },
        }),
        &["command"],
    )
}

fn def_window_control() -> Value {
    tool(
        "window_control",
        "Manage the foreground window or the desktop.",
        json!({
            "command": str_enum(
                &["minimize", "maximize", "restore", "close", "snap_left", "snap_right", "show_desktop", "switch_next", "lock_screen"],
                "Window command.",
            ),
        }),
        &["command"],
    )
}

fn def_wait() -> Value {
    tool(
        "wait",
        "Pause to let the UI settle (e.g. after launching an app or loading a page).",
        json!({
            "ms": { "type": "integer", "minimum": WAIT_MIN_MS, "maximum": WAIT_MAX_MS, "description": "Milliseconds to wait (50..5000)." },
        }),
        &["ms"],
    )
}

fn def_done() -> Value {
    tool(
        "done",
        "Finish the task and report the outcome to the user.",
        json!({ "summary": { "type": "string", "description": "One or two sentences describing what was accomplished." } }),
        &["summary"],
    )
}

/// Every Skysurf desktop tool (Drive mode). `run_command` is only included when
/// `allow_shell` is true.
pub fn all_tool_definitions(allow_shell: bool) -> Vec<Value> {
    let mut defs = vec![
        def_click(),
        def_move_mouse(),
        def_drag(),
        def_type_text(),
        def_press_keys(),
        def_scroll(),
        def_open_app(),
        def_open_url(),
        def_focus_window(),
        def_list_windows(),
        def_get_clipboard(),
        def_set_clipboard(),
        def_annotate(),
        def_clear_annotations(),
        def_read_screen(),
    ];
    if allow_shell {
        defs.push(def_run_command());
    }
    defs.extend([
        def_media_control(),
        def_window_control(),
        def_wait(),
        def_done(),
    ]);
    defs
}

/// Non-mutating subset for Guide/Annotate mode.
pub fn guide_tool_definitions() -> Vec<Value> {
    vec![
        def_annotate(),
        def_clear_annotations(),
        def_read_screen(),
        def_list_windows(),
        def_move_mouse(),
        def_wait(),
        def_done(),
    ]
}

/// Extracts the `function.name` of a tool definition.
pub fn tool_name(def: &Value) -> Option<&str> {
    def.pointer("/function/name").and_then(Value::as_str)
}

// ---------------------------------------------------------------------------
// Lenient argument parsing
// ---------------------------------------------------------------------------

fn bad(tool: &str, msg: impl std::fmt::Display) -> AiError {
    AiError::Parse(format!("tool `{tool}`: {msg}"))
}

/// Parses the raw `arguments` string into a JSON object, tolerating empty
/// strings, `null`, markdown code fences, and double-encoded JSON strings.
fn parse_args_object(tool: &str, raw: &str) -> Result<Map<String, Value>, AiError> {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix("```") {
        let rest = rest.trim_start_matches(|c: char| c.is_ascii_alphanumeric());
        s = rest.trim_end().trim_end_matches("```").trim();
    }
    if s.is_empty() || s == "null" {
        return Ok(Map::new());
    }
    let mut value: Value =
        serde_json::from_str(s).map_err(|e| bad(tool, format!("invalid JSON arguments ({e})")))?;
    // Some models double-encode: "{\"x\": 1}".
    for _ in 0..2 {
        if let Value::String(inner) = &value {
            let inner = inner.trim();
            if inner.is_empty() {
                return Ok(Map::new());
            }
            value = serde_json::from_str(inner)
                .map_err(|e| bad(tool, format!("invalid nested JSON arguments ({e})")))?;
        } else {
            break;
        }
    }
    match value {
        Value::Object(m) => Ok(m),
        Value::Null => Ok(Map::new()),
        other => Err(bad(
            tool,
            format!("arguments must be a JSON object, got {other}"),
        )),
    }
}

struct Args<'a> {
    tool: &'a str,
    map: Map<String, Value>,
}

impl<'a> Args<'a> {
    /// Returns the first present, non-null value among `keys`.
    fn get(&self, keys: &[&str]) -> Option<&Value> {
        keys.iter()
            .filter_map(|k| self.map.get(*k))
            .find(|v| !v.is_null())
    }

    fn opt_f64(&self, keys: &[&str]) -> Result<Option<f64>, AiError> {
        match self.get(keys) {
            None => Ok(None),
            Some(v) => value_to_f64(v).map(Some).ok_or_else(|| {
                bad(
                    self.tool,
                    format!("`{}` must be a number, got {v}", keys[0]),
                )
            }),
        }
    }

    fn req_f64(&self, keys: &[&str]) -> Result<f64, AiError> {
        self.opt_f64(keys)?
            .ok_or_else(|| bad(self.tool, format!("missing required `{}`", keys[0])))
    }

    fn coord(&self, keys: &[&str]) -> Result<f32, AiError> {
        Ok(clamp_grid(self.req_f64(keys)?))
    }

    fn opt_coord(&self, keys: &[&str]) -> Result<Option<f32>, AiError> {
        Ok(self.opt_f64(keys)?.map(clamp_grid))
    }

    fn opt_i64(&self, keys: &[&str]) -> Result<Option<i64>, AiError> {
        Ok(self.opt_f64(keys)?.map(|f| f.round() as i64))
    }

    fn opt_str(&self, keys: &[&str]) -> Option<String> {
        self.get(keys).and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        })
    }

    /// Optional label: trimmed, empty strings become `None`.
    fn opt_label(&self, keys: &[&str]) -> Option<String> {
        self.opt_str(keys)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn req_str(&self, keys: &[&str]) -> Result<String, AiError> {
        self.opt_str(keys)
            .ok_or_else(|| bad(self.tool, format!("missing required `{}`", keys[0])))
    }

    fn req_nonempty(&self, keys: &[&str]) -> Result<String, AiError> {
        let s = self.req_str(keys)?;
        let t = s.trim();
        if t.is_empty() {
            return Err(bad(self.tool, format!("`{}` must not be empty", keys[0])));
        }
        Ok(t.to_string())
    }

    fn opt_bool(&self, keys: &[&str]) -> Result<Option<bool>, AiError> {
        match self.get(keys) {
            None => Ok(None),
            Some(v) => value_to_bool(v).map(Some).ok_or_else(|| {
                bad(
                    self.tool,
                    format!("`{}` must be a boolean, got {v}", keys[0]),
                )
            }),
        }
    }
}

fn value_to_f64(v: &Value) -> Option<f64> {
    let f = match v {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => {
            let t = s
                .trim()
                .trim_end_matches("px")
                .trim_end_matches("ms")
                .trim();
            t.parse::<f64>().ok()?
        }
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        _ => return None,
    };
    f.is_finite().then_some(f)
}

fn value_to_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_f64().map(|f| f != 0.0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "y" | "1" | "on" => Some(true),
            "false" | "no" | "n" | "0" | "off" | "" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn clamp_grid(f: f64) -> f32 {
    (f as f32).clamp(0.0, GRID_MAX)
}

/// Lowercases and normalizes separators so "Snap-Left", "snap left" and
/// "SnapLeft" all become "snap_left".
fn normalize_token(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    let mut prev_lower = false;
    for c in s.trim().chars() {
        if c.is_ascii_uppercase() {
            if prev_lower {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
            prev_lower = false;
        } else if c == '-' || c == ' ' || c == '_' {
            if !out.ends_with('_') && !out.is_empty() {
                out.push('_');
            }
            prev_lower = false;
        } else {
            out.push(c);
            prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        }
    }
    out.trim_end_matches('_').to_string()
}

fn parse_button(tool: &str, s: Option<String>) -> Result<MouseButton, AiError> {
    let Some(s) = s else {
        return Ok(MouseButton::Left);
    };
    match normalize_token(&s).as_str() {
        "" | "left" | "primary" | "l" => Ok(MouseButton::Left),
        "right" | "secondary" | "r" | "context" => Ok(MouseButton::Right),
        "middle" | "center" | "wheel" | "m" => Ok(MouseButton::Middle),
        other => Err(bad(tool, format!("unknown mouse button `{other}`"))),
    }
}

fn parse_annotation_kind(tool: &str, s: Option<String>) -> Result<AnnotationKind, AiError> {
    let Some(s) = s else {
        return Ok(AnnotationKind::default());
    };
    match normalize_token(&s).as_str() {
        "" | "highlight_box" | "highlight" | "box" | "rect" | "rectangle" => {
            Ok(AnnotationKind::HighlightBox)
        }
        "circle" | "ring" | "ellipse" => Ok(AnnotationKind::Circle),
        "arrow" | "pointer" => Ok(AnnotationKind::Arrow),
        "callout" | "label" | "note" | "tooltip" => Ok(AnnotationKind::Callout),
        "spotlight" | "focus" => Ok(AnnotationKind::Spotlight),
        other => Err(bad(tool, format!("unknown annotation kind `{other}`"))),
    }
}

fn parse_color(s: Option<String>) -> AnnotationColor {
    // Colors are purely cosmetic: unknown values fall back to the default.
    match s.as_deref().map(normalize_token).as_deref() {
        Some("amber" | "yellow" | "orange" | "gold") => AnnotationColor::Amber,
        Some("emerald" | "green") => AnnotationColor::Emerald,
        Some("coral" | "red" | "pink") => AnnotationColor::Coral,
        Some("violet" | "purple") => AnnotationColor::Violet,
        Some("white") => AnnotationColor::White,
        _ => AnnotationColor::Cyan,
    }
}

fn parse_media_command(tool: &str, s: &str) -> Result<MediaCommand, AiError> {
    match normalize_token(s).as_str() {
        "volume_up" | "vol_up" | "louder" => Ok(MediaCommand::VolumeUp),
        "volume_down" | "vol_down" | "quieter" => Ok(MediaCommand::VolumeDown),
        "volume_mute" | "mute" | "unmute" | "toggle_mute" => Ok(MediaCommand::VolumeMute),
        "play_pause" | "play" | "pause" | "toggle" | "media_play_pause" => {
            Ok(MediaCommand::PlayPause)
        }
        "next_track" | "next" | "skip" | "media_next" => Ok(MediaCommand::NextTrack),
        "previous_track" | "prev_track" | "previous" | "prev" | "media_prev" => {
            Ok(MediaCommand::PreviousTrack)
        }
        other => Err(bad(tool, format!("unknown media command `{other}`"))),
    }
}

fn parse_window_command(tool: &str, s: &str) -> Result<WindowCommand, AiError> {
    match normalize_token(s).as_str() {
        "minimize" | "minimise" | "min" => Ok(WindowCommand::Minimize),
        "maximize" | "maximise" | "max" | "fullscreen" => Ok(WindowCommand::Maximize),
        "restore" | "unmaximize" => Ok(WindowCommand::Restore),
        "close" | "close_window" | "quit" => Ok(WindowCommand::Close),
        "snap_left" | "left" => Ok(WindowCommand::SnapLeft),
        "snap_right" | "right" => Ok(WindowCommand::SnapRight),
        "show_desktop" | "desktop" | "minimize_all" => Ok(WindowCommand::ShowDesktop),
        "switch_next" | "switch" | "switch_window" | "next" | "alt_tab" => {
            Ok(WindowCommand::SwitchNext)
        }
        "lock_screen" | "lock" => Ok(WindowCommand::LockScreen),
        other => Err(bad(tool, format!("unknown window command `{other}`"))),
    }
}

fn parse_shell(s: Option<String>) -> String {
    match s
        .as_deref()
        .map(|v| v.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("cmd" | "cmd.exe" | "command_prompt") => "cmd".to_string(),
        _ => "powershell".to_string(),
    }
}

fn parse_string_list(v: Option<&Value>) -> Vec<String> {
    match v {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|i| match i {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                Value::Bool(b) => Some(b.to_string()),
                _ => None,
            })
            .collect(),
        Some(Value::String(s)) => {
            // A JSON-encoded array inside a string, or a plain whitespace list.
            if let Ok(Value::Array(_)) = serde_json::from_str::<Value>(s) {
                parse_string_list(serde_json::from_str::<Value>(s).ok().as_ref())
            } else {
                s.split_whitespace().map(str::to_string).collect()
            }
        }
        Some(other) => vec![other.to_string()],
    }
}

fn parse_keys(args: &Args<'_>) -> Result<String, AiError> {
    let keys = ["keys", "key", "combo", "shortcut", "hotkey"];
    let raw = match args.get(&keys) {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("+"),
        Some(Value::String(s)) => s.trim().to_string(),
        Some(other) => {
            return Err(bad(
                args.tool,
                format!("`keys` must be a string, got {other}"),
            ))
        }
        None => return Err(bad(args.tool, "missing required `keys`")),
    };
    let normalized: String = raw
        .split('+')
        .map(|k| k.trim().to_ascii_lowercase())
        .filter(|k| !k.is_empty())
        .collect::<Vec<_>>()
        .join("+");
    if normalized.is_empty() {
        return Err(bad(args.tool, "`keys` must not be empty"));
    }
    Ok(normalized)
}

fn parse_region(args: &Args<'_>) -> Result<Option<[f32; 4]>, AiError> {
    let Some(v) = args.get(&["region", "bbox", "rect"]) else {
        return Ok(None);
    };
    let nums: Vec<f64> = match v {
        Value::Array(items) => items.iter().filter_map(value_to_f64).collect(),
        Value::Object(m) => {
            let pick = |ks: &[&str]| ks.iter().filter_map(|k| m.get(*k)).find_map(value_to_f64);
            match (
                pick(&["x", "left"]),
                pick(&["y", "top"]),
                pick(&["w", "width"]),
                pick(&["h", "height"]),
            ) {
                (Some(x), Some(y), Some(w), Some(h)) => vec![x, y, w, h],
                _ => Vec::new(),
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return Ok(None);
            }
            t.trim_matches(|c| c == '[' || c == ']' || c == '(' || c == ')')
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|p| !p.is_empty())
                .filter_map(|p| p.parse::<f64>().ok())
                .collect()
        }
        _ => Vec::new(),
    };
    if nums.len() != 4 {
        return Err(bad(
            args.tool,
            format!("`region` must be [x, y, w, h], got {v}"),
        ));
    }
    let x = clamp_grid(nums[0]);
    let y = clamp_grid(nums[1]);
    let w = clamp_grid(nums[2]).min(GRID_MAX - x);
    let h = clamp_grid(nums[3]).min(GRID_MAX - y);
    if w <= 0.0 || h <= 0.0 {
        return Err(bad(
            args.tool,
            format!("`region` crop width and height must be positive, got {v}"),
        ));
    }
    Ok(Some([x, y, w, h]))
}

/// Maps loose tool-name variants to the canonical Skysurf tool name.
fn canonical_tool_name(name: &str) -> String {
    let n = normalize_token(name);
    // Strip common namespace prefixes such as "functions.click" / "skysurf_click".
    let n = n
        .rsplit(['.', '/', ':'])
        .next()
        .unwrap_or(&n)
        .trim_start_matches("skysurf_")
        .to_string();
    match n.as_str() {
        "left_click" | "double_click" | "right_click" | "mouse_click" | "tap" => "click".into(),
        "mouse_move" | "hover" | "move" | "point" | "point_at" => "move_mouse".into(),
        "drag_and_drop" | "mouse_drag" => "drag".into(),
        "type" | "type_string" | "input_text" | "write" => "type_text".into(),
        "press_key" | "key" | "keys" | "hotkey" | "key_press" | "keypress" => "press_keys".into(),
        "launch_app" | "launch" | "open_application" | "start_app" => "open_app".into(),
        "open_website" | "browse" | "navigate" => "open_url".into(),
        "switch_to_window" | "activate_window" => "focus_window".into(),
        "screenshot" | "take_screenshot" | "capture_screen" | "observe" => "read_screen".into(),
        "shell" | "run_shell" | "execute_command" | "powershell" => "run_command".into(),
        "media" | "media_key" => "media_control".into(),
        "window" | "window_command" => "window_control".into(),
        "sleep" | "pause" => "wait".into(),
        "finish" | "complete" | "task_complete" | "final_answer" => "done".into(),
        _ => n,
    }
}

/// Parses one LLM tool call into an [`AgentAction`].
///
/// Tolerates stringified numbers/booleans, missing optional fields (defaulted
/// exactly like `skysurf_core`'s serde defaults), out-of-range coordinates
/// (clamped to the 0..1000 grid), loose enum spellings, and empty/`null`
/// argument strings for zero-argument tools.
pub fn parse_tool_call_to_action(name: &str, arguments_json: &str) -> Result<AgentAction, AiError> {
    let canonical = canonical_tool_name(name);
    let tool = canonical.as_str();
    let map = parse_args_object(tool, arguments_json)?;
    let a = Args { tool, map };
    let raw_name = normalize_token(name);

    let action = match tool {
        "click" => {
            let mut clicks = a
                .opt_i64(&["clicks", "count", "click_count", "num_clicks"])?
                .unwrap_or(1)
                .clamp(1, 2) as u8;
            if raw_name.ends_with("double_click") {
                clicks = 2;
            }
            let mut button = parse_button(tool, a.opt_str(&["button", "mouse_button"]))?;
            if raw_name.ends_with("right_click") {
                button = MouseButton::Right;
            }
            AgentAction::Click {
                x: a.coord(&["x"])?,
                y: a.coord(&["y"])?,
                button,
                clicks,
                label: a.opt_label(&["label", "description", "target"]),
            }
        }
        "move_mouse" => AgentAction::MoveMouse {
            x: a.coord(&["x"])?,
            y: a.coord(&["y"])?,
            label: a.opt_label(&["label", "description", "target"]),
        },
        "drag" => AgentAction::Drag {
            from_x: a.coord(&["from_x", "start_x", "x1", "x"])?,
            from_y: a.coord(&["from_y", "start_y", "y1", "y"])?,
            to_x: a.coord(&["to_x", "end_x", "x2"])?,
            to_y: a.coord(&["to_y", "end_y", "y2"])?,
            label: a.opt_label(&["label", "description"]),
        },
        "type_text" => AgentAction::TypeText {
            text: a.req_str(&["text", "value", "content", "string"])?,
            submit: a
                .opt_bool(&["submit", "press_enter", "enter"])?
                .unwrap_or(false),
        },
        "press_keys" => AgentAction::PressKeys {
            keys: parse_keys(&a)?,
        },
        "scroll" => {
            let mut delta_y = a.opt_i64(&["delta_y", "dy", "amount", "clicks"])?;
            // Accept {"direction": "down", "amount": 3} style calls.
            if let Some(dir) = a.opt_str(&["direction"]) {
                let mag = delta_y.unwrap_or(3).clamp(-100, 100).abs().max(1);
                match normalize_token(&dir).as_str() {
                    "down" => delta_y = Some(-mag),
                    "up" => delta_y = Some(mag),
                    _ => {}
                }
            }
            let x = a.opt_coord(&["x"])?;
            let y = a.opt_coord(&["y"])?;
            if x.is_some() != y.is_some() {
                return Err(bad(
                    tool,
                    "provide both `x` and `y` coordinates or omit both to scroll at the current pointer",
                ));
            }
            AgentAction::Scroll {
                x,
                y,
                delta_y: delta_y
                    .ok_or_else(|| bad(tool, "missing required `delta_y`"))?
                    .clamp(-100, 100) as i32,
                delta_x: a.opt_i64(&["delta_x", "dx"])?.unwrap_or(0).clamp(-100, 100) as i32,
            }
        }
        "open_app" => AgentAction::OpenApp {
            name_or_path: a.req_nonempty(&[
                "name_or_path",
                "name",
                "app",
                "path",
                "application",
            ])?,
            args: parse_string_list(a.get(&["args", "arguments", "argv"])),
        },
        "open_url" => {
            let mut url = a.req_nonempty(&["url", "href", "link", "address"])?;
            if !url.contains("://") && !url.starts_with("mailto:") {
                url = format!("https://{url}");
            }
            AgentAction::OpenUrl { url }
        }
        "focus_window" => AgentAction::FocusWindow {
            title_query: a.req_nonempty(&["title_query", "title", "query", "window", "name"])?,
        },
        "list_windows" => AgentAction::ListWindows,
        "get_clipboard" => AgentAction::GetClipboard,
        "set_clipboard" => AgentAction::SetClipboard {
            text: a.req_str(&["text", "value", "content"])?,
        },
        "annotate" => {
            let kind = parse_annotation_kind(tool, a.opt_str(&["kind", "shape", "type"]))?;
            let width = a
                .opt_f64(&["width", "w", "radius", "r"])?
                .map(|v| (v as f32).clamp(1.0, GRID_MAX))
                .unwrap_or(90.0);
            let height = a
                .opt_f64(&["height", "h"])?
                .map(|v| (v as f32).clamp(1.0, GRID_MAX))
                .unwrap_or(45.0);
            AgentAction::Annotate {
                kind,
                x: a.coord(&["x"])?,
                y: a.coord(&["y"])?,
                width,
                height,
                to_x: a.opt_coord(&["to_x", "end_x", "x2"])?,
                to_y: a.opt_coord(&["to_y", "end_y", "y2"])?,
                label: a.opt_label(&["label", "text", "caption"]),
                color: parse_color(a.opt_str(&["color", "colour"])),
                duration_ms: a
                    .opt_f64(&["duration_ms", "duration", "ttl_ms"])?
                    .map(|v| v.clamp(0.0, 600_000.0) as u64),
            }
        }
        "clear_annotations" => AgentAction::ClearAnnotations,
        "read_screen" => AgentAction::ReadScreen {
            region: parse_region(&a)?,
        },
        "run_command" => AgentAction::RunCommand {
            command: a.req_nonempty(&["command", "cmd", "script"])?,
            shell: parse_shell(a.opt_str(&["shell"])),
        },
        "media_control" => AgentAction::MediaControl {
            command: parse_media_command(tool, &a.req_nonempty(&["command", "action", "key"])?)?,
            repeat: a
                .opt_i64(&["repeat", "times", "count"])?
                .unwrap_or(1)
                .clamp(1, MEDIA_REPEAT_MAX as i64) as u8,
        },
        "window_control" => AgentAction::WindowControl {
            command: parse_window_command(tool, &a.req_nonempty(&["command", "action"])?)?,
        },
        "wait" => {
            let ms = match a.opt_f64(&["ms", "milliseconds", "duration_ms"])? {
                Some(ms) => ms,
                None => a
                    .opt_f64(&["seconds", "secs", "s"])?
                    .map(|s| s * 1000.0)
                    .unwrap_or(500.0),
            };
            AgentAction::Wait {
                ms: (ms.max(0.0) as u64).clamp(WAIT_MIN_MS, WAIT_MAX_MS),
            }
        }
        "done" => AgentAction::Done {
            summary: a
                .opt_str(&["summary", "message", "result", "text", "answer"])
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Done.".to_string()),
        },
        other => {
            return Err(AiError::Parse(format!(
                "unknown tool `{other}` (from `{name}`)"
            )))
        }
    };
    Ok(action)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn names(defs: &[Value]) -> Vec<String> {
        defs.iter()
            .map(|d| tool_name(d).unwrap().to_string())
            .collect()
    }

    const ALL: &[&str] = &[
        "click",
        "move_mouse",
        "drag",
        "type_text",
        "press_keys",
        "scroll",
        "open_app",
        "open_url",
        "focus_window",
        "list_windows",
        "get_clipboard",
        "set_clipboard",
        "annotate",
        "clear_annotations",
        "read_screen",
        "run_command",
        "media_control",
        "window_control",
        "wait",
        "done",
    ];

    #[test]
    fn schemas_are_well_formed() {
        let defs = all_tool_definitions(true);
        assert_eq!(defs.len(), ALL.len());
        let mut seen = HashSet::new();
        for def in &defs {
            assert_eq!(def["type"], "function");
            let f = &def["function"];
            let name = f["name"].as_str().unwrap();
            assert!(seen.insert(name.to_string()), "duplicate tool {name}");
            assert!(!f["description"].as_str().unwrap().is_empty());
            let params = &f["parameters"];
            assert_eq!(params["type"], "object");
            let props = params["properties"].as_object().unwrap();
            for req in params["required"].as_array().unwrap() {
                let req = req.as_str().unwrap();
                assert!(
                    props.contains_key(req),
                    "{name}: required `{req}` not in properties"
                );
            }
            for (pname, p) in props {
                assert!(p.get("type").is_some(), "{name}.{pname} lacks a type");
            }
            // Round-trips through serde_json.
            let s = serde_json::to_string(def).unwrap();
            let back: Value = serde_json::from_str(&s).unwrap();
            assert_eq!(&back, def);
        }
        let mut expected: Vec<String> = ALL.iter().map(|s| s.to_string()).collect();
        let mut got = names(&defs);
        expected.sort();
        got.sort();
        assert_eq!(got, expected);
    }

    #[test]
    fn shell_tool_gated() {
        assert!(!names(&all_tool_definitions(false)).contains(&"run_command".to_string()));
        assert!(names(&all_tool_definitions(true)).contains(&"run_command".to_string()));
        assert_eq!(all_tool_definitions(false).len(), ALL.len() - 1);
    }

    #[test]
    fn enums_match_core_serde_names() {
        let defs = all_tool_definitions(true);
        let find = |n: &str| {
            defs.iter()
                .find(|d| tool_name(d) == Some(n))
                .unwrap()
                .clone()
        };
        let media = find("media_control");
        for v in media
            .pointer("/function/parameters/properties/command/enum")
            .unwrap()
            .as_array()
            .unwrap()
        {
            let _: MediaCommand = serde_json::from_value(v.clone()).unwrap();
        }
        let window = find("window_control");
        for v in window
            .pointer("/function/parameters/properties/command/enum")
            .unwrap()
            .as_array()
            .unwrap()
        {
            let _: WindowCommand = serde_json::from_value(v.clone()).unwrap();
        }
        let ann = find("annotate");
        for v in ann
            .pointer("/function/parameters/properties/kind/enum")
            .unwrap()
            .as_array()
            .unwrap()
        {
            let _: AnnotationKind = serde_json::from_value(v.clone()).unwrap();
        }
        for v in ann
            .pointer("/function/parameters/properties/color/enum")
            .unwrap()
            .as_array()
            .unwrap()
        {
            let _: AnnotationColor = serde_json::from_value(v.clone()).unwrap();
        }
    }

    #[test]
    fn guide_tools_are_non_mutating_subset() {
        let guide = guide_tool_definitions();
        assert_eq!(names(&guide), GUIDE_TOOL_NAMES);
        let all = names(&all_tool_definitions(false));
        for n in names(&guide) {
            assert!(all.contains(&n));
        }
        // Every guide tool parses into a non-mutating action.
        let samples = [
            ("annotate", r#"{"kind":"circle","x":10,"y":10}"#),
            ("clear_annotations", ""),
            ("read_screen", "{}"),
            ("list_windows", "{}"),
            ("move_mouse", r#"{"x":1,"y":2}"#),
            ("wait", r#"{"ms":100}"#),
            ("done", r#"{"summary":"ok"}"#),
        ];
        for (n, args) in samples {
            let action = parse_tool_call_to_action(n, args).unwrap();
            assert!(!action.mutates_desktop(), "{n} mutates");
        }
    }

    #[test]
    fn parses_click_variants() {
        assert_eq!(
            parse_tool_call_to_action(
                "click",
                r#"{"x":512,"y":"300.5","button":"Right","clicks":"2","label":" Save button "}"#
            )
            .unwrap(),
            AgentAction::Click {
                x: 512.0,
                y: 300.5,
                button: MouseButton::Right,
                clicks: 2,
                label: Some("Save button".into()),
            }
        );
        // Defaults + clamping.
        assert_eq!(
            parse_tool_call_to_action("click", r#"{"x":-5,"y":1400,"label":""}"#).unwrap(),
            AgentAction::Click {
                x: 0.0,
                y: 1000.0,
                button: MouseButton::Left,
                clicks: 1,
                label: None,
            }
        );
        // Clicks clamped to 1..=2, alias names.
        match parse_tool_call_to_action("double_click", r#"{"x":1,"y":2}"#).unwrap() {
            AgentAction::Click { clicks, .. } => assert_eq!(clicks, 2),
            other => panic!("{other:?}"),
        }
        match parse_tool_call_to_action("functions.click", r#"{"x":1,"y":2,"clicks":7}"#).unwrap() {
            AgentAction::Click { clicks, .. } => assert_eq!(clicks, 2),
            other => panic!("{other:?}"),
        }
        match parse_tool_call_to_action("right_click", r#"{"x":1,"y":2}"#).unwrap() {
            AgentAction::Click { button, .. } => assert_eq!(button, MouseButton::Right),
            other => panic!("{other:?}"),
        }
        assert!(parse_tool_call_to_action("click", r#"{"x":1}"#).is_err());
        assert!(parse_tool_call_to_action("click", r#"{"x":"abc","y":1}"#).is_err());
        assert!(parse_tool_call_to_action("click", r#"{"x":1,"y":2,"button":"banana"}"#).is_err());
    }

    #[test]
    fn parses_pointer_and_drag() {
        assert_eq!(
            parse_tool_call_to_action("move_mouse", r#"{"x":"10","y":20}"#).unwrap(),
            AgentAction::MoveMouse {
                x: 10.0,
                y: 20.0,
                label: None
            }
        );
        assert_eq!(
            parse_tool_call_to_action(
                "drag",
                r#"{"from_x":1,"from_y":2,"to_x":"3","to_y":4,"label":"slider"}"#
            )
            .unwrap(),
            AgentAction::Drag {
                from_x: 1.0,
                from_y: 2.0,
                to_x: 3.0,
                to_y: 4.0,
                label: Some("slider".into())
            }
        );
        assert!(parse_tool_call_to_action("drag", r#"{"from_x":1,"from_y":2}"#).is_err());
    }

    #[test]
    fn parses_keyboard_tools() {
        assert_eq!(
            parse_tool_call_to_action("type_text", r#"{"text":"hello world","submit":"true"}"#)
                .unwrap(),
            AgentAction::TypeText {
                text: "hello world".into(),
                submit: true
            }
        );
        assert_eq!(
            parse_tool_call_to_action("type_text", r#"{"text":"  keep spaces "}"#).unwrap(),
            AgentAction::TypeText {
                text: "  keep spaces ".into(),
                submit: false
            }
        );
        assert!(parse_tool_call_to_action("type_text", "{}").is_err());
        assert_eq!(
            parse_tool_call_to_action("press_keys", r#"{"keys":"Ctrl + C"}"#).unwrap(),
            AgentAction::PressKeys {
                keys: "ctrl+c".into()
            }
        );
        assert_eq!(
            parse_tool_call_to_action("press_keys", r#"{"keys":["win","r"]}"#).unwrap(),
            AgentAction::PressKeys {
                keys: "win+r".into()
            }
        );
        assert_eq!(
            parse_tool_call_to_action("hotkey", r#"{"key":"enter"}"#).unwrap(),
            AgentAction::PressKeys {
                keys: "enter".into()
            }
        );
        assert!(parse_tool_call_to_action("press_keys", r#"{"keys":"  "}"#).is_err());
    }

    #[test]
    fn parses_scroll() {
        assert_eq!(
            parse_tool_call_to_action("scroll", r#"{"x":500,"y":"400","delta_y":"-5"}"#).unwrap(),
            AgentAction::Scroll {
                x: Some(500.0),
                y: Some(400.0),
                delta_y: -5,
                delta_x: 0
            }
        );
        assert_eq!(
            parse_tool_call_to_action("scroll", r#"{"direction":"down","amount":4}"#).unwrap(),
            AgentAction::Scroll {
                x: None,
                y: None,
                delta_y: -4,
                delta_x: 0
            }
        );
        assert_eq!(
            parse_tool_call_to_action(
                "scroll",
                r#"{"direction":"down","amount":-9223372036854775808}"#
            )
            .unwrap(),
            AgentAction::Scroll {
                x: None,
                y: None,
                delta_y: -100,
                delta_x: 0
            }
        );
        assert_eq!(
            parse_tool_call_to_action("scroll", r#"{"x":1,"y":1,"delta_y":2.6,"delta_x":-1}"#)
                .unwrap(),
            AgentAction::Scroll {
                x: Some(1.0),
                y: Some(1.0),
                delta_y: 3,
                delta_x: -1
            }
        );
        assert!(parse_tool_call_to_action("scroll", r#"{"x":1,"y":1}"#).is_err());
    }

    #[test]
    fn parses_launch_tools() {
        assert_eq!(
            parse_tool_call_to_action("open_app", r#"{"name_or_path":"notepad"}"#).unwrap(),
            AgentAction::OpenApp {
                name_or_path: "notepad".into(),
                args: vec![]
            }
        );
        assert_eq!(
            parse_tool_call_to_action(
                "open_app",
                r#"{"name_or_path":"chrome","args":["--incognito", 5]}"#
            )
            .unwrap(),
            AgentAction::OpenApp {
                name_or_path: "chrome".into(),
                args: vec!["--incognito".into(), "5".into()]
            }
        );
        assert_eq!(
            parse_tool_call_to_action("open_app", r#"{"name":"code","args":"--new-window ."}"#)
                .unwrap(),
            AgentAction::OpenApp {
                name_or_path: "code".into(),
                args: vec!["--new-window".into(), ".".into()]
            }
        );
        assert!(parse_tool_call_to_action("open_app", r#"{"name_or_path":""}"#).is_err());
        assert_eq!(
            parse_tool_call_to_action("open_url", r#"{"url":"https://example.com/a"}"#).unwrap(),
            AgentAction::OpenUrl {
                url: "https://example.com/a".into()
            }
        );
        assert_eq!(
            parse_tool_call_to_action("open_url", r#"{"url":"youtube.com"}"#).unwrap(),
            AgentAction::OpenUrl {
                url: "https://youtube.com".into()
            }
        );
        assert_eq!(
            parse_tool_call_to_action("focus_window", r#"{"title_query":"Spotify"}"#).unwrap(),
            AgentAction::FocusWindow {
                title_query: "Spotify".into()
            }
        );
    }

    #[test]
    fn parses_zero_arg_tools_with_loose_args() {
        for raw in ["", "  ", "null", "{}", "\"\"", "```json\n{}\n```"] {
            assert_eq!(
                parse_tool_call_to_action("list_windows", raw).unwrap(),
                AgentAction::ListWindows
            );
            assert_eq!(
                parse_tool_call_to_action("get_clipboard", raw).unwrap(),
                AgentAction::GetClipboard
            );
            assert_eq!(
                parse_tool_call_to_action("clear_annotations", raw).unwrap(),
                AgentAction::ClearAnnotations
            );
            assert_eq!(
                parse_tool_call_to_action("read_screen", raw).unwrap(),
                AgentAction::ReadScreen { region: None }
            );
        }
        assert!(parse_tool_call_to_action("list_windows", "[1,2]").is_err());
        assert!(parse_tool_call_to_action("list_windows", "{not json").is_err());
    }

    #[test]
    fn parses_double_encoded_arguments() {
        let raw = serde_json::to_string(r#"{"x":3,"y":4}"#).unwrap();
        assert_eq!(
            parse_tool_call_to_action("move_mouse", &raw).unwrap(),
            AgentAction::MoveMouse {
                x: 3.0,
                y: 4.0,
                label: None
            }
        );
    }

    #[test]
    fn parses_clipboard() {
        assert_eq!(
            parse_tool_call_to_action("set_clipboard", r#"{"text":"abc"}"#).unwrap(),
            AgentAction::SetClipboard { text: "abc".into() }
        );
        assert!(parse_tool_call_to_action("set_clipboard", "{}").is_err());
    }

    #[test]
    fn parses_annotate() {
        assert_eq!(
            parse_tool_call_to_action(
                "annotate",
                r#"{"kind":"arrow","x":100,"y":"200","to_x":300,"to_y":400,"label":"Here","color":"Amber","duration_ms":"0"}"#
            )
            .unwrap(),
            AgentAction::Annotate {
                kind: AnnotationKind::Arrow,
                x: 100.0,
                y: 200.0,
                width: 90.0,
                height: 45.0,
                to_x: Some(300.0),
                to_y: Some(400.0),
                label: Some("Here".into()),
                color: AnnotationColor::Amber,
                duration_ms: Some(0),
            }
        );
        // Defaults match skysurf_core serde defaults.
        let via_parser =
            parse_tool_call_to_action("annotate", r#"{"kind":"spotlight","x":1,"y":2}"#).unwrap();
        let via_serde: AgentAction =
            serde_json::from_str(r#"{"action":"annotate","kind":"spotlight","x":1,"y":2}"#)
                .unwrap();
        assert_eq!(via_parser, via_serde);
        // Loose spellings.
        match parse_tool_call_to_action(
            "annotate",
            r#"{"kind":"Highlight-Box","x":1,"y":2,"color":"magenta","width":"120","height":60}"#,
        )
        .unwrap()
        {
            AgentAction::Annotate {
                kind,
                color,
                width,
                height,
                ..
            } => {
                assert_eq!(kind, AnnotationKind::HighlightBox);
                assert_eq!(color, AnnotationColor::Cyan);
                assert_eq!((width, height), (120.0, 60.0));
            }
            other => panic!("{other:?}"),
        }
        assert!(
            parse_tool_call_to_action("annotate", r#"{"kind":"hexagon","x":1,"y":2}"#).is_err()
        );
    }

    #[test]
    fn parses_read_screen_regions() {
        assert_eq!(
            parse_tool_call_to_action("read_screen", r#"{"region":[100,200,300,"400"]}"#).unwrap(),
            AgentAction::ReadScreen {
                region: Some([100.0, 200.0, 300.0, 400.0])
            }
        );
        assert_eq!(
            parse_tool_call_to_action(
                "read_screen",
                r#"{"region":{"x":0,"y":0,"width":500,"height":500}}"#
            )
            .unwrap(),
            AgentAction::ReadScreen {
                region: Some([0.0, 0.0, 500.0, 500.0])
            }
        );
        assert_eq!(
            parse_tool_call_to_action("read_screen", r#"{"region":"[900, 900, 500, 500]"}"#)
                .unwrap(),
            AgentAction::ReadScreen {
                region: Some([900.0, 900.0, 100.0, 100.0])
            }
        );
        assert_eq!(
            parse_tool_call_to_action("read_screen", r#"{"region":null}"#).unwrap(),
            AgentAction::ReadScreen { region: None }
        );
        assert!(parse_tool_call_to_action("read_screen", r#"{"region":[1,2,3]}"#).is_err());
        assert!(parse_tool_call_to_action("read_screen", r#"{"region":[100,100,0,200]}"#).is_err());
        assert!(
            parse_tool_call_to_action("read_screen", r#"{"region":[1000,100,50,200]}"#).is_err()
        );
    }

    #[test]
    fn parses_run_command() {
        assert_eq!(
            parse_tool_call_to_action("run_command", r#"{"command":"Get-Date"}"#).unwrap(),
            AgentAction::RunCommand {
                command: "Get-Date".into(),
                shell: "powershell".into()
            }
        );
        assert_eq!(
            parse_tool_call_to_action("run_command", r#"{"command":"dir","shell":"CMD"}"#).unwrap(),
            AgentAction::RunCommand {
                command: "dir".into(),
                shell: "cmd".into()
            }
        );
        assert_eq!(
            parse_tool_call_to_action("run_command", r#"{"command":"x","shell":"bash"}"#).unwrap(),
            AgentAction::RunCommand {
                command: "x".into(),
                shell: "powershell".into()
            }
        );
        assert!(parse_tool_call_to_action("run_command", "{}").is_err());
    }

    #[test]
    fn parses_media_and_window_control() {
        assert_eq!(
            parse_tool_call_to_action("media_control", r#"{"command":"volume_up","repeat":"3"}"#)
                .unwrap(),
            AgentAction::MediaControl {
                command: MediaCommand::VolumeUp,
                repeat: 3
            }
        );
        assert_eq!(
            parse_tool_call_to_action("media_control", r#"{"command":"PlayPause"}"#).unwrap(),
            AgentAction::MediaControl {
                command: MediaCommand::PlayPause,
                repeat: 1
            }
        );
        assert_eq!(
            parse_tool_call_to_action(
                "media_control",
                r#"{"command":"previous-track","repeat":99}"#
            )
            .unwrap(),
            AgentAction::MediaControl {
                command: MediaCommand::PreviousTrack,
                repeat: MEDIA_REPEAT_MAX
            }
        );
        assert!(parse_tool_call_to_action("media_control", r#"{"command":"eject"}"#).is_err());
        let cases = [
            ("minimize", WindowCommand::Minimize),
            ("Maximize", WindowCommand::Maximize),
            ("restore", WindowCommand::Restore),
            ("close", WindowCommand::Close),
            ("snap left", WindowCommand::SnapLeft),
            ("snap_right", WindowCommand::SnapRight),
            ("show_desktop", WindowCommand::ShowDesktop),
            ("switch_next", WindowCommand::SwitchNext),
            ("lock_screen", WindowCommand::LockScreen),
        ];
        for (raw, expected) in cases {
            let args = json!({ "command": raw }).to_string();
            assert_eq!(
                parse_tool_call_to_action("window_control", &args).unwrap(),
                AgentAction::WindowControl { command: expected }
            );
        }
        assert!(parse_tool_call_to_action("window_control", "{}").is_err());
    }

    #[test]
    fn parses_wait_with_clamping() {
        let ms = |raw: &str| match parse_tool_call_to_action("wait", raw).unwrap() {
            AgentAction::Wait { ms } => ms,
            other => panic!("{other:?}"),
        };
        assert_eq!(ms(r#"{"ms":800}"#), 800);
        assert_eq!(ms(r#"{"ms":"10"}"#), WAIT_MIN_MS);
        assert_eq!(ms(r#"{"ms":999999}"#), WAIT_MAX_MS);
        assert_eq!(ms(r#"{"ms":-3}"#), WAIT_MIN_MS);
        assert_eq!(ms(r#"{"seconds":1.5}"#), 1500);
        assert_eq!(ms("{}"), 500);
    }

    #[test]
    fn parses_done() {
        assert_eq!(
            parse_tool_call_to_action("done", r#"{"summary":"Opened Notepad."}"#).unwrap(),
            AgentAction::Done {
                summary: "Opened Notepad.".into()
            }
        );
        assert_eq!(
            parse_tool_call_to_action("done", "").unwrap(),
            AgentAction::Done {
                summary: "Done.".into()
            }
        );
    }

    #[test]
    fn rejects_unknown_tools() {
        let err = parse_tool_call_to_action("format_hard_drive", "{}").unwrap_err();
        assert!(matches!(err, AiError::Parse(ref m) if m.contains("unknown tool")));
    }

    #[test]
    fn normalize_token_handles_cases() {
        assert_eq!(normalize_token("SnapLeft"), "snap_left");
        assert_eq!(normalize_token("snap-left"), "snap_left");
        assert_eq!(normalize_token(" Snap  Left "), "snap_left");
        assert_eq!(normalize_token("volume_up"), "volume_up");
    }
}
