import { useCallback, useEffect, useRef, useState } from "react";
import { api, subscribe } from "../shared/api";
import { Icon, Logo } from "../shared/icons";
import type { Bootstrap, HistoryEntry, Settings, VoiceState } from "../shared/types";
import { Activity } from "./Activity";
import { Home } from "./Home";
import { Onboarding } from "./Onboarding";
import { SettingsPage } from "./SettingsPage";

export type Page = "home" | "activity" | "settings";

export interface LiveRun {
  runId: number;
  command: string;
  label: string;
  steps: number;
}

export function App() {
  const [boot, setBoot] = useState<Bootstrap | null>(null);
  const [settings, setSettings] = useState<Settings | null>(null);
  const [history, setHistory] = useState<HistoryEntry[]>([]);
  const [page, setPage] = useState<Page>("home");
  const [anchor, setAnchor] = useState<string | null>(null);
  const [live, setLive] = useState<LiveRun | null>(null);
  const [voice, setVoice] = useState<VoiceState>("off");
  const [sessionOpen, setSessionOpen] = useState(false);
  const historyTimer = useRef<number | undefined>(undefined);

  const refreshHistory = useCallback(() => {
    window.clearTimeout(historyTimer.current);
    historyTimer.current = window.setTimeout(() => {
      api
        .bootstrap()
        .then((b) => {
          setHistory(b.history);
          setBoot(b);
        })
        .catch(() => {});
    }, 50);
  }, []);

  useEffect(() => {
    api.bootstrap().then((b) => {
      setBoot(b);
      setSettings(b.settings);
      setHistory(b.history);
      setVoice(b.voice_state);
      setSessionOpen(b.session_open);
    });
    return subscribe({
      settings: setSettings,
      history: refreshHistory,
      session: (e) => setSessionOpen(e.open),
      voice: (e) => {
        if (e.type === "state") setVoice(e.state);
      },
      agent: (e) => {
        if (e.type === "started") setLive({ runId: e.run_id, command: e.command, label: "Starting", steps: 0 });
        else if (e.type === "action") setLive((l) => (l && l.runId === e.run_id ? { ...l, label: e.label, steps: e.step } : l));
        else if (e.type === "finished") setLive((l) => (l && l.runId === e.run_id ? null : l));
      },
      navigate: (section) => {
        if (section === "activity" || section === "home") {
          setPage(section);
          setAnchor(null);
        } else {
          setPage("settings");
          setAnchor(section === "settings" ? null : section);
        }
      },
    });
  }, [refreshHistory]);

  if (!boot || !settings) {
    return (
      <div className="splash">
        <Logo size={44} />
      </div>
    );
  }

  if (!settings.onboarded) {
    return <Onboarding settings={settings} onDone={(s) => setSettings(s)} />;
  }

  const nav: { id: Page; label: string; icon: string }[] = [
    { id: "home", label: "Home", icon: "home" },
    { id: "activity", label: "Activity", icon: "activity" },
    { id: "settings", label: "Settings", icon: "settings" },
  ];

  return (
    <div className="app">
      <aside className="sidebar">
        <div className="brand">
          <Logo size={28} />
          <span>Skysurf</span>
        </div>
        <nav>
          {nav.map((n) => (
            <button
              key={n.id}
              className={`nav-item ${page === n.id ? "active" : ""}`}
              onClick={() => {
                setPage(n.id);
                setAnchor(null);
              }}
            >
              <Icon name={n.icon} size={18} />
              {n.label}
              {n.id === "activity" && live && <span className="nav-dot" />}
            </button>
          ))}
        </nav>
        <div className="sidebar-foot">
          <button className={`session-btn ${sessionOpen ? "on" : ""}`} onClick={() => (sessionOpen ? api.closeSession() : api.openSession())}>
            <span className="session-dot" />
            {sessionOpen ? "Session on" : "Start session"}
          </button>
          <div className="version">v{boot.version}</div>
        </div>
      </aside>
      <main className="content">
        {page === "home" && (
          <Home settings={settings} history={history} live={live} voice={voice} hotkeyError={boot.hotkey_error} go={(p, a) => { setPage(p); setAnchor(a ?? null); }} />
        )}
        {page === "activity" && <Activity history={history} live={live} />}
        {page === "settings" && <SettingsPage settings={settings} anchor={anchor} hotkeyError={boot.hotkey_error} onSaved={(s) => { setSettings(s); refreshHistory(); }} />}
      </main>
    </div>
  );
}
