import { useState } from "react";
import { api, errorText } from "../shared/api";
import { STATUS_LABEL, timeAgo } from "../shared/format";
import { Icon } from "../shared/icons";
import type { HistoryEntry, Settings, VoiceState } from "../shared/types";
import { isModelReady, modelLabel } from "../shared/types";
import type { LiveRun, Page } from "./App";
import { Kbd } from "./ui";

const SUGGESTIONS = [
  "Open Spotify and play my liked songs",
  "Turn on dark mode in Windows settings",
  "Find the latest invoice in my Downloads folder and open it",
  "Open YouTube and search for lo-fi beats",
  "Make a new Word doc titled Weekly Notes",
  "Mute notifications for an hour",
];

function greeting() {
  const h = new Date().getHours();
  if (h < 5) return "Up late";
  if (h < 12) return "Good morning";
  if (h < 18) return "Good afternoon";
  return "Good evening";
}

export function Home({
  settings,
  history,
  live,
  voice,
  hotkeyError,
  go,
}: {
  settings: Settings;
  history: HistoryEntry[];
  live: LiveRun | null;
  voice: VoiceState;
  hotkeyError: string | null;
  go: (p: Page, anchor?: string) => void;
}) {
  const [text, setText] = useState("");
  const [err, setErr] = useState<string | null>(null);
  const ready = isModelReady(settings);
  const voiceReady = settings.voice.enabled && settings.voice.assemblyai_key.length > 0;

  const run = async (t: string) => {
    const cmd = t.trim();
    if (!cmd) return;
    if (!ready) {
      go("settings", "model");
      return;
    }
    setErr(null);
    try {
      await api.run(cmd, "app");
      setText("");
    } catch (e) {
      setErr(errorText(e));
    }
  };

  const recent = history.filter((h) => h.status !== "ignored").slice(0, 5);

  return (
    <div className="page home">
      <header className="home-hero">
        <h1>{greeting()}.</h1>
        <p>What should Skysurf do on your computer?</p>
      </header>

      <div className="composer">
        <textarea
          value={text}
          rows={2}
          placeholder="Describe a task, like “rename the screenshots on my desktop by date”"
          onChange={(e) => setText(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === "Enter" && !e.shiftKey) {
              e.preventDefault();
              run(text);
            }
          }}
        />
        <div className="composer-foot">
          <span className="muted small">
            {voiceReady ? (
              <>
                Or press <Kbd combo={settings.hotkey} /> anywhere and just say it
              </>
            ) : (
              "Add a voice key in Settings to talk to Skysurf from anywhere"
            )}
          </span>
          <button className="run-btn" disabled={!text.trim()} onClick={() => run(text)}>
            Run <Icon name="send" size={15} />
          </button>
        </div>
      </div>
      {err && <div className="banner err">{err}</div>}

      {live && (
        <div className="live-card">
          <span className="spinner" />
          <div>
            <div className="live-title">{live.command}</div>
            <div className="muted small">
              {live.label} · step {live.steps}
            </div>
          </div>
          <button className="btn danger" onClick={() => api.stop()}>
            Stop
          </button>
        </div>
      )}

      <div className="status-grid">
        <button className={`status-card ${ready ? "ok" : "warn"}`} onClick={() => go("settings", "model")}>
          <Icon name="sparkle" size={18} />
          <div>
            <div className="status-title">{ready ? "Model connected" : "Connect a model"}</div>
            <div className="status-desc">{ready ? modelLabel(settings) : "Add your Vercel AI Gateway key or sign in with ChatGPT"}</div>
          </div>
        </button>
        <button className={`status-card ${voiceReady ? (voice === "error" ? "warn" : "ok") : "idle"}`} onClick={() => go("settings", "voice")}>
          <Icon name="mic" size={18} />
          <div>
            <div className="status-title">{voiceReady ? (voice === "error" ? "Voice needs attention" : "Voice ready") : "Voice is off"}</div>
            <div className="status-desc">{voiceReady ? "Continuous listening during sessions" : "Add an AssemblyAI key to talk to Skysurf"}</div>
          </div>
        </button>
        <button className={`status-card ${hotkeyError ? "warn" : "ok"}`} onClick={() => go("settings", "general")}>
          <Icon name="keyboard" size={18} />
          <div>
            <div className="status-title">{hotkeyError ? "Shortcut unavailable" : "Shortcut"}</div>
            <div className="status-desc">{hotkeyError ?? <Kbd combo={settings.hotkey} />}</div>
          </div>
        </button>
      </div>

      {recent.length === 0 ? (
        <section>
          <h2 className="section-title">Try something</h2>
          <div className="suggestions">
            {SUGGESTIONS.map((s) => (
              <button key={s} className="suggestion" onClick={() => setText(s)}>
                {s}
              </button>
            ))}
          </div>
        </section>
      ) : (
        <section>
          <div className="section-head">
            <h2 className="section-title">Recent</h2>
            <button className="text-btn" onClick={() => go("activity")}>
              See all <Icon name="chevronRight" size={14} />
            </button>
          </div>
          <div className="recent-list">
            {recent.map((h) => (
              <button key={h.id} className="recent-item" onClick={() => setText(h.command)} title="Use this command again">
                <span className={`status-pill ${h.status}`}>{STATUS_LABEL[h.status] ?? h.status}</span>
                <span className="recent-cmd">{h.command}</span>
                <span className="muted small">{timeAgo(h.started_at)}</span>
              </button>
            ))}
          </div>
        </section>
      )}
    </div>
  );
}
