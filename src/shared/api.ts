import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type { AgentEvent, Bootstrap, SessionEvent, Settings, VoiceEvent } from "./types";

export const api = {
  bootstrap: () => invoke<Bootstrap>("get_bootstrap"),
  saveSettings: (settings: Settings) => invoke<Settings>("save_settings", { settings }),
  run: (text: string, source: "app" | "bar") => invoke<string>("run_command", { text, source }),
  stop: () => invoke<boolean>("stop_task"),
  openSession: () => invoke<void>("open_session_cmd"),
  closeSession: () => invoke<void>("close_session_cmd"),
  setMuted: (muted: boolean) => invoke<void>("set_muted", { muted }),
  openMain: (section?: string) => invoke<void>("open_main_window", { section: section ?? null }),
  clearHistory: () => invoke<void>("clear_history"),
  listGatewayModels: (baseUrl: string, apiKey: string) =>
    invoke<string[]>("list_gateway_models", { baseUrl, apiKey }),
  testGateway: (baseUrl: string, apiKey: string, model: string) =>
    invoke<string>("test_gateway", { baseUrl, apiKey, model }),
  testVoice: (apiKey: string) => invoke<string>("test_voice", { apiKey }),
  listChatgptModels: () => invoke<string[]>("list_chatgpt_models"),
  chatgptSignIn: () => invoke<Settings>("chatgpt_sign_in"),
  chatgptCancelSignIn: () => invoke<void>("chatgpt_cancel_sign_in"),
  chatgptSignOut: () => invoke<Settings>("chatgpt_sign_out"),
  openLogs: () => invoke<void>("open_logs"),
  quit: () => invoke<void>("quit_app"),
};

type Handlers = {
  agent?: (e: AgentEvent) => void;
  voice?: (e: VoiceEvent) => void;
  session?: (e: SessionEvent) => void;
  settings?: (s: Settings) => void;
  history?: () => void;
  navigate?: (section: string) => void;
};

/** Subscribe to backend events. Returns a cleanup function that is safe to call before the subscriptions resolve. */
export function subscribe(h: Handlers): () => void {
  const pending: Promise<UnlistenFn>[] = [];
  if (h.agent) pending.push(listen<AgentEvent>("agent", (e) => h.agent!(e.payload)));
  if (h.voice) pending.push(listen<VoiceEvent>("voice", (e) => h.voice!(e.payload)));
  if (h.session) pending.push(listen<SessionEvent>("session", (e) => h.session!(e.payload)));
  if (h.settings) pending.push(listen<Settings>("settings", (e) => h.settings!(e.payload)));
  if (h.history) pending.push(listen("history", () => h.history!()));
  if (h.navigate) pending.push(listen<string>("navigate", (e) => h.navigate!(e.payload)));
  return () => {
    pending.forEach((p) => p.then((un) => un()).catch(() => {}));
  };
}

export function errorText(e: unknown): string {
  if (typeof e === "string") return e;
  if (e instanceof Error) return e.message;
  try {
    return JSON.stringify(e);
  } catch {
    return String(e);
  }
}
