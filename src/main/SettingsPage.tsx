import { useEffect, useRef, useState } from "react";
import { api, errorText } from "../shared/api";
import type { Settings } from "../shared/types";
import { ModelSection, VoiceSection } from "./sections";
import { Button, HotkeyInput, Row, Toggle } from "./ui";

export function SettingsPage({
  settings,
  anchor,
  hotkeyError,
  onSaved,
}: {
  settings: Settings;
  anchor: string | null;
  hotkeyError: string | null;
  onSaved: (s: Settings) => void;
}) {
  const [draft, setDraftState] = useState<Settings>(settings);
  const [saving, setSaving] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const [savedFlash, setSavedFlash] = useState(false);
  const scroller = useRef<HTMLDivElement>(null);

  // Adopt outside changes (e.g. ChatGPT sign-in) for fields the user hasn't touched.
  const base = useRef(settings);
  useEffect(() => {
    setDraftState((d) => (JSON.stringify(d) === JSON.stringify(base.current) ? settings : { ...d, chatgpt: { ...d.chatgpt, auth: settings.chatgpt.auth } }));
    base.current = settings;
  }, [settings]);

  useEffect(() => {
    if (!anchor) return;
    const el = document.getElementById(`settings-${anchor}`);
    el?.scrollIntoView({ behavior: "smooth", block: "start" });
  }, [anchor]);

  const setDraft = (f: (d: Settings) => Settings) => setDraftState((d) => f(d));
  const dirty = JSON.stringify(draft) !== JSON.stringify(settings);

  const save = async () => {
    setSaving(true);
    setErr(null);
    try {
      const saved = await api.saveSettings(draft);
      base.current = saved;
      setDraftState(saved);
      onSaved(saved);
      setSavedFlash(true);
      window.setTimeout(() => setSavedFlash(false), 1600);
    } catch (e) {
      setErr(errorText(e));
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="page settings" ref={scroller}>
      <div className="page-head">
        <div>
          <h1>Settings</h1>
          <p className="muted">Changes apply as soon as you save.</p>
        </div>
      </div>

      <section className="card" id="settings-model">
        <h2 className="card-title">Model</h2>
        <ModelSection draft={draft} setDraft={setDraft} />
      </section>

      <section className="card" id="settings-voice">
        <h2 className="card-title">Voice</h2>
        <VoiceSection draft={draft} setDraft={setDraft} />
      </section>

      <section className="card" id="settings-general">
        <h2 className="card-title">General</h2>
        <div className="section-stack">
          <Row title="Session shortcut" desc={hotkeyError ? <span className="err-text">{hotkeyError}</span> : "Opens or closes the Skysurf bar from anywhere."}>
            <HotkeyInput value={draft.hotkey} onChange={(hotkey) => setDraft((d) => ({ ...d, hotkey }))} />
          </Row>
          <Row title="Launch at login" desc="Starts quietly in the tray so the shortcut always works.">
            <Toggle checked={draft.launch_at_login} onChange={(launch_at_login) => setDraft((d) => ({ ...d, launch_at_login }))} label="Launch at login" />
          </Row>
          <Row title="Let Skysurf use PowerShell" desc="Faster for file and system tasks. Turn off to restrict it to the mouse and keyboard.">
            <Toggle checked={draft.allow_shell} onChange={(allow_shell) => setDraft((d) => ({ ...d, allow_shell }))} label="Allow PowerShell" />
          </Row>
          <Row title="Step limit" desc="The most actions Skysurf takes on one task before stopping.">
            <input
              className="input narrow"
              type="number"
              min={5}
              max={400}
              value={draft.max_steps}
              onChange={(e) => setDraft((d) => ({ ...d, max_steps: Math.max(5, Math.min(400, Number(e.target.value) || 80)) }))}
            />
          </Row>
          <Row stack title="Custom instructions" desc="Anything Skysurf should always know: your name, preferred apps, how you like things done.">
            <textarea
              className="textarea"
              rows={4}
              value={draft.custom_instructions}
              placeholder="I use Chrome, not Edge. My work files are in D:\Work. Keep replies short."
              onChange={(e) => setDraft((d) => ({ ...d, custom_instructions: e.target.value }))}
            />
          </Row>
        </div>
      </section>

      <section className="card">
        <h2 className="card-title">Help</h2>
        <div className="section-stack">
          <Row title="Stop a task" desc="Press Esc, say “stop”, or click Stop on the bar." />
          <Row title="Logs" desc="Useful if something goes wrong.">
            <Button variant="ghost" icon="file" onClick={() => api.openLogs()}>
              Open logs
            </Button>
          </Row>
          <Row title="Quit Skysurf" desc="Closing the window keeps Skysurf running in the tray.">
            <Button variant="ghost" icon="power" onClick={() => api.quit()}>
              Quit
            </Button>
          </Row>
        </div>
      </section>

      <div className={`save-bar ${dirty || saving || err || savedFlash ? "show" : ""}`}>
        {err ? <span className="err-text">{err}</span> : savedFlash && !dirty ? <span className="ok-text">Saved</span> : <span>You have unsaved changes</span>}
        <div className="inline-actions">
          <Button variant="ghost" disabled={!dirty || saving} onClick={() => { setDraftState(settings); setErr(null); }}>
            Discard
          </Button>
          <Button variant="primary" busy={saving} disabled={!dirty} onClick={save}>
            Save changes
          </Button>
        </div>
      </div>
    </div>
  );
}
