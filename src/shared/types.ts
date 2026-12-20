export type Provider = "gateway" | "chatgpt";

export interface GatewaySettings {
  base_url: string;
  api_key: string;
  model: string;
  reasoning_effort: string;
}

export interface ChatgptAuth {
  access: string;
  refresh: string;
  expires: number;
  account_id: string;
  email: string;
}

export interface ChatgptSettings {
  model: string;
  reasoning_effort: string;
  auth: ChatgptAuth | null;
}

export interface VoiceSettings {
  assemblyai_key: string;
  enabled: boolean;
  keyterms: string[];
}

export interface Settings {
  provider: Provider;
  gateway: GatewaySettings;
  chatgpt: ChatgptSettings;
  voice: VoiceSettings;
  hotkey: string;
  allow_shell: boolean;
  max_steps: number;
  custom_instructions: string;
  launch_at_login: boolean;
  onboarded: boolean;
}

export interface HistoryEntry {
  id: string;
  started_at: number;
  duration_ms: number;
  command: string;
  source: string;
  status: "done" | "error" | "stopped" | "ignored" | string;
  summary: string;
  steps: string[];
  model: string;
}

export interface Bootstrap {
  settings: Settings;
  history: HistoryEntry[];
  session_open: boolean;
  running: boolean;
  muted: boolean;
  voice_state: VoiceState;
  hotkey_error: string | null;
  version: string;
  os: string;
}

export type VoiceState = "off" | "connecting" | "listening" | "muted" | "error" | string;

export type AgentEvent =
  | { type: "started"; run_id: number; command: string; source: string }
  | { type: "thinking"; run_id: number; step: number }
  | { type: "action"; run_id: number; step: number; label: string; icon: string }
  | { type: "note"; run_id: number; text: string }
  | { type: "heard"; run_id: number; text: string }
  | { type: "finished"; run_id: number; status: string; summary: string };

export type VoiceEvent =
  | { type: "state"; state: VoiceState; message?: string | null }
  | { type: "partial"; text: string }
  | { type: "level"; rms: number }
  | { type: "final"; text: string; outcome: string };

export interface SessionEvent {
  open: boolean;
  focus?: boolean;
}

export function isModelReady(s: Settings): boolean {
  if (s.provider === "chatgpt") return !!s.chatgpt.auth?.refresh;
  return s.gateway.api_key.trim().length > 0 && s.gateway.model.trim().length > 0;
}

export function modelLabel(s: Settings): string {
  if (s.provider === "chatgpt") return `${s.chatgpt.model} · ChatGPT`;
  const m = s.gateway.model.split("/").pop() ?? s.gateway.model;
  return `${m} · Vercel AI Gateway`;
}
