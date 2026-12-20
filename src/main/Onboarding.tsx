import { useState } from "react";
import { api, errorText } from "../shared/api";
import { Icon, Logo } from "../shared/icons";
import type { Settings } from "../shared/types";
import { isModelReady } from "../shared/types";
import { ModelSection, VoiceSection } from "./sections";
import { Button, Kbd, Row, Toggle } from "./ui";

const STEPS = ["Welcome", "Model", "Voice", "Ready"] as const;

export function Onboarding({ settings, onDone }: { settings: Settings; onDone: (s: Settings) => void }) {
  const [step, setStep] = useState(0);
  const [draft, setDraftState] = useState<Settings>(settings);
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const setDraft = (f: (d: Settings) => Settings) => setDraftState((d) => f(d));

  const persist = async (patch?: Partial<Settings>) => {
    const next = { ...draft, ...patch };
    const saved = await api.saveSettings(next);
    setDraftState(saved);
    return saved;
  };

  const next = async () => {
    setErr(null);
    setBusy(true);
    try {
      if (step === 1 || step === 2) await persist();
      setStep((s) => s + 1);
    } catch (e) {
      setErr(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const finish = async (thenOpenSession: boolean) => {
    setBusy(true);
    setErr(null);
    try {
      const saved = await persist({ onboarded: true });
      onDone(saved);
      if (thenOpenSession) await api.openSession();
    } catch (e) {
      setErr(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const modelReady = isModelReady(draft);

  return (
    <div className="onboarding">
      <div className="onb-card">
        <div className="onb-progress">
          {STEPS.map((s, i) => (
            <div key={s} className={`onb-step ${i === step ? "current" : i < step ? "done" : ""}`}>
              <span className="onb-dot">{i < step ? <Icon name="check" size={12} /> : i + 1}</span>
              {s}
            </div>
          ))}
        </div>

        {step === 0 && (
          <div className="onb-body center">
            <Logo size={72} />
            <h1>Meet Skysurf</h1>
            <p className="lead">
              Say what you want done and Skysurf does it on your PC, using the mouse and keyboard just like you would. No approvals, no
              hand-holding.
            </p>
            <div className="onb-points">
              <div>
                <Icon name="mic" size={18} />
                <span>Open a session with a shortcut and just talk. It keeps listening until you close it.</span>
              </div>
              <div>
                <Icon name="cursor" size={18} />
                <span>It looks at your screen, clicks, types and scrolls to get the job done.</span>
              </div>
              <div>
                <Icon name="stop" size={18} />
                <span>Press Esc or say “stop” to take back control instantly.</span>
              </div>
            </div>
          </div>
        )}

        {step === 1 && (
          <div className="onb-body">
            <h1>Connect a model</h1>
            <p className="lead">This is the brain that sees your screen and decides what to do.</p>
            <ModelSection draft={draft} setDraft={setDraft} compact />
          </div>
        )}

        {step === 2 && (
          <div className="onb-body">
            <h1>Turn on voice</h1>
            <p className="lead">Optional, but it is the best way to use Skysurf. You can always type instead.</p>
            <VoiceSection draft={draft} setDraft={setDraft} compact />
          </div>
        )}

        {step === 3 && (
          <div className="onb-body center">
            <div className="onb-hotkey">
              <Kbd combo={draft.hotkey} />
            </div>
            <h1>You're all set</h1>
            <p className="lead">
              {draft.voice.assemblyai_key ? (
                <>
                  Press <b>{draft.hotkey}</b> anywhere to start a session, then just say what you want. A small bar at the top of
                  your screen shows what Skysurf is doing.
                </>
              ) : (
                <>Type tasks on the Home screen. Add a voice key later to start sessions from anywhere with {draft.hotkey}.</>
              )}
            </p>
            <div className="onb-options">
              <Row title="Launch Skysurf when I sign in" desc="It waits quietly in the tray.">
                <Toggle checked={draft.launch_at_login} onChange={(launch_at_login) => setDraft((d) => ({ ...d, launch_at_login }))} />
              </Row>
            </div>
          </div>
        )}

        {err && <div className="banner err">{err}</div>}

        <div className="onb-foot">
          {step > 0 ? (
            <Button variant="ghost" onClick={() => setStep((s) => s - 1)}>
              Back
            </Button>
          ) : (
            <span />
          )}
          <div className="inline-actions">
            {step === 2 && !draft.voice.assemblyai_key && (
              <Button variant="ghost" onClick={() => setStep(3)}>
                Skip for now
              </Button>
            )}
            {step < 3 ? (
              <Button variant="primary" busy={busy} disabled={step === 1 && !modelReady} onClick={next}>
                {step === 0 ? "Get started" : "Continue"}
              </Button>
            ) : (
              <>
                <Button variant="ghost" busy={busy} onClick={() => finish(false)}>
                  Open Skysurf
                </Button>
                <Button variant="primary" busy={busy} onClick={() => finish(true)}>
                  Start a session
                </Button>
              </>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
