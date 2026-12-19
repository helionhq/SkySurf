import { useEffect, useState } from "react";
import { api, errorText } from "../shared/api";
import { Icon } from "../shared/icons";
import type { Settings } from "../shared/types";
import { Button, Row, SecretInput, Segmented, TestResult, Toggle, type TestState } from "./ui";

type Draft = Settings;
type SetDraft = (f: (d: Draft) => Draft) => void;

const GATEWAY_SUGGESTED = ["deepseek/deepseek-v4.1-flash-1214"];

const CHATGPT_SUGGESTED = ["gpt-6.1-terra"];

const EFFORTS = [
  { value: "", label: "Default" },
  { value: "low", label: "Low" },
  { value: "medium", label: "Medium" },
  { value: "high", label: "High" },
];

export function ModelSection({ draft, setDraft, compact }: { draft: Draft; setDraft: SetDraft; compact?: boolean }) {
  return (
    <div className="section-stack">
      <Row title="Provider" desc={compact ? undefined : "Which model drives the agent."}>
        <Segmented
          value={draft.provider}
          options={[
            { value: "gateway", label: "Vercel AI Gateway" },
            { value: "chatgpt", label: "ChatGPT" },
          ]}
          onChange={(provider) => setDraft((d) => ({ ...d, provider }))}
        />
      </Row>
      {draft.provider === "gateway" ? <GatewayFields draft={draft} setDraft={setDraft} /> : <ChatgptFields draft={draft} setDraft={setDraft} />}
    </div>
  );
}

function GatewayFields({ draft, setDraft }: { draft: Draft; setDraft: SetDraft }) {
  const g = draft.gateway;
  const [models, setModels] = useState<string[]>([]);
  const [test, setTest] = useState<TestState>({ kind: "idle" });
  const [showAdvanced, setShowAdvanced] = useState(false);
  const set = (patch: Partial<Draft["gateway"]>) => setDraft((d) => ({ ...d, gateway: { ...d.gateway, ...patch } }));

  useEffect(() => {
    if (!g.api_key) return;
    const t = window.setTimeout(() => {
      api
        .listGatewayModels(g.base_url, g.api_key)
        .then(setModels)
        .catch(() => setModels([]));
    }, 400);
    return () => window.clearTimeout(t);
  }, [g.api_key, g.base_url]);

  const runTest = async () => {
    setTest({ kind: "busy" });
    try {
      const msg = await api.testGateway(g.base_url, g.api_key, g.model);
      setTest({ kind: "ok", text: msg });
    } catch (e) {
      setTest({ kind: "err", text: errorText(e) });
    }
  };

  const options = Array.from(new Set([...GATEWAY_SUGGESTED, ...models]));

  return (
    <>
      <Row
        stack
        title="AI Gateway API key"
        desc={
          <>
            Create one in your Vercel dashboard under <b>AI Gateway → API Keys</b>. Usage is billed to your Vercel account.
          </>
        }
      >
        <SecretInput value={g.api_key} placeholder="vck_…" onChange={(api_key) => set({ api_key })} />
      </Row>
      <Row stack title="Model" desc="DeepSeek V4.1 Flash is fast and sees the screen well.">
        <input className="input" list="gateway-models" value={g.model} spellCheck={false} onChange={(e) => set({ model: e.target.value.trim() })} />
        <datalist id="gateway-models">
          {options.map((m) => (
            <option key={m} value={m} />
          ))}
        </datalist>
      </Row>
      <div className="inline-actions">
        <Button icon="bolt" busy={test.kind === "busy"} disabled={!g.api_key || !g.model} onClick={runTest}>
          Test connection
        </Button>
        <button className="text-btn" onClick={() => setShowAdvanced((s) => !s)}>
          <Icon name={showAdvanced ? "chevronDown" : "chevronRight"} size={14} /> Advanced
        </button>
      </div>
      <TestResult state={test} />
      {showAdvanced && (
        <>
          <Row stack title="Base URL" desc="Any OpenAI-compatible endpoint works here.">
            <input className="input" value={g.base_url} spellCheck={false} onChange={(e) => set({ base_url: e.target.value.trim() })} />
          </Row>
          <Row title="Reasoning effort" desc="Higher can be smarter but slower. Not every model supports it.">
            <select className="select" value={g.reasoning_effort} onChange={(e) => set({ reasoning_effort: e.target.value })}>
              {EFFORTS.map((o) => (
                <option key={o.value} value={o.value}>
                  {o.label}
                </option>
              ))}
            </select>
          </Row>
        </>
      )}
    </>
  );
}

function ChatgptFields({ draft, setDraft }: { draft: Draft; setDraft: SetDraft }) {
  const c = draft.chatgpt;
  const [busy, setBusy] = useState(false);
  const [err, setErr] = useState<string | null>(null);
  const [models, setModels] = useState<string[]>([]);
  const set = (patch: Partial<Draft["chatgpt"]>) => setDraft((d) => ({ ...d, chatgpt: { ...d.chatgpt, ...patch } }));
  const signedIn = !!c.auth?.refresh;

  useEffect(() => {
    if (!signedIn) return;
    api
      .listChatgptModels()
      .then(setModels)
      .catch(() => setModels([]));
  }, [signedIn]);

  const signIn = async () => {
    setBusy(true);
    setErr(null);
    try {
      const saved = await api.chatgptSignIn();
      setDraft((d) => ({ ...d, chatgpt: { ...d.chatgpt, auth: saved.chatgpt.auth } }));
    } catch (e) {
      const msg = errorText(e);
      if (!/cancel/i.test(msg)) setErr(msg);
    } finally {
      setBusy(false);
    }
  };

  const signOut = async () => {
    try {
      const saved = await api.chatgptSignOut();
      setDraft((d) => ({ ...d, chatgpt: { ...d.chatgpt, auth: saved.chatgpt.auth } }));
    } catch (e) {
      setErr(errorText(e));
    }
  };

  const options = Array.from(new Set([...CHATGPT_SUGGESTED, ...models]));

  return (
    <>
      <Row
        title="ChatGPT account"
        desc={signedIn ? `Signed in${c.auth?.email ? ` as ${c.auth.email}` : ""}. Uses your ChatGPT plan's limits.` : "Sign in with your ChatGPT Plus or Pro plan. No API key needed."}
      >
        {signedIn ? (
          <Button icon="logout" variant="ghost" onClick={signOut}>
            Sign out
          </Button>
        ) : busy ? (
          <div className="inline-actions">
            <span className="muted small">Finish in your browser…</span>
            <Button variant="ghost" onClick={() => api.chatgptCancelSignIn()}>
              Cancel
            </Button>
          </div>
        ) : (
          <Button variant="primary" icon="external" onClick={signIn}>
            Sign in with ChatGPT
          </Button>
        )}
      </Row>
      {err && <TestResult state={{ kind: "err", text: err }} />}
      <Row stack title="Model">
        <input className="input" list="chatgpt-models" value={c.model} spellCheck={false} onChange={(e) => set({ model: e.target.value.trim() })} />
        <datalist id="chatgpt-models">
          {options.map((m) => (
            <option key={m} value={m} />
          ))}
        </datalist>
      </Row>
      <Row title="Reasoning effort" desc="Low keeps the agent quick. Raise it for harder tasks.">
        <select className="select" value={c.reasoning_effort} onChange={(e) => set({ reasoning_effort: e.target.value })}>
          {EFFORTS.filter((o) => o.value).map((o) => (
            <option key={o.value} value={o.value}>
              {o.label}
            </option>
          ))}
        </select>
      </Row>
    </>
  );
}

export function VoiceSection({ draft, setDraft, compact }: { draft: Draft; setDraft: SetDraft; compact?: boolean }) {
  const v = draft.voice;
  const [test, setTest] = useState<TestState>({ kind: "idle" });
  const [terms, setTerms] = useState(v.keyterms.join(", "));
  const set = (patch: Partial<Draft["voice"]>) => setDraft((d) => ({ ...d, voice: { ...d.voice, ...patch } }));

  useEffect(() => setTerms(v.keyterms.join(", ")), [v.keyterms]);

  const runTest = async () => {
    setTest({ kind: "busy" });
    try {
      setTest({ kind: "ok", text: await api.testVoice(v.assemblyai_key) });
    } catch (e) {
      setTest({ kind: "err", text: errorText(e) });
    }
  };

  return (
    <div className="section-stack">
      {!compact && (
        <Row title="Voice" desc="When a session is open, the mic listens continuously. Mute it from the bar any time.">
          <Toggle checked={v.enabled} onChange={(enabled) => set({ enabled })} label="Voice" />
        </Row>
      )}
      <Row
        stack
        title="AssemblyAI API key"
        desc={
          <>
            Speech-to-text runs on AssemblyAI's real-time model. Get a key at <b>assemblyai.com/dashboard</b>.
          </>
        }
      >
        <SecretInput value={v.assemblyai_key} placeholder="Paste your key" onChange={(assemblyai_key) => set({ assemblyai_key })} />
      </Row>
      <div className="inline-actions">
        <Button icon="mic" busy={test.kind === "busy"} disabled={!v.assemblyai_key} onClick={runTest}>
          Test key
        </Button>
      </div>
      <TestResult state={test} />
      {!compact && (
        <Row stack title="Words to recognize" desc="Names, apps and jargon you say often. Separate with commas.">
          <textarea
            className="textarea"
            rows={2}
            value={terms}
            placeholder="Figma, Notion, Helion"
            onChange={(e) => setTerms(e.target.value)}
            onBlur={() =>
              set({
                keyterms: terms
                  .split(",")
                  .map((t) => t.trim())
                  .filter(Boolean)
                  .slice(0, 100),
              })
            }
          />
        </Row>
      )}
    </div>
  );
}
