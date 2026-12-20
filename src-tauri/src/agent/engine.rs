//! The run loop: screenshot → model → actions → screenshot … until `done`.

use super::chat::ChatSession;
use super::codex::CodexSession;
use super::prompt::{self, PromptContext};
use super::tools::{parse_call, tool_specs, Action};
use super::{Observation, Session, ToolResult};
use crate::computer::{Computer, InputHooks};
use crate::history::{History, HistoryEntry};
use crate::settings::{Provider, Settings, SettingsStore};
use anyhow::{anyhow, Result};
use parking_lot::Mutex;
use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    Started {
        run_id: u64,
        command: String,
        source: String,
    },
    Thinking {
        run_id: u64,
        step: u32,
    },
    Action {
        run_id: u64,
        step: u32,
        label: String,
        icon: String,
    },
    Note {
        run_id: u64,
        text: String,
    },
    Heard {
        run_id: u64,
        text: String,
    },
    Finished {
        run_id: u64,
        status: String,
        summary: String,
    },
}

pub trait EventSink: Send + Sync {
    fn agent(&self, ev: AgentEvent);
    fn history_changed(&self) {}
    /// Called when a run starts/stops so the UI shell can adjust (bar mode, Esc hook...).
    fn running_changed(&self, _running: bool) {}
}

#[derive(Debug, PartialEq, Eq)]
pub enum Submitted {
    Started(u64),
    Interjected,
    Stopped,
    Ignored,
}

struct Running {
    id: u64,
    cancel: CancellationToken,
    inbox: Arc<Mutex<Vec<String>>>,
}

struct Convo {
    session: Session,
    computer: Arc<Computer>,
    key: String,
    last_used: Instant,
}

pub struct Engine {
    store: Arc<SettingsStore>,
    history: Arc<History>,
    sink: Arc<dyn EventSink>,
    hooks: Arc<dyn InputHooks>,
    running: Mutex<Option<Running>>,
    convo: Arc<tokio::sync::Mutex<Option<Convo>>>,
    last_summary: Mutex<String>,
    next_id: AtomicU64,
    /// Bumped by `reset_conversation`; a run only puts its conversation back if this is unchanged.
    generation: AtomicU64,
}

/// Utterances that hard-stop a running task right away. Only a whole utterance that is
/// unmistakably "stop" counts; anything longer or ambiguous ("stop the music", "wait",
/// "pause the video") goes to the model like any other mid-task message.
const STOP_PHRASES: &[&str] = &[
    "stop",
    "stop it",
    "stop that",
    "stop stop",
    "stop stop stop",
    "cancel",
    "cancel that",
    "cancel it",
    "abort",
    "never mind",
    "nevermind",
    "forget it",
    "ok stop",
    "okay stop",
    "hey stop",
    "please stop",
    "stop please",
    "skysurf stop",
    "stop skysurf",
];

const FILLERS: &[&str] = &[
    "uh", "um", "hmm", "mm", "mhm", "ah", "oh", "huh", "er", "so", "and", "the", "like", "okay",
    "ok", "yeah", "right", "hm",
];

pub fn normalize(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c.is_whitespace() {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn is_stop_phrase(text: &str) -> bool {
    let n = normalize(text);
    STOP_PHRASES.contains(&n.as_str())
}

fn is_filler(text: &str) -> bool {
    let n = normalize(text);
    n.is_empty() || n.split(' ').all(|w| FILLERS.contains(&w))
}

impl Engine {
    pub fn new(
        store: Arc<SettingsStore>,
        history: Arc<History>,
        sink: Arc<dyn EventSink>,
        hooks: Arc<dyn InputHooks>,
    ) -> Arc<Self> {
        Arc::new(Self {
            store,
            history,
            sink,
            hooks,
            running: Mutex::new(None),
            convo: Arc::new(tokio::sync::Mutex::new(None)),
            last_summary: Mutex::new(String::new()),
            next_id: AtomicU64::new(1),
            generation: AtomicU64::new(0),
        })
    }

    pub fn is_running(&self) -> bool {
        self.running.lock().is_some()
    }

    pub fn stop(&self) -> bool {
        if let Some(r) = self.running.lock().as_ref() {
            r.cancel.cancel();
            return true;
        }
        false
    }

    /// Forgets the conversation so the next command starts fresh.
    pub fn reset_conversation(&self) {
        // A running task holds its conversation outside the slot; the bump stops it coming back.
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut c) = self.convo.try_lock() {
            *c = None;
        } else {
            let convo = self.convo.clone();
            tauri::async_runtime::spawn(async move {
                *convo.lock().await = None;
            });
        }
    }

    /// Handles a command from the bar, the app window, or the microphone.
    /// `point` picks the monitor (physical pixels) the agent should work on.
    pub fn submit(self: &Arc<Self>, text: String, source: &str, point: (i32, i32)) -> Submitted {
        let text = text.trim().to_string();
        if text.is_empty() {
            return Submitted::Ignored;
        }
        let mut running = self.running.lock();
        if let Some(r) = running.as_ref() {
            if is_stop_phrase(&text) {
                r.cancel.cancel();
                return Submitted::Stopped;
            }
            if source == "voice" && is_filler(&text) {
                return Submitted::Ignored;
            }
            r.inbox.lock().push(text.clone());
            self.sink.agent(AgentEvent::Heard { run_id: r.id, text });
            return Submitted::Interjected;
        }
        if source == "voice" {
            let asked_question = self.last_summary.lock().trim_end().ends_with('?');
            if STOP_PHRASES.contains(&normalize(&text).as_str())
                || (is_filler(&text) && !asked_question)
            {
                return Submitted::Ignored;
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        let inbox = Arc::new(Mutex::new(Vec::new()));
        *running = Some(Running {
            id,
            cancel: cancel.clone(),
            inbox: inbox.clone(),
        });
        drop(running);

        self.sink.running_changed(true);
        self.sink.agent(AgentEvent::Started {
            run_id: id,
            command: text.clone(),
            source: source.to_string(),
        });
        let this = self.clone();
        let source = source.to_string();
        tauri::async_runtime::spawn(async move {
            let started = Instant::now();
            let started_at = chrono::Utc::now().timestamp_millis();
            let settings = this.store.get();
            let mut steps = Vec::new();
            let outcome = this
                .run(
                    id,
                    &text,
                    &source,
                    point,
                    &settings,
                    cancel.clone(),
                    inbox,
                    &mut steps,
                )
                .await;
            let (status, summary) = match outcome {
                _ if cancel.is_cancelled() => ("stopped".to_string(), "Stopped.".to_string()),
                Ok(summary) if summary.trim() == "(ignored)" => ("ignored".into(), String::new()),
                Ok(summary) => ("done".into(), summary),
                Err(e) => ("error".into(), e.to_string()),
            };
            *this.last_summary.lock() = summary.clone();
            {
                let mut running = this.running.lock();
                if running.as_ref().map(|r| r.id) == Some(id) {
                    *running = None;
                }
            }
            this.sink.running_changed(false);
            this.sink.agent(AgentEvent::Finished {
                run_id: id,
                status: status.clone(),
                summary: summary.clone(),
            });
            if status != "ignored" {
                this.history.push(HistoryEntry {
                    id: uuid::Uuid::new_v4().to_string(),
                    started_at,
                    duration_ms: started.elapsed().as_millis() as u64,
                    command: text,
                    source,
                    status,
                    summary,
                    steps,
                    model: settings.model_label(),
                });
                this.sink.history_changed();
            }
        });
        Submitted::Started(id)
    }

    /// Everything a conversation bakes in at creation; any change forces a fresh conversation.
    fn provider_key(s: &Settings) -> String {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        s.allow_shell.hash(&mut h);
        s.custom_instructions.hash(&mut h);
        match s.provider {
            Provider::Gateway => {
                s.gateway.api_key.hash(&mut h);
                format!(
                    "gw|{}|{}|{}|{:x}",
                    s.gateway.base_url,
                    s.gateway.model,
                    s.gateway.reasoning_effort,
                    h.finish()
                )
            }
            Provider::Chatgpt => format!(
                "cg|{}|{}|{:x}",
                s.chatgpt.model,
                s.chatgpt.reasoning_effort,
                h.finish()
            ),
        }
    }

    async fn new_convo(&self, settings: &Settings, point: (i32, i32)) -> Result<Convo> {
        if !settings.is_model_ready() {
            return Err(anyhow!(match settings.provider {
                Provider::Gateway => "Add your AI Gateway API key in Skysurf → Settings first.",
                Provider::Chatgpt => "Sign in with ChatGPT in Skysurf → Settings first.",
            }));
        }
        let (bw, bh) = match settings.provider {
            Provider::Gateway => (1366, 800),
            Provider::Chatgpt => (1600, 1000),
        };
        let hooks = self.hooks.clone();
        let computer =
            tokio::task::spawn_blocking(move || Computer::for_point(point, bw, bh, hooks))
                .await??;
        let (sw, sh) = computer.screen_size();
        let system = prompt::system_prompt(&PromptContext {
            os: prompt::os_label(),
            screen_w: sw,
            screen_h: sh,
            user_name: prompt::user_name(),
            allow_shell: settings.allow_shell,
            custom_instructions: &settings.custom_instructions,
        });
        let specs = tool_specs(settings.allow_shell, true);
        let session = match settings.provider {
            Provider::Gateway => Session::Chat(ChatSession::new(
                &settings.gateway.base_url,
                &settings.gateway.api_key,
                &settings.gateway.model,
                &settings.gateway.reasoning_effort,
                system,
                &specs,
            )),
            Provider::Chatgpt => Session::Codex(CodexSession::new(
                self.store.clone(),
                &settings.chatgpt.model,
                &settings.chatgpt.reasoning_effort,
                system,
                &specs,
            )),
        };
        Ok(Convo {
            session,
            computer: Arc::new(computer),
            key: Self::provider_key(settings),
            last_used: Instant::now(),
        })
    }

    async fn observe(computer: &Arc<Computer>) -> Result<Observation> {
        let c = computer.clone();
        tokio::task::spawn_blocking(move || {
            let shot = c.screenshot()?;
            let context = crate::platform::active_window_title()
                .map(|t| format!("Focused window: \"{t}\"."))
                .unwrap_or_default();
            let elements = crate::uia::describe_elements(&c);
            Ok(Observation {
                shot,
                elements,
                context,
            })
        })
        .await?
    }

    #[allow(clippy::too_many_arguments)]
    async fn run(
        &self,
        id: u64,
        text: &str,
        source: &str,
        point: (i32, i32),
        settings: &Settings,
        cancel: CancellationToken,
        inbox: Arc<Mutex<Vec<String>>>,
        steps: &mut Vec<String>,
    ) -> Result<String> {
        let generation = self.generation.load(Ordering::SeqCst);
        let mut slot = self.convo.lock().await;
        let reuse = slot.as_ref().is_some_and(|c| {
            c.key == Self::provider_key(settings)
                && c.last_used.elapsed() < Duration::from_secs(20 * 60)
        });
        let mut convo = match (reuse, slot.take()) {
            (true, Some(c)) => c,
            _ => self.new_convo(settings, point).await?,
        };
        drop(slot);

        let result = self
            .drive(
                id, text, source, settings, &cancel, &inbox, &mut convo, steps,
            )
            .await;
        convo.last_used = Instant::now();
        let mut slot = self.convo.lock().await;
        if self.generation.load(Ordering::SeqCst) == generation {
            *slot = Some(convo);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn drive(
        &self,
        id: u64,
        text: &str,
        source: &str,
        settings: &Settings,
        cancel: &CancellationToken,
        inbox: &Arc<Mutex<Vec<String>>>,
        convo: &mut Convo,
        steps: &mut Vec<String>,
    ) -> Result<String> {
        let computer = convo.computer.clone();
        computer.set_cancel(cancel.clone());
        let obs = Self::observe(&computer).await?;
        let request = if source == "voice" {
            format!("(spoken) {text}")
        } else {
            text.to_string()
        };
        convo.session.add_user(&request, Some(&obs));

        let max_steps = settings.max_steps.clamp(5, MAX_STEPS_LIMIT);
        for step in 1..=max_steps {
            if cancel.is_cancelled() {
                return Ok("Stopped.".into());
            }
            self.sink.agent(AgentEvent::Thinking { run_id: id, step });
            let turn = tokio::select! {
                _ = cancel.cancelled() => return Ok("Stopped.".into()),
                t = convo.session.next() => t?,
            };
            if let Some(note) = short_note(&turn.reasoning).or_else(|| {
                if turn.calls.is_empty() {
                    None
                } else {
                    short_note(&turn.text)
                }
            }) {
                self.sink.agent(AgentEvent::Note {
                    run_id: id,
                    text: note,
                });
            }
            if turn.calls.is_empty() {
                // The user may have added something while the model was answering: keep going.
                let pending: Vec<String> = std::mem::take(&mut *inbox.lock());
                if let Some(extra) = super::interjection_text(&pending) {
                    let obs = Self::observe(&computer).await?;
                    convo.session.add_user(&extra, Some(&obs));
                    continue;
                }
                let summary = turn.text.trim();
                return Ok(if summary.is_empty() {
                    "Done.".into()
                } else {
                    summary.to_string()
                });
            }

            let mut results = Vec::with_capacity(turn.calls.len());
            let mut halted: Option<&'static str> = None;
            let mut finished: Option<String> = None;
            let mut screen_changed = false;
            for call in &turn.calls {
                if cancel.is_cancelled() && halted.is_none() {
                    halted = Some("Not executed: the user stopped the task.");
                }
                if let Some(reason) = halted {
                    results.push(ToolResult {
                        call_id: call.id.clone(),
                        text: reason.into(),
                        is_error: true,
                        image: None,
                    });
                    continue;
                }
                let action = match parse_call(&call.name, &call.args) {
                    Ok(a) => a,
                    Err(e) => {
                        results.push(ToolResult {
                            call_id: call.id.clone(),
                            text: format!("Invalid call: {e}"),
                            is_error: true,
                            image: None,
                        });
                        halted = Some("Not executed: an earlier action in this turn failed.");
                        continue;
                    }
                };
                if let Action::Done { summary } = &action {
                    results.push(ToolResult {
                        call_id: call.id.clone(),
                        text: "OK".into(),
                        is_error: false,
                        image: None,
                    });
                    finished = Some(summary.clone());
                    halted = Some("Not executed: the task was already finished.");
                    continue;
                }
                if (matches!(action, Action::RunShell { .. })) && !settings.allow_shell {
                    results.push(ToolResult {
                        call_id: call.id.clone(),
                        text: "PowerShell is turned off in settings.".into(),
                        is_error: true,
                        image: None,
                    });
                    halted = Some("Not executed: an earlier action in this turn failed.");
                    continue;
                }
                let label = action.label();
                steps.push(label.clone());
                self.sink.agent(AgentEvent::Action {
                    run_id: id,
                    step,
                    label,
                    icon: action.icon().into(),
                });
                screen_changed |= action.changes_screen();
                // Not raced against Stop: `execute` honours cancellation and only returns once any
                // input it started has stopped, so a new task can never overlap old input.
                let exec = execute(&computer, action, cancel).await;
                match exec {
                    Ok((text, image)) => results.push(ToolResult {
                        call_id: call.id.clone(),
                        text,
                        is_error: false,
                        image,
                    }),
                    Err(e) => {
                        let msg = if cancel.is_cancelled() {
                            "Stopped by the user.".to_string()
                        } else {
                            e.to_string()
                        };
                        results.push(ToolResult {
                            call_id: call.id.clone(),
                            text: msg,
                            is_error: true,
                            image: None,
                        });
                        halted = Some("Not executed: an earlier action in this turn failed.");
                    }
                }
            }

            if let Some(summary) = finished {
                let pending: Vec<String> = std::mem::take(&mut *inbox.lock());
                if !pending.is_empty() && !cancel.is_cancelled() {
                    // Something was added while the model was finishing: hand it back instead
                    // of dropping it.
                    let obs = Self::observe(&computer).await?;
                    convo.session.add_results(&results, Some(&obs), &pending);
                    continue;
                }
                convo.session.add_results(&results, None, &[]);
                let s = summary.trim();
                return Ok(if s.is_empty() {
                    "Done.".into()
                } else {
                    s.to_string()
                });
            }
            if cancel.is_cancelled() {
                convo.session.add_results(
                    &results,
                    None,
                    &["(The user stopped this task.)".to_string()],
                );
                return Ok("Stopped.".into());
            }
            if screen_changed {
                tokio::time::sleep(Duration::from_millis(450)).await;
            }
            let obs = Self::observe(&computer).await?;
            let interjections: Vec<String> = std::mem::take(&mut *inbox.lock());
            convo
                .session
                .add_results(&results, Some(&obs), &interjections);
        }
        Ok(format!("I stopped after {max_steps} steps without finishing. Tell me how you'd like to continue."))
    }
}

/// Runs one action. Blocking input runs on the blocking pool.
async fn execute(
    computer: &Arc<Computer>,
    action: Action,
    cancel: &CancellationToken,
) -> Result<(String, Option<crate::computer::Shot>)> {
    let stopped = || anyhow!("stopped by the user");
    match action {
        // Async actions can simply be dropped on Stop (the shell is killed on drop).
        Action::OpenApp { name } => tokio::select! {
            _ = cancel.cancelled() => Err(stopped()),
            r = crate::platform::open_app(&name) => Ok((r?, None)),
        },
        Action::OpenUrl { url } => Ok((crate::platform::open_url(&url)?, None)),
        Action::RunShell { command } => tokio::select! {
            _ = cancel.cancelled() => Err(stopped()),
            r = crate::platform::run_shell(&command, Duration::from_secs(60)) => Ok((r?, None)),
        },
        Action::Wait { secs } => tokio::select! {
            _ = cancel.cancelled() => Err(stopped()),
            _ = tokio::time::sleep(Duration::from_secs_f64(secs)) => Ok(("Waited.".into(), None)),
        },
        other => {
            // Blocking input checks the computer's cancel token between steps, so awaiting the
            // worker here returns promptly after Stop with nothing left running.
            let c = computer.clone();
            let cancel_flag = cancel.clone();
            tokio::task::spawn_blocking(move || -> Result<(String, Option<crate::computer::Shot>)> {
                match other {
                    Action::Click { x, y, button, count, hold } => c.click(Some((x, y)), button, count, &hold)?,
                    Action::MoveMouse { x, y } => c.mouse_move(x, y)?,
                    Action::Drag { from, to } => c.drag(from, to, "")?,
                    Action::Scroll { x, y, dir, amount } => c.scroll(Some((x, y)), dir, amount, "")?,
                    Action::TypeText { text, enter } => {
                        c.type_text(&text)?;
                        if enter && !cancel_flag.is_cancelled() {
                            std::thread::sleep(Duration::from_millis(60));
                            c.press_keys("Return", 1)?;
                        }
                    }
                    Action::PressKeys { keys, repeat } => c.press_keys(&keys, repeat)?,
                    Action::Zoom { region } => {
                        let shot = c.zoom(region)?;
                        return Ok(("Here is the zoomed region (coordinates still refer to the full screenshot).".into(), Some(shot)));
                    }
                    _ => {}
                }
                Ok(("OK".into(), None))
            })
            .await?
        }
    }
}

/// Upper bound for the per-task step limit (Settings uses the same value).
pub const MAX_STEPS_LIMIT: u32 = 400;

/// First sentence-ish of a progress note, for the status pill.
fn short_note(s: &str) -> Option<String> {
    let t = s.trim().trim_start_matches(['*', '#', ' ']);
    if t.is_empty() {
        return None;
    }
    let line = t.lines().find(|l| !l.trim().is_empty())?.trim();
    let mut out: String = line.chars().take(160).collect();
    if line.chars().count() > 160 {
        out.push('…');
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_phrases() {
        assert!(is_stop_phrase("Stop!"));
        assert!(is_stop_phrase("okay, stop."));
        assert!(is_stop_phrase("Stop, stop."));
        assert!(!is_stop_phrase("stop the music"));
        assert!(!is_stop_phrase("pause the video"));
        assert!(!is_stop_phrase("wait"));
        assert!(!is_stop_phrase("don't stop until it's done"));
        assert!(!is_stop_phrase("open settings"));
    }

    #[test]
    fn fillers() {
        assert!(is_filler("Um."));
        assert!(is_filler("uh, okay"));
        assert!(!is_filler("open spotify"));
    }
}
