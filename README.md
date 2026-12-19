# Skysurf

**Skysurf** is a fast, ultra-lightweight **native Windows desktop AI agent** written in pure Rust. It is inspired by OpenAI's Skydive and FreeFall, and engineered to run smoothly on standard Windows 10/11 laptops (including dual-core CPUs, 8 GB RAM, and Intel/NVIDIA Optimus hybrid GPUs).

No Electron. No Python backend. No bundled Chromium. One self-contained native `skysurf.exe`.

---

## Highlights

- **Ultra-low idle footprint**: Sits quietly in the Windows system tray at **0.0% idle CPU**. No open WebSockets, no active mic capture, no background screen polling, no system-wide keyboard hook when idle, and overlay buffers are freed whenever hidden.
- **3-Tier Hybrid Brain**:
  1. **Tier 0: Instant Local Fast Path (< 5 ms, $0)**: Unambiguous OS commands (volume, mute, media play/pause/skip, window maximize/minimize/snap/close/switch, copy/paste/undo/redo, scroll, open apps, open URLs, Google/YouTube searches, clear annotations) run natively via Win32 with zero network calls.
  2. **Tier 1: SubQ Snap 1.3 Decision Model (`https://api.subq.ai/v1/systemone`, 0 output tokens)**: Calibrated intent triage (`fast_local_command` / `guide_annotate` / `desktop_agent` / `quick_answer`), screenshot/UIA necessity gating, and multimodal pre-action safety checks (`store: false`).
  3. **Tier 2: DeepSeek V4.1 Flash 1214 via Vercel AI Gateway ($5 Token Pass)**: `https://ai-gateway.vercel.sh/v1` with `deepseek/deepseek-v4.1-flash-1214` (vision + parallel tool calling + 1M context, plus instant switching to `deepseek/deepseek-v4.1-flash-1214-fast`, Experiential Labs, OpenAI, OpenRouter, DeepSeek Direct, Local Ollama, or any OpenAI-compatible gateway in the Skysurf App UI).
- **Real-time Voice & Custom Dictionary via AssemblyAI Streaming v3 (`wss://streaming.assemblyai.com/v3/ws`)**: Native WASAPI mic capture resampled to 16 kHz mono PCM16, live transcripts, `SpeechStarted` barge-in, **custom dictionary keyterms (`keyterms_prompt`, up to 100 terms)** editable live in the App UI, and clean `Terminate` on close.
- **Minimal Frosted-Glass Composer Bar**: One unified, shadow-free monochrome dark-glass pill (`46px` tall, 60 FPS shimmer & hardware DWM slide/fade transitions, `WDA_EXCLUDEFROMCAPTURE`):
  - **Shimmering live status** right inside the placeholder slot (`Listening...`, `Clicking "Settings"...`, `Typing "dark mode"...`).
  - **Click anywhere on the bar to type** (placeholder clears immediately for your text + pure-white `↑` Send button).
  - **Continuous session**: Stays open after finishing tasks until you explicitly click `×` or press the hotkey again.
  - **Predictable right-side controls**: One-click **Mic / Mute** toggle + **`■` Interrupt/Stop** while working, switching cleanly to **`×` Close** when idle.
- **On-Screen Drawing & Written Explanations**: Whenever explaining code, settings, charts, or walking through steps, Skysurf draws translucent boxes, circles, arrows, spotlights, and multi-line floating text callouts directly over your screen (plus a visible animated platinum cursor with action tags while driving).
- **Built-in Skysurf App UI & Remote Multi-Device Foundation**:
  - Open from the tray (**Open Skysurf App** or double-click tray icon, or `skysurf.exe --open-app`). Costs **0 MB RAM when closed**.
  - Manage API keys (masked on read), switch/add multiple LLM and Decision model providers, manage AssemblyAI custom dictionary terms, test live connections, and pair future mobile apps or second computers with single-use 6-digit pairing codes and SHA-256-hashed Bearer tokens.

---

## Quick Start (Windows 10 / 11 x64)

1. Download `skysurf-windows-x64.exe` from [GitHub Releases](https://github.com/helionhq/SkySurf/releases) (or build locally) and run it. It starts quietly in your Windows system tray (two-line wave icon).
2. Right-click the tray icon -> **Open Skysurf App** (or double-click the tray icon):
   - **Models & API Keys**: Paste your Vercel AI Gateway key (`AI_GATEWAY_API_KEY`, works automatically with the **$5 Token Pass**) and optional SubQ API key (`SUBQ_API_KEY`), or add other LLM/decision providers.
   - **Voice & Dictionary**: Paste your AssemblyAI key (`ASSEMBLYAI_API_KEY`) and add custom dictionary terms (`keyterms_prompt`).
   - Click **Save Changes** and **Test Connections**.
3. Press **`Alt+Space`** to open Skysurf, speak or click to type as many commands as you want, click **`■`** to interrupt an active task, and click **`×`** or press **`Alt+Space`** again to close back to the tray.

> **Portable mode**: Place a `skysurf.toml` (copied from [config.example.toml](config.example.toml)) next to `skysurf.exe` to store config alongside the binary.

---

## Default Hotkeys & Controls

| Control | Action |
|---|---|
| `Alt+Space` | Toggle Skysurf bar & voice session ON / OFF (auto-falls back to `Alt+Shift+Space` if another app owns `Alt+Space`) |
| `Ctrl+Alt+Space` | Open/close floating bar directly in typing mode |
| Click bar text area | Start typing immediately (shimmering status steps aside) |
| Mic button on bar | Mute/unmute mic (or start voice listening if idle) |
| `■` button (while working) | Interrupt/stop only the running task and return to idle (`×` appears) |
| `×` button (when idle) | End voice session and hide bar back to 0% tray idle |
| `Esc` x 2 (within 400ms) | Emergency interrupt (press again when idle to close bar) |
| Move physical mouse rapidly | Automatically pauses Drive mode |

---

## Remote / Mobile Companion API

Enable **Run Control Server on Startup** in **Skysurf App -> Devices & Remote**, then click **Generate Pairing Code**. For security, the embedded HTTP control server binds strictly to loopback (`127.0.0.1`) so pairing credentials, bearer tokens, and desktop control traffic are never transmitted over plain HTTP on a LAN. To reach it from a mobile app or second computer, expose the local port through an encrypted tunnel (Tailscale, SSH port forwarding, or a local TLS reverse proxy):

- `GET /api/v1/health`: Unauthenticated device name & version probe.
- `POST /api/v1/pair/exchange`: Exchanges a single-use 6-digit code (5-minute TTL, brute-force protected) for a 256-bit Bearer token (stored only as SHA-256 hash on the desktop).
- `GET /api/v1/status`: Live mode, HUD phase, active providers, and recent activity (requires Bearer token).
- `POST /api/v1/commands`: Dispatch a command to this desktop (`{"command":"...","mode":"drive"}`) with per-command mode isolation.
- `POST /api/v1/stop`: Remote emergency interrupt (reports `cancellation_requested`, `stopped`, and `in_flight`).
- `GET /api/v1/events`: Server-Sent Events (SSE) live HUD stream (closes immediately if the paired device is revoked).

Paired remote tokens can only query status, stream events, send commands, and trigger stop. They cannot read or modify desktop API keys or pairing settings.

---

## CI / CD & Building From Source

- **CI (`.github/workflows/ci.yml`)**: Runs `cargo fmt --check`, strict `cargo clippy -D warnings`, and `cargo test --workspace` on both Ubuntu Linux and native Windows x64 MSVC on every PR, plus uploads a preview `skysurf.exe` artifact.
- **CD (`.github/workflows/release.yml`)**: Automatically builds native Windows x64 MSVC `skysurf.exe` whenever a Pull Request merges into `main` (or on `v*` tags / manual dispatch) and publishes a GitHub Release with `skysurf-windows-x64.exe`, `skysurf-windows-x64-portable.zip`, and `SHA256SUMS.txt`.

### Build Locally on Windows (MSVC)
```powershell
.\scripts\build-windows.ps1
# Output: target\release\skysurf.exe
```

### Cross-Compile from Linux (MinGW-w64)
```bash
./scripts/cross-build-windows.sh
# Output: target/x86_64-pc-windows-gnu/release/skysurf.exe
```
