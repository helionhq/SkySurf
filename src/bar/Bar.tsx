import { useEffect, useLayoutEffect, useRef, useState } from "react";
import { getCurrentWindow, LogicalSize } from "@tauri-apps/api/window";
import { api, subscribe } from "../shared/api";
import { Icon, Logo } from "../shared/icons";
import type { AgentEvent, VoiceState } from "../shared/types";

const WIDTH = 460;
const MARGIN = 10; // transparent room around the pill for its shadow
const RESULT_MS = 9000;

type Phase =
  | { kind: "idle" }
  | { kind: "running"; runId: number; label: string }
  | { kind: "result"; status: string; summary: string };

export function Bar() {
  const [phase, setPhase] = useState<Phase>({ kind: "idle" });
  const [voice, setVoice] = useState<VoiceState>("off");
  const [voiceMsg, setVoiceMsg] = useState<string | null>(null);
  const [muted, setMuted] = useState(false);
  const [level, setLevel] = useState(0);
  const shellRef = useRef<HTMLDivElement>(null);
  const resultTimer = useRef<number | undefined>(undefined);

  useEffect(() => {
    api
      .bootstrap()
      .then((b) => {
        setMuted(b.muted);
        setVoice(b.voice_state);
      })
      .catch(() => {});

    const onAgent = (e: AgentEvent) => {
      if (e.type === "finished") {
        window.clearTimeout(resultTimer.current);
        if (e.status === "ignored") {
          setPhase({ kind: "idle" });
          return;
        }
        setPhase({ kind: "result", status: e.status, summary: e.summary });
        resultTimer.current = window.setTimeout(() => setPhase({ kind: "idle" }), RESULT_MS);
        return;
      }
      setPhase((p) => {
        switch (e.type) {
          case "started":
            window.clearTimeout(resultTimer.current);
            return { kind: "running", runId: e.run_id, label: "Looking at the screen" };
          case "thinking":
            if (p.kind !== "running" || p.runId !== e.run_id) return p;
            return { ...p, label: e.step <= 1 ? "Looking at the screen" : "Thinking" };
          case "action":
            if (p.kind !== "running" || p.runId !== e.run_id) return p;
            return { ...p, label: e.label };
          default:
            return p;
        }
      });
    };

    return subscribe({
      agent: onAgent,
      voice: (e) => {
        if (e.type === "state") {
          setVoice(e.state);
          setVoiceMsg(e.message ?? null);
          if (e.state === "muted") setMuted(true);
          if (e.state === "listening") setMuted(false);
        } else if (e.type === "level") {
          setLevel(e.rms);
        }
      },
      session: (e) => {
        if (e.open) setPhase((p) => (p.kind === "running" ? p : { kind: "idle" }));
      },
    });
  }, []);

  // Keep the native window exactly the size of the pill so nothing invisible blocks clicks.
  useLayoutEffect(() => {
    const el = shellRef.current;
    if (!el) return;
    const win = getCurrentWindow();
    let last = 0;
    const ro = new ResizeObserver(() => {
      const h = Math.ceil(el.getBoundingClientRect().height) + MARGIN * 2;
      if (h !== last) {
        last = h;
        win.setSize(new LogicalSize(WIDTH, h)).catch(() => {});
      }
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  const toggleMute = () => {
    if (voice === "off" || voice === "error") {
      api.openMain("voice");
      return;
    }
    const next = !muted;
    setMuted(next);
    api.setMuted(next);
  };

  const running = phase.kind === "running";
  const live = voice === "listening" && !muted;

  let status: { text: string; tone: "shimmer" | "calm" | "dim" | "warn"; key: string };
  if (phase.kind === "running") status = { text: phase.label, tone: "shimmer", key: `r-${phase.label}` };
  else if (voice === "connecting") status = { text: "Connecting", tone: "shimmer", key: "connecting" };
  else if (voice === "error") status = { text: shortVoiceError(voiceMsg), tone: "warn", key: "verr" };
  else if (voice === "off") status = { text: "Voice is off", tone: "dim", key: "off" };
  else if (muted) status = { text: "Muted", tone: "dim", key: "muted" };
  else status = { text: "Listening", tone: "calm", key: "listening" };

  return (
    <div className="bar-frame" style={{ padding: MARGIN }}>
      <div className={`pill ${running ? "is-running" : ""}`} ref={shellRef}>
        <div className="pill-row" data-tauri-drag-region>
          <div className={`orb ${running ? "spin" : ""} ${live && !running ? "live" : ""}`} data-tauri-drag-region>
            {live && !running && <span className="orb-level" style={{ transform: `scale(${1 + Math.min(level * 10, 0.55)})` }} />}
            <Logo size={22} />
          </div>

          {phase.kind === "result" ? (
            <div className={`result ${phase.status}`} data-tauri-drag-region>
              {phase.summary || (phase.status === "stopped" ? "Stopped" : "Done")}
            </div>
          ) : (
            <div
              className={`status ${status.tone}`}
              key={status.key}
              data-tauri-drag-region
              onClick={voice === "off" || voice === "error" ? () => api.openMain("voice") : undefined}
              title={voice === "error" ? voiceMsg ?? undefined : undefined}
            >
              {status.text}
            </div>
          )}

          <div className="pill-actions">
            <button className={`pbtn mic ${muted ? "muted" : ""} ${voice}`} onClick={toggleMute} title={micTitle(voice, muted)}>
              <Icon name={muted || voice === "off" || voice === "error" ? "micOff" : "mic"} size={16} />
            </button>
            {running ? (
              <button className="pbtn stop" onClick={() => api.stop()} title="Stop (Esc)">
                <Icon name="stop" size={12} />
              </button>
            ) : (
              <button className="pbtn" onClick={() => api.closeSession()} title="End session">
                <Icon name="x" size={16} />
              </button>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}

function micTitle(voice: VoiceState, muted: boolean) {
  if (voice === "off") return "Voice is off. Click to set it up";
  if (voice === "error") return "Voice problem. Click to open settings";
  return muted ? "Unmute" : "Mute";
}

function shortVoiceError(msg: string | null) {
  if (!msg) return "Voice unavailable";
  if (/key/i.test(msg)) return "Voice key rejected";
  if (/microphone/i.test(msg)) return "Microphone unavailable";
  return "Voice disconnected";
}
