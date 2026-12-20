# Skysurf

Skysurf is an AI agent for Windows that uses your computer the way you do. Tell it what you want by voice or text. It looks at the screen, then moves the mouse, clicks, types and scrolls until the job is done. It never asks for approval.

## Install

Download `Skysurf_<version>_x64-setup.exe` from the [latest release](../../releases/latest) and run it. It installs per-user, so you don't need admin rights. The first launch opens a short setup:

1. **Connect a model.** You can either:
   - paste a **Vercel AI Gateway** key (default model: `deepseek/deepseek-v4.1-flash-1214`), or
   - **sign in with ChatGPT** to use your Plus or Pro plan (default model: `gpt-6.1-terra`).
2. **Turn on voice (optional).** Paste an **AssemblyAI** key for real-time speech recognition.
3. **Done.** Press **Alt+Space** anywhere to start a session.

## Using it

- **Start a session:** press **Alt+Space**. A small status bar appears at the top of the screen and the mic keeps listening until you close the session.
- **Give a command:** just say what you want. The bar shows what Skysurf is doing at each step ("Opening Chrome", "Clicking", "Typing"). You can also type tasks on the Home screen of the app.
- **Mute:** click the mic on the bar. Skysurf hears nothing until you unmute.
- **Stop a task:** press **Esc**, say "stop", or click **Stop**.
- **Add to a running task:** keep talking, for example "actually use Chrome". Skysurf folds it into the current task.
- **End the session:** press **Alt+Space** again, or click ✕ on the bar.

Background speech is mostly ignored. The model decides whether something you said was meant for it, and stray words like "okay" or "hmm" never start a task.

The main window (tray icon → Open) has a task composer, your activity history with every step taken, and settings for the model, voice, shortcut, launch at login, PowerShell access and custom instructions.

## How it works

```
 voice (AssemblyAI streaming) ─┐
                               ├─> engine ──> screenshot + UI Automation element list ──> model
 bar / app text ───────────────┘      ^                                                   │
                                      └──── real mouse & keyboard (enigo) <── tool calls ──┘
```

- **Every step starts with a fresh screenshot** of the monitor you're working on. The model gets it alongside a list of clickable elements from Windows UI Automation, with their coordinates. It answers with tool calls such as `click`, `type_text`, `press_keys`, `scroll`, `drag`, `open_app`, `open_url`, `run_powershell` and `done`. Skysurf runs them with real input, waits for the screen to settle, and looks again.
- **No router, regex shortcuts or approval gates.** The model decides everything, and the system prompt tells it to act autonomously and use judgment.
- **Providers:**
  - Any OpenAI-compatible Chat Completions endpoint. The default is the Vercel AI Gateway.
  - The ChatGPT Codex Responses backend, through the same OAuth flow the Codex CLI uses.
- **The app** is Tauri 2 with a Rust backend and a React frontend. It has two windows: the main app, and a transparent always-on-top bar. The bar is excluded from screenshots and becomes click-through whenever the agent moves the mouse.

Settings live in `%APPDATA%\com.helionhq.skysurf\settings.json`. Logs are in `%LOCALAPPDATA%\com.helionhq.skysurf\logs\` (Settings → Help → Open logs). Keys and settings from Skysurf 0.1 are imported automatically on first run.

## Development

Requirements: [Bun](https://bun.sh) 1.5+, Rust 1.85+, and the [Tauri prerequisites](https://tauri.app/start/prerequisites/) for your OS.

```bash
bun install
bun run tauri dev      # run the app with hot reload
bun run tauri build    # build the NSIS + MSI installers into src-tauri/target/release/bundle
cd src-tauri && cargo test
```

The agent also runs on Linux/X11, which helps with development. Windows-only pieces, such as UI Automation, the Esc hook and capture exclusion, compile out on other platforms.

Releases are built by `.github/workflows/release.yml` on every push to `main` and on `v*` tags.
