// The floating HUD: a faithful port of the original Skysurf frosted-glass capsule.
// One 46px single-row pill: status on the left (shimmering while live), mic + stop/close on the right.
import { useEffect, useRef, useState } from "react";
import { api, subscribe } from "../shared/api";
import type { AgentEvent, VoiceState } from "../shared/types";

type Phase =
  | { kind: "idle" }
  | { kind: "busy"; runId: number; label: string }
  | { kind: "done"; text: string }
  | { kind: "error"; text: string };

/** Appends "..." unless the status already ends with "." or "…" (as the original HUD did). */
function withDots(s: string) {
  const t = s.trim();
  return t.endsWith(".") || t.endsWith("…") ? t : `${t}...`;
}

function toastMs(text: string) {
  return Math.min(12000, Math.max(4200, text.length * 60));
}

export function Bar() {
  const [phase, setPhase] = useState<Phase>({ kind: "idle" });
  const [voice, setVoice] = useState<VoiceState>("off");
  const [muted, setMuted] = useState(false);
  const [levels, setLevels] = useState<number[]>([0, 0, 0]);
  const [enterKey, setEnterKey] = useState(0);
  const toast = useRef<number | undefined>(undefined);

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
        window.clearTimeout(toast.current);
        if (e.status === "ignored") return setPhase({ kind: "idle" });
        const text = e.summary.trim() || (e.status === "stopped" ? "Stopped." : "Done.");
        setPhase(e.status === "error" ? { kind: "error", text } : { kind: "done", text });
        toast.current = window.setTimeout(() => setPhase({ kind: "idle" }), toastMs(text));
        return;
      }
      setPhase((p) => {
        if (e.type === "started") {
          window.clearTimeout(toast.current);
          return { kind: "busy", runId: e.run_id, label: "Looking at the screen" };
        }
        if (p.kind !== "busy" || p.runId !== e.run_id) return p;
        if (e.type === "thinking") return { ...p, label: e.step <= 1 ? "Looking at the screen" : "Thinking" };
        if (e.type === "action") return { ...p, label: e.label };
        return p;
      });
    };

    return subscribe({
      agent: onAgent,
      voice: (e) => {
        if (e.type === "state") {
          setVoice(e.state);
          if (e.state === "muted") setMuted(true);
          if (e.state === "listening") setMuted(false);
        } else if (e.type === "level") {
          setLevels((l) => [...l.slice(-5), Math.min(1, e.rms * 8)]);
        }
      },
      session: (e) => {
        if (!e.open) return;
        setEnterKey((k) => k + 1);
        setPhase((p) => (p.kind === "busy" ? p : { kind: "idle" }));
      },
    });
  }, []);

  const busy = phase.kind === "busy";
  const listening = voice === "listening" && !muted;
  const recent = levels.slice(-3);
  const energy = recent.reduce((a, b) => a + b, 0) / recent.length;

  let field: { text: string; shimmer: boolean; alpha: number };
  if (phase.kind === "busy") field = { text: withDots(phase.label), shimmer: true, alpha: 1 };
  else if (phase.kind === "done" || phase.kind === "error") field = { text: phase.text, shimmer: false, alpha: 0.85 };
  else if (voice === "connecting") field = { text: "Connecting...", shimmer: true, alpha: 1 };
  else if (voice === "error") field = { text: "Voice unavailable · open settings", shimmer: false, alpha: 0.55 };
  else if (voice === "off") field = { text: "Voice is off · open settings", shimmer: false, alpha: 0.45 };
  else if (muted) field = { text: "Mic muted", shimmer: false, alpha: 0.45 };
  else field = { text: "Listening...", shimmer: true, alpha: 1 };

  const needsSetup = !busy && phase.kind === "idle" && (voice === "off" || voice === "error");

  const toggleMic = () => {
    if (voice === "off" || voice === "error") return void api.openMain("voice");
    const next = !muted;
    setMuted(next);
    api.setMuted(next);
  };

  return (
    <div className="hud" key={enterKey}>
      <div className="glass" data-tauri-drag-region>
        <div
          className={`field ${field.shimmer ? "shimmer" : ""} ${needsSetup ? "link" : ""}`}
          style={field.shimmer ? undefined : { color: `rgba(255,255,255,${field.alpha})` }}
          title={phase.kind === "done" || phase.kind === "error" ? phase.text : undefined}
          onClick={needsSetup ? () => api.openMain("voice") : undefined}
          data-tauri-drag-region={needsSetup ? undefined : true}
          key={field.text}
        >
          {field.text}
        </div>
        <div className="controls">
          <button
            className={`disc mic ${muted ? "muted" : listening ? "listening" : ""}`}
            onClick={toggleMic}
            title={muted ? "Unmute" : voice === "off" || voice === "error" ? "Set up voice" : "Mute"}
          >
            {listening && (
              <span
                className="ring"
                style={{ transform: `scale(${(16 + 1.6 * energy) / 15})`, opacity: 0.35 + energy * 0.65 }}
              />
            )}
            {listening && energy > 0.15 ? <Equalizer levels={recent} /> : <MicIcon muted={muted || voice === "off" || voice === "error"} />}
          </button>
          {busy ? (
            <button className="disc stop" onClick={() => api.stop()} title="Stop (Esc)">
              <span className="square" />
            </button>
          ) : (
            <button className="disc close" onClick={() => api.closeSession()} title="End session">
              <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round">
                <path d="M7 7l10 10M17 7 7 17" />
              </svg>
            </button>
          )}
        </div>
      </div>
    </div>
  );
}

function MicIcon({ muted }: { muted: boolean }) {
  return (
    <svg width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round">
      <rect x="9" y="3" width="6" height="11.5" rx="3" />
      <path d="M5.5 11c0 8.2 13 8.2 13 0M12 17.6V21" />
      {muted && (
        <>
          <path d="M5.5 5.5l13 13" stroke="rgb(28,29,34)" strokeWidth="3.6" />
          <path d="M5.5 5.5l13 13" />
        </>
      )}
    </svg>
  );
}

function Equalizer({ levels }: { levels: number[] }) {
  const [a = 0, b = 0, c = 0] = levels.slice(-3);
  const bars = [b * 0.72, a, c * 0.72]; // tallest in the middle
  return (
    <span className="eq">
      {bars.map((v, i) => (
        <span key={i} style={{ height: `${4 + 9 * Math.max(0, Math.min(1, v))}px` }} />
      ))}
    </span>
  );
}
