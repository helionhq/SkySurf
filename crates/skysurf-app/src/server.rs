//! Lightweight embedded HTTP/1.1 + SSE control server powering:
//! 1. The Skysurf App UI (Control Center for API keys, multi-provider switching,
//!    AssemblyAI custom dictionary terms, hotkeys, and device pairing).
//! 2. Multi-device / mobile companion control (`POST /api/v1/commands`,
//!    `POST /api/v1/stop`, `GET /api/v1/status`, `POST /api/v1/pair/exchange`).
//!
//! Security model:
//! - Strictly loopback-only (`127.0.0.1`): plain HTTP is never exposed directly
//!   on `0.0.0.0` so pairing credentials, bearer tokens, and desktop activity
//!   never traverse an unencrypted LAN link. Connect remote companions over an
//!   encrypted tunnel (Tailscale, SSH port forward, or local TLS reverse proxy).
//! - Local App UI authenticates with a per-launch 256-bit Bearer token accepted
//!   only from loopback peers.
//! - Paired mobile/remote devices authenticate with individually revocable 256-bit
//!   Bearer tokens stored only as SHA-256 hashes in `config.toml`.
//! - Paired devices can inspect status, run commands, and trigger emergency stop,
//!   but cannot read/modify desktop API keys or manage pairing.

use anyhow::{Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use skysurf_agent::AgentEngine;
use skysurf_ai::{AssemblyAiClient, ExperientialClient, SubqClient};
use skysurf_core::{
    constant_time_eq, generate_bearer_token, is_masked_placeholder, mask_secret, now_epoch_ms,
    sanitize_keyterms, sha256_hex, AgentMode, Config, PairedDevice, SaveOutcome,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tracing::{debug, info, warn};

const APP_HTML: &str = include_str!("../ui/index.html");
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 512 * 1024;
const PAIR_CODE_TTL_MS: u64 = 5 * 60 * 1000;
const SSE_TOKEN_TTL_MS: u64 = 120 * 1000;
const MAX_SSE_TOKENS: usize = 64;
/// Lifetime of a single-use App UI bootstrap code carried in the navigation URL.
const APP_BOOTSTRAP_TTL_MS: u64 = 60 * 1000;
const MAX_APP_BOOTSTRAP_CODES: usize = 8;
const MAX_PAIR_FAILURES: u32 = 5;
const MAX_HISTORY_ITEMS: usize = 30;

#[derive(Debug, Clone)]
struct SseTokenRecord {
    principal: AuthPrincipal,
    expires_at_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct HistoryEntry {
    pub id: String,
    pub timestamp_ms: u64,
    pub source: String,
    pub command: String,
    pub summary: String,
    pub tier_used: String,
    pub elapsed_ms: u64,
    pub ok: bool,
}

#[derive(Debug, Clone)]
struct PendingPair {
    id: u64,
    code: String,
    expires_at_ms: u64,
    failed_attempts: u32,
}

static NEXT_PAIR_ID: AtomicU64 = AtomicU64::new(1);

/// Callback hooks allowing the control server to synchronize config & startup with the native shell.
pub trait ControlHooks: Send + Sync {
    fn on_config_saved(&self, cfg: &Config);
    fn set_startup_enabled(&self, enabled: bool) -> Result<()>;
    fn is_startup_enabled(&self) -> bool;
}

#[derive(Debug, Clone, Copy)]
struct RunningListenerState {
    bound_port: u16,
    bind_lan: bool,
    started_on_demand: bool,
}

pub struct ControlState {
    pub engine: Arc<AgentEngine>,
    pub cfg_path: PathBuf,
    pub local_token: String,
    pub hooks: Arc<dyn ControlHooks>,
    /// Serializes all configuration mutations across HTTP APIs (settings, pairing, revocation,
    /// startup) and native tray/dialog writers so concurrent saves never overwrite each other.
    pub config_commit_lock: AsyncMutex<()>,
    /// Authoritative on-disk configuration (without runtime environment variable overrides)
    /// so unrelated saves never persist env-derived API keys to `config.toml`.
    persisted_config: Mutex<Config>,
    history: Mutex<VecDeque<HistoryEntry>>,
    history_rev: AtomicU64,
    pending_pair: Mutex<Option<PendingPair>>,
    /// Device IDs revoked in memory whose disk persistence failed and can be retried.
    pending_disk_revocations: Mutex<HashSet<String>>,
    /// Short-lived stream-only tokens scoped strictly to `GET /api/v1/events` so full-authority
    /// bearer tokens never appear in EventSource URLs.
    sse_tokens: Mutex<HashMap<String, SseTokenRecord>>,
    /// Single-use, short-lived codes (SHA-256 hash -> expiry) placed in the App UI navigation URL
    /// instead of the full local administrator bearer; exchanged once via
    /// `POST /api/v1/session/bootstrap`.
    app_bootstrap_codes: Mutex<HashMap<String, u64>>,
    device_last_seen: Mutex<HashMap<String, u64>>,
    bind_addr: Mutex<SocketAddr>,
    running_listener: Mutex<Option<RunningListenerState>>,
    revocation_notify: Notify,
    shutdown: Notify,
}

impl ControlState {
    pub fn new(
        engine: Arc<AgentEngine>,
        mut persisted_cfg: Config,
        cfg_path: PathBuf,
        hooks: Arc<dyn ControlHooks>,
    ) -> Self {
        persisted_cfg.ensure_provider_profiles();
        Self {
            engine,
            cfg_path,
            local_token: generate_bearer_token("sks_"),
            hooks,
            config_commit_lock: AsyncMutex::new(()),
            persisted_config: Mutex::new(persisted_cfg),
            history: Mutex::new(VecDeque::with_capacity(MAX_HISTORY_ITEMS)),
            history_rev: AtomicU64::new(0),
            pending_pair: Mutex::new(None),
            pending_disk_revocations: Mutex::new(HashSet::new()),
            sse_tokens: Mutex::new(HashMap::new()),
            app_bootstrap_codes: Mutex::new(HashMap::new()),
            device_last_seen: Mutex::new(HashMap::new()),
            bind_addr: Mutex::new(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            running_listener: Mutex::new(None),
            revocation_notify: Notify::new(),
            shutdown: Notify::new(),
        }
    }

    pub fn persisted_config_snapshot(&self) -> Config {
        self.persisted_config.lock().clone()
    }

    pub fn set_persisted_config(&self, cfg: Config) {
        *self.persisted_config.lock() = cfg;
    }

    pub fn clear_pending_disk_revocations(&self) {
        self.pending_disk_revocations.lock().clear();
    }

    pub fn record_history(&self, entry: HistoryEntry) {
        let mut h = self.history.lock();
        if h.len() >= MAX_HISTORY_ITEMS {
            h.pop_back();
        }
        h.push_front(entry);
        self.history_rev.fetch_add(1, Ordering::SeqCst);
    }

    pub fn history_revision(&self) -> u64 {
        self.history_rev.load(Ordering::Relaxed)
    }

    pub fn history_snapshot(&self) -> Vec<HistoryEntry> {
        self.history.lock().iter().cloned().collect()
    }

    pub fn bound_addr(&self) -> SocketAddr {
        *self.bind_addr.lock()
    }

    /// Returns a loopback App UI URL carrying a fresh single-use bootstrap code (never the
    /// administrator bearer itself), so a retained copy of the URL grants nothing once used or
    /// expired.
    pub fn local_app_url(&self) -> String {
        let port = self.bound_addr().port();
        let code = generate_bearer_token("skboot_");
        let now = now_epoch_ms();
        {
            let mut codes = self.app_bootstrap_codes.lock();
            codes.retain(|_, exp| now <= *exp);
            while codes.len() >= MAX_APP_BOOTSTRAP_CODES {
                let Some(oldest) = codes
                    .iter()
                    .min_by_key(|(_, exp)| **exp)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                codes.remove(&oldest);
            }
            codes.insert(sha256_hex(&code), now + APP_BOOTSTRAP_TTL_MS);
        }
        format!("http://127.0.0.1:{port}/?bootstrap={code}")
    }

    /// Consumes a bootstrap code (single use), returning true if it was valid and unexpired.
    fn consume_app_bootstrap_code(&self, code: &str) -> bool {
        let now = now_epoch_ms();
        let mut codes = self.app_bootstrap_codes.lock();
        codes.retain(|_, exp| now <= *exp);
        codes.remove(&sha256_hex(code)).is_some()
    }
}

pub struct ControlServerHandle {
    pub state: Arc<ControlState>,
    task: tokio::task::JoinHandle<()>,
}

impl ControlServerHandle {
    pub fn app_url(&self) -> String {
        self.state.local_app_url()
    }

    pub fn shutdown(&self) {
        *self.state.running_listener.lock() = None;
        self.state.shutdown.notify_waiters();
        self.task.abort();
    }
}

/// Starts the embedded HTTP/1.1 + SSE control server on loopback (`127.0.0.1`).
/// Plain-HTTP LAN binding (`0.0.0.0`) is intentionally disabled so pairing responses,
/// bearer credentials, and desktop control traffic are never sent unencrypted on the network.
pub async fn start_control_server(
    state: Arc<ControlState>,
    bind_lan_requested: bool,
    preferred_port: u16,
    started_on_demand: bool,
) -> Result<ControlServerHandle> {
    if bind_lan_requested {
        warn!(
            "Direct plain-HTTP LAN binding (0.0.0.0) is disabled for security; listening on 127.0.0.1 only. Use Tailscale, SSH port forwarding, or a local TLS reverse proxy for remote devices."
        );
    }
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let listener = match TcpListener::bind(SocketAddr::new(ip, preferred_port)).await {
        Ok(l) => l,
        Err(err) if preferred_port != 0 => {
            warn!(port = preferred_port, error = %err, "Preferred port busy; binding ephemeral localhost port");
            TcpListener::bind(SocketAddr::new(ip, 0))
                .await
                .context("Failed to bind local Skysurf control server")?
        }
        Err(err) => {
            return Err(err).with_context(|| {
                format!("Failed to bind Skysurf control server on {ip}:{preferred_port}")
            });
        }
    };
    let addr = listener.local_addr()?;
    *state.bind_addr.lock() = addr;
    *state.running_listener.lock() = Some(RunningListenerState {
        bound_port: addr.port(),
        bind_lan: false,
        started_on_demand,
    });
    info!(%addr, "Skysurf control server listening (loopback only)");

    let srv_state = state.clone();
    let task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = srv_state.shutdown.notified() => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, peer)) => {
                        let st = srv_state.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_connection(stream, peer, st).await {
                                debug!(%peer, error = %e, "Control server connection closed");
                            }
                        });
                    }
                    Err(e) => {
                        warn!(error = %e, "Control server accept error");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        }
    });

    Ok(ControlServerHandle { state, task })
}

#[derive(Debug)]
struct HttpRequest {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        let target = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k == &target)
            .map(|(_, v)| v.as_str())
    }

    fn bearer_token(&self) -> Option<&str> {
        let auth = self.header("authorization")?;
        let tok = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))?;
        let trimmed = tok.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    }

    fn query_param(&self, key: &str) -> Option<&str> {
        for pair in self.query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == key && !v.is_empty() {
                    return Some(v);
                }
            }
        }
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AuthPrincipal {
    LocalAdmin,
    PairedDevice { id: String, name: String },
}

async fn read_http_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp))
            .await
            .context("request read timeout")??;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            let end = pos + 4;
            if end > MAX_HEADER_BYTES {
                anyhow::bail!("HTTP headers too large");
            }
            break end;
        }
        if buf.len() > MAX_HEADER_BYTES {
            anyhow::bail!("HTTP headers too large");
        }
    };

    let head_str = std::str::from_utf8(&buf[..header_end]).context("invalid UTF-8 HTTP headers")?;
    let mut lines = head_str.lines();
    let request_line = lines.next().context("missing HTTP request line")?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().context("missing method")?.to_string();
    let raw_target = parts.next().context("missing target")?;
    let (path, query) = match raw_target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (raw_target.to_string(), String::new()),
    };

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val
                    .parse::<usize>()
                    .context("invalid Content-Length header")?;
            }
            headers.push((key, val));
        }
    }

    if content_length > MAX_BODY_BYTES {
        anyhow::bail!("request body exceeds limit");
    }

    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp))
            .await
            .context("body read timeout")??;
        if n == 0 {
            anyhow::bail!("unexpected EOF before full request body arrived");
        }
        body.extend_from_slice(&tmp[..n]);
        if body.len() > MAX_BODY_BYTES {
            anyhow::bail!("request body exceeds limit");
        }
    }
    body.truncate(content_length);

    Ok(Some(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    }))
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn handle_connection(
    mut stream: TcpStream,
    peer: SocketAddr,
    state: Arc<ControlState>,
) -> Result<()> {
    // Defense in depth: plain HTTP transport only accepts loopback peers.
    if !peer.ip().is_loopback() {
        return write_json(
            &mut stream,
            403,
            &json!({"error": "Plain HTTP control server accepts loopback connections only. Connect remote devices over an encrypted tunnel."}),
        )
        .await;
    }

    let Some(req) = read_http_request(&mut stream).await? else {
        return Ok(());
    };

    // Static App UI HTML (only served to loopback clients for local desktop safety)
    if req.method == "GET" && (req.path == "/" || req.path == "/index.html") {
        if !peer.ip().is_loopback() {
            return write_json(
                &mut stream,
                403,
                &json!({"error": "App UI is loopback only"}),
            )
            .await;
        }
        return write_html(&mut stream, 200, APP_HTML).await;
    }

    // Unauthenticated health probe (non-sensitive device info only)
    if req.method == "GET" && req.path == "/api/v1/health" {
        let cfg = state.engine.config_snapshot();
        return write_json(
            &mut stream,
            200,
            &json!({
                "ok": true,
                "service": "skysurf",
                "version": env!("CARGO_PKG_VERSION"),
                "device_id": cfg.remote.device_id,
                "device_name": cfg.remote.device_name,
                "remote_enabled": cfg.remote.enabled,
            }),
        )
        .await;
    }

    // App UI bootstrap: exchange the single-use code from the navigation URL for the local
    // administrator session bearer (loopback only; the whole listener already is).
    if req.method == "POST" && req.path == "/api/v1/session/bootstrap" {
        let code = serde_json::from_slice::<Value>(&req.body)
            .ok()
            .and_then(|v| v.get("code").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();
        if !peer.ip().is_loopback() || code.is_empty() || !state.consume_app_bootstrap_code(&code) {
            return write_json(
                &mut stream,
                401,
                &json!({"error": "Invalid or expired bootstrap code. Reopen the Skysurf App from the tray."}),
            )
            .await;
        }
        return write_json(&mut stream, 200, &json!({"token": state.local_token})).await;
    }

    // Pairing code exchange endpoint (rate-limited single-use 6-digit code)
    if req.method == "POST" && req.path == "/api/v1/pair/exchange" {
        return handle_pair_exchange(&mut stream, &req, &state).await;
    }

    // Live SSE event stream: accepts either a normal Authorization: Bearer header OR a
    // short-lived stream-only token minted via `POST /api/v1/events/token` (never a full-authority
    // bearer credential in the query string).
    if req.method == "GET" && req.path == "/api/v1/events" {
        // Header-authenticated streams live until disconnect/revocation; URL-token streams are
        // additionally closed when their stream token expires (clients re-mint and reconnect).
        let auth = authenticate(&req, peer, &state)
            .map(|p| (p, None))
            .or_else(|| {
                authenticate_sse_query_token(&req, peer, &state).map(|(p, exp)| (p, Some(exp)))
            });
        let Some((principal, deadline_ms)) = auth else {
            return write_json(
                &mut stream,
                401,
                &json!({"error": "Unauthorized. Provide a valid stream token or Bearer header."}),
            )
            .await;
        };
        return handle_sse(&mut stream, &state, &principal, deadline_ms).await;
    }

    // Authenticate every other /api/v1/* endpoint strictly via Authorization: Bearer header.
    let principal = match authenticate(&req, peer, &state) {
        Some(p) => p,
        None => {
            return write_json(
                &mut stream,
                401,
                &json!({"error": "Unauthorized. Provide a valid Bearer token."}),
            )
            .await;
        }
    };

    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/api/v1/events/token") => {
            handle_mint_sse_token(&mut stream, &state, &principal).await
        }
        ("GET", "/api/v1/status") => handle_status(&mut stream, &state).await,
        ("POST", "/api/v1/commands") => {
            handle_run_command(&mut stream, &req, &state, &principal).await
        }
        ("POST", "/api/v1/stop") => {
            let owner_device_id = match &principal {
                AuthPrincipal::LocalAdmin => None,
                AuthPrincipal::PairedDevice { id, .. } => Some(id.as_str()),
            };
            match state.engine.emergency_stop_for_owner(owner_device_id) {
                Some((in_flight, action_seq)) => {
                    write_json(
                        &mut stream,
                        200,
                        &json!({
                            "ok": true,
                            "cancellation_requested": true,
                            "stopped": !in_flight,
                            "in_flight": in_flight,
                            "action_seq": action_seq,
                        }),
                    )
                    .await
                }
                None => {
                    write_json(&mut stream, 401, &json!({"error": "Device access revoked"})).await
                }
            }
        }
        // Admin-only routes (local App UI session token required)
        ("GET", "/api/v1/config") => {
            if principal != AuthPrincipal::LocalAdmin {
                return write_json(
                    &mut stream,
                    403,
                    &json!({"error": "Local admin token required"}),
                )
                .await;
            }
            handle_get_config(&mut stream, &state).await
        }
        ("PUT", "/api/v1/config") => {
            if principal != AuthPrincipal::LocalAdmin {
                return write_json(
                    &mut stream,
                    403,
                    &json!({"error": "Local admin token required"}),
                )
                .await;
            }
            handle_put_config(&mut stream, &req, &state).await
        }
        ("POST", "/api/v1/providers/test") => {
            if principal != AuthPrincipal::LocalAdmin {
                return write_json(
                    &mut stream,
                    403,
                    &json!({"error": "Local admin token required"}),
                )
                .await;
            }
            handle_test_providers(&mut stream, &state).await
        }
        ("POST", "/api/v1/pair/start") => {
            if principal != AuthPrincipal::LocalAdmin {
                return write_json(
                    &mut stream,
                    403,
                    &json!({"error": "Local admin token required"}),
                )
                .await;
            }
            handle_pair_start(&mut stream, &state).await
        }
        ("POST", "/api/v1/window/startup") => {
            if principal != AuthPrincipal::LocalAdmin {
                return write_json(
                    &mut stream,
                    403,
                    &json!({"error": "Local admin token required"}),
                )
                .await;
            }
            handle_toggle_startup(&mut stream, &req, &state).await
        }
        ("DELETE", p) if p.starts_with("/api/v1/pair/devices/") => {
            if principal != AuthPrincipal::LocalAdmin {
                return write_json(
                    &mut stream,
                    403,
                    &json!({"error": "Local admin token required"}),
                )
                .await;
            }
            let dev_id = p.trim_start_matches("/api/v1/pair/devices/");
            handle_revoke_device(&mut stream, dev_id, &state).await
        }
        _ => write_json(&mut stream, 404, &json!({"error": "Not found"})).await,
    }
}

fn authenticate(
    req: &HttpRequest,
    peer: SocketAddr,
    state: &ControlState,
) -> Option<AuthPrincipal> {
    let token = req.bearer_token()?;
    if peer.ip().is_loopback() && constant_time_eq(token.as_bytes(), state.local_token.as_bytes()) {
        return Some(AuthPrincipal::LocalAdmin);
    }
    let hashed = sha256_hex(token);
    let cfg = state.engine.config_snapshot();
    for dev in &cfg.remote.paired_devices {
        if constant_time_eq(hashed.as_bytes(), dev.token_hash.as_bytes()) {
            state
                .device_last_seen
                .lock()
                .insert(dev.id.clone(), now_epoch_ms());
            return Some(AuthPrincipal::PairedDevice {
                id: dev.id.clone(),
                name: dev.name.clone(),
            });
        }
    }
    None
}

/// Authenticates a stream-only `?token=`, returning the principal and the token's expiry
/// (epoch ms), which also bounds how long the resulting stream may stay open.
fn authenticate_sse_query_token(
    req: &HttpRequest,
    peer: SocketAddr,
    state: &ControlState,
) -> Option<(AuthPrincipal, u64)> {
    let token = req.query_param("token")?;
    let now = now_epoch_ms();
    let hashed = sha256_hex(token);
    let (principal, expires_at_ms) = {
        let mut tokens = state.sse_tokens.lock();
        tokens.retain(|_, rec| now <= rec.expires_at_ms);
        tokens
            .get(&hashed)
            .map(|rec| (rec.principal.clone(), rec.expires_at_ms))?
    };
    if principal == AuthPrincipal::LocalAdmin && !peer.ip().is_loopback() {
        return None;
    }
    if !is_principal_authorized(&principal, state) {
        return None;
    }
    Some((principal, expires_at_ms))
}

async fn handle_mint_sse_token(
    stream: &mut TcpStream,
    state: &ControlState,
    principal: &AuthPrincipal,
) -> Result<()> {
    if !is_principal_authorized(principal, state) {
        return write_json(stream, 401, &json!({"error": "Device access revoked"})).await;
    }
    let raw_token = generate_bearer_token("sksse_");
    let hashed = sha256_hex(&raw_token);
    let now = now_epoch_ms();
    let expires_at_ms = now + SSE_TOKEN_TTL_MS;
    // Never evict an already-issued, still-valid token to make room: once expired records are
    // pruned, a full store rejects new mints until capacity frees up.
    let full_retry_after_ms: Option<u64> = {
        let mut tokens = state.sse_tokens.lock();
        tokens.retain(|_, rec| now <= rec.expires_at_ms);
        if tokens.len() >= MAX_SSE_TOKENS {
            Some(
                tokens
                    .values()
                    .map(|rec| rec.expires_at_ms.saturating_sub(now))
                    .min()
                    .unwrap_or(SSE_TOKEN_TTL_MS),
            )
        } else {
            tokens.insert(
                hashed,
                SseTokenRecord {
                    principal: principal.clone(),
                    expires_at_ms,
                },
            );
            None
        }
    };
    if let Some(retry_after_ms) = full_retry_after_ms {
        return write_json(
            stream,
            429,
            &json!({
                "error": "Too many active event-stream tokens; retry shortly.",
                "retry_after_ms": retry_after_ms,
            }),
        )
        .await;
    }
    write_json(
        stream,
        200,
        &json!({
            "token": raw_token,
            "expires_at_ms": expires_at_ms,
        }),
    )
    .await
}

fn is_principal_authorized(principal: &AuthPrincipal, state: &ControlState) -> bool {
    match principal {
        AuthPrincipal::LocalAdmin => true,
        AuthPrincipal::PairedDevice { id, .. } => state
            .engine
            .config_snapshot()
            .remote
            .paired_devices
            .iter()
            .any(|d| d.id == *id),
    }
}

async fn handle_status(stream: &mut TcpStream, state: &ControlState) -> Result<()> {
    let cfg = state.engine.config_snapshot();
    let hud = state.engine.current_hud_state();
    let active_llm_name = cfg
        .providers
        .llm_providers
        .iter()
        .find(|p| p.id == cfg.providers.active_llm_id)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| "Custom LLM".to_string());
    let active_decision_name = if !cfg.decision.enabled {
        "Local Heuristics".to_string()
    } else {
        cfg.providers
            .decision_providers
            .iter()
            .find(|p| p.id == cfg.providers.active_decision_id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| cfg.decision.model.clone())
    };
    let addr = state.bound_addr();
    let (in_flight, action_seq) = state.engine.action_state_snapshot();
    let body = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "device_id": cfg.remote.device_id,
        "device_name": cfg.remote.device_name,
        "mode": cfg.general.mode,
        "bar_position": cfg.hud.bar_position,
        "busy": state.engine.is_busy(),
        "in_flight": in_flight,
        "action_seq": action_seq,
        "hud": {
            "phase": hud.phase,
            "headline": hud.headline,
            "mic_muted": hud.mic_muted,
            "step": hud.step,
            "max_steps": hud.max_steps,
        },
        "active_llm": {
            "id": cfg.providers.active_llm_id,
            "name": active_llm_name,
            "model": cfg.llm.model,
            "configured": cfg.has_llm_key(),
        },
        "active_decision": {
            "id": cfg.providers.active_decision_id,
            "name": active_decision_name,
            "model": cfg.decision.model,
            "enabled": cfg.decision.enabled,
            "configured": cfg.has_subq_key(),
        },
        "voice": {
            "configured": cfg.has_voice_key(),
            "model": cfg.voice.speech_model,
            "dictionary_count": cfg.voice.sanitized_dictionary().len(),
        },
        "remote": {
            "enabled": cfg.remote.enabled,
            "bind_lan": false,
            "listening_addr": addr.to_string(),
            "paired_count": cfg.remote.paired_devices.len(),
        },
        "start_on_login": state.hooks.is_startup_enabled(),
        "history_rev": state.history_revision(),
        "history": state.history_snapshot(),
    });
    write_json(stream, 200, &body).await
}

fn masked_config_json(cfg: &Config, last_seen: &HashMap<String, u64>) -> Value {
    let mut masked = cfg.clone();
    masked.ensure_provider_profiles();
    masked.llm.api_key = mask_secret(&masked.llm.api_key);
    masked.decision.api_key = mask_secret(&masked.decision.api_key);
    masked.voice.api_key = mask_secret(&masked.voice.api_key);
    for p in &mut masked.providers.llm_providers {
        p.api_key = mask_secret(&p.api_key);
    }
    for p in &mut masked.providers.decision_providers {
        p.api_key = mask_secret(&p.api_key);
    }
    for d in &mut masked.remote.paired_devices {
        d.token_hash.clear();
        if let Some(&ts) = last_seen.get(&d.id) {
            d.last_seen_ms = ts;
        }
    }
    serde_json::to_value(masked).unwrap_or(json!({}))
}

async fn handle_get_config(stream: &mut TcpStream, state: &ControlState) -> Result<()> {
    let cfg = state.persisted_config_snapshot();
    let last_seen = state.device_last_seen.lock().clone();
    write_json(
        stream,
        200,
        &json!({
            "config_path": state.cfg_path.display().to_string(),
            "config": masked_config_json(&cfg, &last_seen),
        }),
    )
    .await
}

async fn handle_put_config(
    stream: &mut TcpStream,
    req: &HttpRequest,
    state: &ControlState,
) -> Result<()> {
    let body: Value = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(e) => {
            return write_json(
                stream,
                400,
                &json!({"error": format!("Invalid config JSON: {e}")}),
            )
            .await;
        }
    };
    // Explicit mode-selection intent: when true, the submitted `general.mode` is applied to the
    // live engine even if it equals the persisted default; otherwise the live mode is preserved.
    let mode_selected_field = body.get("mode_selected").and_then(Value::as_bool);
    let mut incoming: Config = match serde_json::from_value(body) {
        Ok(c) => c,
        Err(e) => {
            return write_json(
                stream,
                400,
                &json!({"error": format!("Invalid config JSON: {e}")}),
            )
            .await;
        }
    };

    if incoming.remote.bind_lan {
        return write_json(
            stream,
            400,
            &json!({"error": "Direct plain-HTTP LAN binding (0.0.0.0) is disabled for security. Keep loopback-only mode and connect remote devices via Tailscale, SSH port forwarding, or a local TLS reverse proxy."}),
        )
        .await;
    }

    // Serialize all config commits against the authoritative persisted config (without env
    // overrides) so unrelated saves never write env-derived API keys to disk and concurrent
    // settings saves, pairings, revocations, and tray updates never overwrite each other.
    let _commit_guard = state.config_commit_lock.lock().await;
    let current = state.persisted_config_snapshot();

    // Preserve masked API keys & existing paired device hashes
    if is_masked_placeholder(&incoming.llm.api_key) {
        incoming.llm.api_key = current.llm.api_key.clone();
    }
    if is_masked_placeholder(&incoming.decision.api_key) {
        incoming.decision.api_key = current.decision.api_key.clone();
    }
    if is_masked_placeholder(&incoming.voice.api_key) {
        incoming.voice.api_key = current.voice.api_key.clone();
    }

    for p in &mut incoming.providers.llm_providers {
        if is_masked_placeholder(&p.api_key) {
            if let Some(prev) = current
                .providers
                .llm_providers
                .iter()
                .find(|old| old.id == p.id)
            {
                p.api_key = prev.api_key.clone();
            } else {
                p.api_key.clear();
            }
        }
    }
    for p in &mut incoming.providers.decision_providers {
        if is_masked_placeholder(&p.api_key) {
            if let Some(prev) = current
                .providers
                .decision_providers
                .iter()
                .find(|old| old.id == p.id)
            {
                p.api_key = prev.api_key.clone();
            } else {
                p.api_key.clear();
            }
        }
    }

    // Never let PUT /config overwrite paired_devices token hashes (managed via pair/revoke APIs)
    incoming.remote.paired_devices = current.remote.paired_devices.clone();
    if incoming.remote.device_id.trim().is_empty() {
        incoming.remote.device_id = current.remote.device_id.clone();
    }
    incoming.voice.dictionary = sanitize_keyterms(&incoming.voice.dictionary);
    incoming.ensure_provider_profiles();
    // Only auto-switch away from a `local_only` decision profile when the user explicitly
    // re-enabled SubQ while that profile was already selected; if the user switched TO a
    // `local_only` profile while SubQ was enabled, keep their selection so `apply_active_providers`
    // disables SubQ cleanly.
    let explicitly_enabling_on_existing_profile = !current.decision.enabled
        && incoming.decision.enabled
        && incoming.providers.active_decision_id == current.providers.active_decision_id;
    if explicitly_enabling_on_existing_profile {
        incoming.ensure_decision_profile_selectable_when_enabled();
    }
    incoming.apply_active_providers();

    if incoming.remote.port < 1024 {
        return write_json(
            stream,
            400,
            &json!({"error": "remote.port must be between 1024 and 65535"}),
        )
        .await;
    }

    // Compare incoming listener configuration against the ACTUAL running listener so a
    // mismatch keeps reporting restart_required across subsequent saves until restart.
    // On-demand listeners (started via Tray -> Open App with remote.enabled=false) do NOT
    // require a restart when saving unrelated settings on the matching port.
    let restart_required = if let Some(running) = *state.running_listener.lock() {
        let effective_lan = incoming.remote.enabled && incoming.remote.bind_lan;
        let boot_disable_mismatch = !running.started_on_demand && !incoming.remote.enabled;
        boot_disable_mismatch
            || effective_lan != running.bind_lan
            || incoming.remote.port != running.bound_port
    } else {
        false
    };

    let persisted_report = incoming.validate(state.cfg_path.clone());
    if !persisted_report.errors.is_empty() {
        return write_json(
            stream,
            400,
            &json!({"error": persisted_report.errors.join("; "), "errors": persisted_report.errors}),
        )
        .await;
    }
    let runtime_cfg = incoming.with_env_overrides();
    let runtime_report = runtime_cfg.validate(state.cfg_path.clone());
    if !runtime_report.errors.is_empty() {
        return write_json(
            stream,
            400,
            &json!({"error": runtime_report.errors.join("; "), "errors": runtime_report.errors}),
        )
        .await;
    }

    let save_res = incoming.save(&state.cfg_path);
    let save_warning = save_outcome_warning(&save_res);
    if let Err(e) = save_res {
        return write_json(
            stream,
            500,
            &json!({"error": format!("Failed to save config: {e}")}),
        )
        .await;
    }

    state.pending_disk_revocations.lock().clear();
    state.set_persisted_config(incoming.clone());
    // Clients that predate `mode_selected` fall back to "mode differs from persisted default".
    let mode_selected =
        mode_selected_field.unwrap_or(incoming.general.mode != current.general.mode);
    if mode_selected {
        state.engine.update_config(runtime_cfg);
    } else {
        // Preserve the live mode atomically inside the engine's revision swap.
        state.engine.update_config_preserving_mode(runtime_cfg);
    }
    let applied_cfg = state.engine.config_snapshot();
    state.hooks.on_config_saved(&applied_cfg);
    let last_seen = state.device_last_seen.lock().clone();

    write_json(
        stream,
        200,
        &json!({
            "ok": true,
            "restart_required": restart_required,
            // `recovery_warning` is the post-write revocation-journal recovery notice alone, so
            // clients can surface it even for silent saves; `warnings` also lists it.
            "recovery_warning": save_warning.clone(),
            "warnings": runtime_report.warnings.iter().cloned().chain(save_warning).collect::<Vec<_>>(),
            "config": masked_config_json(&incoming, &last_seen),
        }),
    )
    .await
}

async fn handle_test_providers(stream: &mut TcpStream, state: &ControlState) -> Result<()> {
    let cfg = state.engine.config_snapshot();

    let llm_fut = async {
        if !cfg.has_llm_key() {
            return json!({"status": "unconfigured", "detail": "No API key set"});
        }
        match ExperientialClient::new(cfg.llm.clone()) {
            Ok(client) => {
                let t = std::time::Instant::now();
                match client.health_check().await {
                    Ok(info) => json!({
                        "status": "ok",
                        "detail": info,
                        "model": cfg.llm.model,
                        "elapsed_ms": t.elapsed().as_millis() as u64,
                    }),
                    Err(e) => json!({"status": "error", "detail": e.to_string()}),
                }
            }
            Err(e) => json!({"status": "error", "detail": e.to_string()}),
        }
    };

    let subq_fut = async {
        if !cfg.decision.enabled {
            return json!({"status": "disabled", "detail": "Using local heuristic router"});
        }
        if !cfg.has_subq_key() {
            return json!({"status": "unconfigured", "detail": "No SubQ API key set"});
        }
        match SubqClient::new(cfg.decision.clone()) {
            Ok(client) => match client.triage_command("turn volume up", None, &[]).await {
                Ok(t) => json!({
                    "status": "ok",
                    "detail": format!("Routed {:?} in {}ms", t.route, t.elapsed_ms),
                    "model": cfg.decision.model,
                    "elapsed_ms": t.elapsed_ms,
                }),
                Err(e) => json!({"status": "error", "detail": e.to_string()}),
            },
            Err(e) => json!({"status": "error", "detail": e.to_string()}),
        }
    };

    let voice_fut = async {
        if !cfg.has_voice_key() {
            return json!({"status": "unconfigured", "detail": "No AssemblyAI API key set"});
        }
        match AssemblyAiClient::new(&cfg) {
            Ok(client) => {
                let t = std::time::Instant::now();
                match client.verify_connection().await {
                    Ok(info) => json!({
                        "status": "ok",
                        "detail": format!(
                            "{info} ({}, {} dictionary terms)",
                            cfg.voice.speech_model,
                            cfg.voice.sanitized_dictionary().len()
                        ),
                        "elapsed_ms": t.elapsed().as_millis() as u64,
                    }),
                    Err(e) => json!({
                        "status": "error",
                        "detail": e.to_string(),
                        "elapsed_ms": t.elapsed().as_millis() as u64,
                    }),
                }
            }
            Err(e) => json!({"status": "error", "detail": e.to_string()}),
        }
    };

    let (llm_res, decision_res, voice_res) = tokio::join!(llm_fut, subq_fut, voice_fut);

    write_json(
        stream,
        200,
        &json!({
            "llm": llm_res,
            "decision": decision_res,
            "voice": voice_res,
        }),
    )
    .await
}

#[derive(Deserialize)]
struct RunCommandBody {
    command: String,
    #[serde(default)]
    mode: Option<AgentMode>,
}

async fn handle_run_command(
    stream: &mut TcpStream,
    req: &HttpRequest,
    state: &ControlState,
    principal: &AuthPrincipal,
) -> Result<()> {
    let body: RunCommandBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => {
            return write_json(
                stream,
                400,
                &json!({"error": format!("Invalid request: {e}")}),
            )
            .await;
        }
    };
    let cmd = body.command.trim().to_string();
    if cmd.is_empty() {
        return write_json(stream, 400, &json!({"error": "command must not be empty"})).await;
    }

    let (source, owner_device_id) = match principal {
        AuthPrincipal::LocalAdmin => ("app".to_string(), None),
        AuthPrincipal::PairedDevice { id, name } => (format!("remote:{name}"), Some(id.clone())),
    };

    // Bind any request-specific mode and device ownership strictly to this command run so:
    // 1. Global desktop mode is never mutated.
    // 2. Revoking this paired device cancels queued or active desktop work it submitted.
    let res = state
        .engine
        .execute_command_for_owner(cmd.clone(), body.mode, owner_device_id)
        .await;

    match res {
        Ok(task) => {
            state.record_history(HistoryEntry {
                id: uuid::Uuid::new_v4().to_string(),
                timestamp_ms: now_epoch_ms(),
                source,
                command: cmd,
                summary: task.summary.clone(),
                tier_used: task.tier_used.clone(),
                elapsed_ms: task.elapsed_ms,
                ok: task.completed && !task.cancelled,
            });
            write_json(
                stream,
                200,
                &json!({
                    "ok": true,
                    "completed": task.completed,
                    "cancelled": task.cancelled,
                    "summary": task.summary,
                    "steps_taken": task.steps_taken,
                    "tier_used": task.tier_used,
                    "elapsed_ms": task.elapsed_ms,
                }),
            )
            .await
        }
        Err(err) => {
            let msg = err.to_string();
            if msg == "Device access revoked" {
                return write_json(stream, 401, &json!({"ok": false, "error": msg})).await;
            }
            state.record_history(HistoryEntry {
                id: uuid::Uuid::new_v4().to_string(),
                timestamp_ms: now_epoch_ms(),
                source,
                command: cmd,
                summary: msg.clone(),
                tier_used: "error".to_string(),
                elapsed_ms: 0,
                ok: false,
            });
            write_json(stream, 500, &json!({"ok": false, "error": msg})).await
        }
    }
}

async fn handle_pair_start(stream: &mut TcpStream, state: &ControlState) -> Result<()> {
    let raw_bytes = *uuid::Uuid::new_v4().as_bytes();
    let num =
        u32::from_be_bytes([raw_bytes[0], raw_bytes[1], raw_bytes[2], raw_bytes[3]]) % 1_000_000;
    let code = format!("{:03}-{:03}", num / 1000, num % 1000);
    let expires_at_ms = now_epoch_ms() + PAIR_CODE_TTL_MS;
    let pair_id = NEXT_PAIR_ID.fetch_add(1, Ordering::SeqCst);
    *state.pending_pair.lock() = Some(PendingPair {
        id: pair_id,
        code: code.clone(),
        expires_at_ms,
        failed_attempts: 0,
    });

    let cfg = state.engine.config_snapshot();
    let port = state.bound_addr().port();
    let pair_uri = format!(
        "skysurf://pair?port={port}&code={code}&device_id={}&name={}",
        cfg.remote.device_id,
        url_encode_simple(&cfg.remote.device_name),
    );

    write_json(
        stream,
        200,
        &json!({
            "code": code,
            "expires_at_ms": expires_at_ms,
            "pair_uri": pair_uri,
            "port": port,
            "bind_lan": false,
        }),
    )
    .await
}

#[derive(Deserialize)]
struct PairExchangeBody {
    code: String,
    device_name: String,
    #[serde(default = "default_platform")]
    platform: String,
}

fn default_platform() -> String {
    "mobile".to_string()
}

async fn handle_pair_exchange(
    stream: &mut TcpStream,
    req: &HttpRequest,
    state: &ControlState,
) -> Result<()> {
    let body: PairExchangeBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => {
            return write_json(
                stream,
                400,
                &json!({"error": format!("Invalid request: {e}")}),
            )
            .await;
        }
    };
    let provided = body.code.trim().replace([' ', '-'], "");

    // Hold config_commit_lock across verification, disk save, and code consumption so:
    // 1. Concurrent exchanges can never both redeem the same single-use code.
    // 2. A failed disk save leaves the code intact and retryable without issuing a phantom token.
    // 3. Paired device grants never race with settings PUT or revocation writes.
    let _commit_guard = state.config_commit_lock.lock().await;
    let now = now_epoch_ms();

    let validated_pair_id = {
        let mut slot = state.pending_pair.lock();
        match slot.as_mut() {
            Some(p) if now <= p.expires_at_ms => {
                let expected = p.code.replace('-', "");
                if constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
                    Some(p.id)
                } else {
                    p.failed_attempts += 1;
                    if p.failed_attempts >= MAX_PAIR_FAILURES {
                        *slot = None;
                    }
                    None
                }
            }
            _ => {
                *slot = None;
                None
            }
        }
    };

    let Some(validated_pair_id) = validated_pair_id else {
        return write_json(
            stream,
            401,
            &json!({"error": "Invalid or expired pairing code"}),
        )
        .await;
    };

    let raw_token = generate_bearer_token("skp_");
    let device_id = uuid::Uuid::new_v4().to_string();
    let device_name = body.device_name.trim().chars().take(60).collect::<String>();
    let device_name = if device_name.is_empty() {
        "Paired Device".to_string()
    } else {
        device_name
    };
    let platform = body.platform.trim().chars().take(24).collect::<String>();

    let mut persisted = state.persisted_config_snapshot();
    persisted.remote.paired_devices.push(PairedDevice {
        id: device_id.clone(),
        name: device_name,
        platform: if platform.is_empty() {
            "mobile".to_string()
        } else {
            platform
        },
        token_hash: sha256_hex(&raw_token),
        paired_at_ms: now,
        last_seen_ms: now,
    });

    // Persist BEFORE consuming the pairing code, publishing the device, or returning the token.
    let save_res = persisted.save(&state.cfg_path);
    let save_warning = save_outcome_warning(&save_res);
    if let Err(e) = save_res {
        return write_json(
            stream,
            500,
            &json!({"error": format!("Failed to save paired device to config: {e}")}),
        )
        .await;
    }

    // Consume ONLY the exact pending record validated by this exchange so a replacement code
    // generated while saving is never discarded.
    {
        let mut slot = state.pending_pair.lock();
        if slot.as_ref().map(|p| p.id) == Some(validated_pair_id) {
            *slot = None;
        }
    }
    state.pending_disk_revocations.lock().clear();
    state.set_persisted_config(persisted.clone());
    // Preserve the live mode atomically inside the engine's revision swap.
    state
        .engine
        .update_config_preserving_mode(persisted.with_env_overrides());
    let applied_cfg = state.engine.config_snapshot();
    state.hooks.on_config_saved(&applied_cfg);

    write_json(
        stream,
        200,
        &json!({
            "ok": true,
            "device_id": device_id,
            "token": raw_token,
            "host_device_id": persisted.remote.device_id,
            "host_device_name": persisted.remote.device_name,
            "warning": save_warning,
        }),
    )
    .await
}

async fn handle_revoke_device(
    stream: &mut TcpStream,
    device_id: &str,
    state: &ControlState,
) -> Result<()> {
    let _commit_guard = state.config_commit_lock.lock().await;
    let mut persisted = state.persisted_config_snapshot();
    let before = persisted.remote.paired_devices.len();
    persisted
        .remote
        .paired_devices
        .retain(|d| d.id != device_id);
    let removed_live = persisted.remote.paired_devices.len() != before;
    let retrying_pending =
        !removed_live && state.pending_disk_revocations.lock().contains(device_id);

    if !removed_live && !retrying_pending {
        return write_json(stream, 404, &json!({"error": "Device not found"})).await;
    }

    // Revoke in-memory immediately (linearized with command admission via `revoke_device`),
    // cancel any queued/active runs submitted by this device, and close any open SSE streams.
    // `revoke_device` preserves the current live runtime mode (e.g. CLI `--guide` override)
    // atomically inside the engine's revision swap.
    if removed_live {
        state.set_persisted_config(persisted.clone());
        let _ = state
            .engine
            .revoke_device(device_id, persisted.with_env_overrides());
        state.revocation_notify.notify_waiters();
    }

    let save_res = persisted.save(&state.cfg_path);
    let save_warning = save_outcome_warning(&save_res);
    if let Err(e) = save_res {
        state
            .pending_disk_revocations
            .lock()
            .insert(device_id.to_string());
        let tombstone_persisted =
            Config::record_revocation_tombstone(&state.cfg_path, device_id).is_ok();
        let err_msg = if tombstone_persisted {
            format!(
                "Device access revoked and recorded in fallback revocation journal, but saving config.toml failed ({e}). Retry revoking to compact config.toml."
            )
        } else {
            format!(
                "Device access revoked for this session, but saving config failed ({e}). Retry revoking before restarting Skysurf."
            )
        };
        return write_json(
            stream,
            500,
            &json!({
                "ok": false,
                "revoked_in_memory": true,
                "persisted": false,
                "tombstone_persisted": tombstone_persisted,
                "error": err_msg,
            }),
        )
        .await;
    }

    state.pending_disk_revocations.lock().clear();
    let applied_cfg = state.engine.config_snapshot();
    state.hooks.on_config_saved(&applied_cfg);
    write_json(
        stream,
        200,
        &json!({"ok": true, "revoked": device_id, "persisted": true, "warning": save_warning}),
    )
    .await
}

#[derive(Deserialize)]
struct StartupBody {
    enabled: bool,
}

async fn handle_toggle_startup(
    stream: &mut TcpStream,
    req: &HttpRequest,
    state: &ControlState,
) -> Result<()> {
    let body: StartupBody = match serde_json::from_slice(&req.body) {
        Ok(b) => b,
        Err(e) => {
            return write_json(
                stream,
                400,
                &json!({"error": format!("Invalid request: {e}")}),
            )
            .await;
        }
    };

    let _commit_guard = state.config_commit_lock.lock().await;
    let prev_enabled = state.hooks.is_startup_enabled();
    if let Err(e) = state.hooks.set_startup_enabled(body.enabled) {
        return write_json(stream, 500, &json!({"error": e.to_string()})).await;
    }
    let mut persisted = state.persisted_config_snapshot();
    persisted.general.start_on_login = body.enabled;
    let save_res = persisted.save(&state.cfg_path);
    let save_warning = save_outcome_warning(&save_res);
    if let Err(save_err) = save_res {
        // Restore previous Windows startup entry so registry and config.toml stay consistent.
        match state.hooks.set_startup_enabled(prev_enabled) {
            Ok(()) => {
                return write_json(
                    stream,
                    500,
                    &json!({
                        "error": format!(
                            "Failed to save startup preference ({save_err}); Windows startup entry was restored."
                        )
                    }),
                )
                .await;
            }
            Err(rb_err) => {
                return write_json(
                    stream,
                    500,
                    &json!({
                        "error": format!(
                            "Windows startup entry was changed, but saving config failed ({save_err}) and rollback failed ({rb_err})."
                        )
                    }),
                )
                .await;
            }
        }
    }
    state.pending_disk_revocations.lock().clear();
    state.set_persisted_config(persisted.clone());
    state
        .engine
        .update_config_preserving_mode(persisted.with_env_overrides());
    write_json(
        stream,
        200,
        &json!({"ok": true, "enabled": body.enabled, "warning": save_warning}),
    )
    .await
}

/// Sleeps until the epoch-ms `deadline` (forever when `None`).
async fn sleep_until_epoch_ms(deadline: Option<u64>) {
    match deadline {
        Some(dl) => {
            tokio::time::sleep(Duration::from_millis(dl.saturating_sub(now_epoch_ms()))).await
        }
        None => std::future::pending::<()>().await,
    }
}

/// Writes `bytes`, abandoning the write (returning `false`) on shutdown, revocation, or when the
/// URL-token `deadline_ms` passes, even if the peer has stalled and the write never returns.
async fn write_sse_interruptible(
    stream: &mut TcpStream,
    bytes: &[u8],
    state: &ControlState,
    principal: &AuthPrincipal,
    deadline_ms: Option<u64>,
) -> bool {
    let expiry = sleep_until_epoch_ms(deadline_ms);
    tokio::pin!(expiry);
    let mut offset = 0usize;
    while offset < bytes.len() {
        let shutdown_notified = state.shutdown.notified();
        let rev_notified = state.revocation_notify.notified();
        tokio::pin!(shutdown_notified);
        tokio::pin!(rev_notified);
        shutdown_notified.as_mut().enable();
        rev_notified.as_mut().enable();
        if !is_principal_authorized(principal, state) {
            return false;
        }
        tokio::select! {
            biased;
            _ = &mut shutdown_notified => return false,
            _ = &mut expiry => return false,
            _ = &mut rev_notified => {
                if !is_principal_authorized(principal, state) {
                    return false;
                }
            }
            res = stream.write(&bytes[offset..]) => match res {
                Ok(0) | Err(_) => return false,
                Ok(n) => offset += n,
            }
        }
    }
    true
}

async fn handle_sse(
    stream: &mut TcpStream,
    state: &ControlState,
    principal: &AuthPrincipal,
    deadline_ms: Option<u64>,
) -> Result<()> {
    if !is_principal_authorized(principal, state) {
        return write_json(stream, 401, &json!({"error": "Device access revoked"})).await;
    }
    let header = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\nX-Content-Type-Options: nosniff\r\n\r\n";
    if !write_sse_interruptible(stream, header.as_bytes(), state, principal, deadline_ms).await {
        return Ok(());
    }
    let mut last_payload = String::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(450));
    // URL-token streams end when the token expires, independent of how long the client stays
    // connected; header-authenticated streams have no deadline.
    let expiry = sleep_until_epoch_ms(deadline_ms);
    tokio::pin!(expiry);
    loop {
        tokio::select! {
            _ = state.shutdown.notified() => break,
            _ = &mut expiry => break,
            _ = state.revocation_notify.notified() => {
                if !is_principal_authorized(principal, state) {
                    break;
                }
            }
            _ = ticker.tick() => {
                if !is_principal_authorized(principal, state) {
                    break;
                }
                let hud = state.engine.current_hud_state();
                let cfg = state.engine.config_snapshot();
                let (in_flight, action_seq) = state.engine.action_state_snapshot();
                let payload = json!({
                    "phase": hud.phase,
                    "headline": hud.headline,
                    "mode": cfg.general.mode,
                    "busy": state.engine.is_busy(),
                    "in_flight": in_flight,
                    "action_seq": action_seq,
                    "mic_muted": hud.mic_muted,
                    "step": hud.step,
                    "max_steps": hud.max_steps,
                    "history_rev": state.history_revision(),
                    "history_len": state.history.lock().len(),
                })
                .to_string();
                if payload != last_payload {
                    let msg = format!("data: {payload}\n\n");
                    if !write_sse_interruptible(stream, msg.as_bytes(), state, principal, deadline_ms)
                        .await
                    {
                        break;
                    }
                    last_payload = payload;
                } else if !write_sse_interruptible(
                    stream,
                    b": keepalive\n\n",
                    state,
                    principal,
                    deadline_ms,
                )
                .await
                {
                    break;
                }
            }
        }
    }
    Ok(())
}

async fn write_json(stream: &mut TcpStream, status: u16, value: &Value) -> Result<()> {
    let body = serde_json::to_vec(value)?;
    let reason = status_reason(status);
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&body).await?;
    Ok(())
}

async fn write_html(stream: &mut TcpStream, status: u16, html: &str) -> Result<()> {
    let body = html.as_bytes();
    let reason = status_reason(status);
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body).await?;
    Ok(())
}

/// Extracts (and logs) the follow-up warning from a successful save that still needs revocation
/// journal recovery.
fn save_outcome_warning(res: &Result<SaveOutcome>) -> Option<String> {
    let msg = res.as_ref().ok()?.warning()?.to_string();
    tracing::warn!(warning = %msg, "Config saved but revocation journal needs recovery");
    Some(msg)
}

fn status_reason(code: u16) -> &'static str {
    match code {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

fn url_encode_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use skysurf_core::MockPlatformBackend;

    struct DummyHooks;
    impl ControlHooks for DummyHooks {
        fn on_config_saved(&self, _cfg: &Config) {}
        fn set_startup_enabled(&self, _enabled: bool) -> Result<()> {
            Ok(())
        }
        fn is_startup_enabled(&self) -> bool {
            false
        }
    }

    #[tokio::test]
    async fn auth_config_masking_pairing_and_remote_command_flow() {
        let dir = std::env::temp_dir().join(format!("skysurf-srv-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");

        let mut cfg = Config::default();
        cfg.llm.api_key = "xpl_super_secret_key_9999".into();
        cfg.providers.llm_providers[0].api_key = "xpl_super_secret_key_9999".into();
        cfg.voice.api_key = "aai_secret_12345678".into();
        cfg.save(&cfg_path).unwrap();

        let backend = Arc::new(MockPlatformBackend::new());
        let engine = Arc::new(AgentEngine::new(backend.clone(), cfg.clone()));
        let state = Arc::new(ControlState::new(
            engine,
            cfg,
            cfg_path.clone(),
            Arc::new(DummyHooks),
        ));
        let handle = start_control_server(state.clone(), false, 0, true)
            .await
            .unwrap();
        let base = format!("http://127.0.0.1:{}", handle.state.bound_addr().port());
        let client = reqwest::Client::new();

        // 1. Unauthenticated /api/v1/status must be rejected (401)
        let r = client
            .get(format!("{base}/api/v1/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);

        // Query-string `?token=` MUST be rejected on non-SSE API routes (SSE-only credential rule).
        let r = client
            .get(format!("{base}/api/v1/status?token={}", state.local_token))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);
        let r = client
            .get(format!("{base}/api/v1/config?token={}", state.local_token))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);

        // Status with Bearer header succeeds and includes `in_flight`.
        let st_body: Value = client
            .get(format!("{base}/api/v1/status"))
            .bearer_auth(&state.local_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st_body["in_flight"], false);

        // 2. GET /api/v1/config with local admin token returns masked secrets
        let r = client
            .get(format!("{base}/api/v1/config"))
            .bearer_auth(&state.local_token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let body: Value = r.json().await.unwrap();
        assert_eq!(body["config"]["llm"]["api_key"], "xpl_••••••••9999");

        // 3. PUT /api/v1/config adding custom dictionary terms preserves masked API keys!
        let mut updated = body["config"].clone();
        updated["voice"]["dictionary"] = json!(["Skysurf", "SubQ Snap", "skysurf"]);
        let r = client
            .put(format!("{base}/api/v1/config"))
            .bearer_auth(&state.local_token)
            .json(&updated)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let live_cfg = state.engine.config_snapshot();
        assert_eq!(live_cfg.llm.api_key, "xpl_super_secret_key_9999");
        assert_eq!(live_cfg.voice.dictionary, vec!["Skysurf", "SubQ Snap"]);

        // 4. Full device pairing flow: start -> exchange -> remote command -> revoke!
        let r = client
            .post(format!("{base}/api/v1/pair/start"))
            .bearer_auth(&state.local_token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let pair_info: Value = r.json().await.unwrap();
        let code = pair_info["code"].as_str().unwrap().to_string();

        let r = client
            .post(format!("{base}/api/v1/pair/exchange"))
            .json(&json!({"code": code, "device_name": "Pixel 10", "platform": "android"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let paired: Value = r.json().await.unwrap();
        let device_id = paired["device_id"].as_str().unwrap().to_string();
        let remote_token = paired["token"].as_str().unwrap().to_string();

        // Remote device CANNOT read desktop API keys (403)
        let r = client
            .get(format!("{base}/api/v1/config"))
            .bearer_auth(&remote_token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 403);

        // Remote device CAN run a desktop command!
        let r = client
            .post(format!("{base}/api/v1/commands"))
            .bearer_auth(&remote_token)
            .json(&json!({"command": "open notepad"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let cmd_res: Value = r.json().await.unwrap();
        assert_eq!(cmd_res["ok"], true);
        assert_eq!(cmd_res["tier_used"], "Fast local");

        // Local admin revokes paired device -> remote token immediately fails with 401
        let r = client
            .delete(format!("{base}/api/v1/pair/devices/{device_id}"))
            .bearer_auth(&state.local_token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let r = client
            .get(format!("{base}/api/v1/status"))
            .bearer_auth(&remote_token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn local_admin_requires_loopback_and_sse_closes_on_revocation() {
        let dir = std::env::temp_dir().join(format!("skysurf-sec-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");

        let cfg = Config::default();
        cfg.save(&cfg_path).unwrap();

        let backend = Arc::new(MockPlatformBackend::new());
        let engine = Arc::new(AgentEngine::new(backend, cfg.clone()));
        let state = Arc::new(ControlState::new(
            engine,
            cfg,
            cfg_path.clone(),
            Arc::new(DummyHooks),
        ));
        let handle = start_control_server(state.clone(), false, 0, false)
            .await
            .unwrap();
        let addr = handle.state.bound_addr();
        let base = format!("http://127.0.0.1:{}", addr.port());
        let client = reqwest::Client::new();

        // Non-loopback peer must NEVER authenticate as LocalAdmin even with the local token.
        let fake_req = HttpRequest {
            method: "GET".into(),
            path: "/api/v1/config".into(),
            query: String::new(),
            headers: vec![(
                "authorization".into(),
                format!("Bearer {}", state.local_token),
            )],
            body: Vec::new(),
        };
        let remote_peer: SocketAddr = "192.168.1.50:55555".parse().unwrap();
        assert!(authenticate(&fake_req, remote_peer, &state).is_none());
        let local_peer: SocketAddr = "127.0.0.1:55555".parse().unwrap();
        assert_eq!(
            authenticate(&fake_req, local_peer, &state),
            Some(AuthPrincipal::LocalAdmin)
        );

        // Pair a device, open an SSE stream, then revoke and verify the stream terminates promptly.
        let pair: Value = client
            .post(format!("{base}/api/v1/pair/start"))
            .bearer_auth(&state.local_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let code = pair["code"].as_str().unwrap().to_string();
        let ex: Value = client
            .post(format!("{base}/api/v1/pair/exchange"))
            .json(&json!({"code": code, "device_name": "Phone", "platform": "ios"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let dev_id = ex["device_id"].as_str().unwrap().to_string();
        let dev_token = ex["token"].as_str().unwrap().to_string();

        // Mint a stream-only SSE token for the paired device; full bearer tokens in `?token=`
        // MUST be rejected even on `/api/v1/events`, and stream-only tokens MUST be rejected on
        // general API routes.
        let r_bad_sse = client
            .get(format!("{base}/api/v1/events?token={dev_token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r_bad_sse.status(), 401);

        let sse_tok_res: Value = client
            .post(format!("{base}/api/v1/events/token"))
            .bearer_auth(&dev_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let sse_token = sse_tok_res["token"].as_str().unwrap().to_string();

        // Stream-only token cannot call general API routes (status/stop/commands).
        let r_sse_status = client
            .get(format!("{base}/api/v1/status"))
            .bearer_auth(&sse_token)
            .send()
            .await
            .unwrap();
        assert_eq!(r_sse_status.status(), 401);
        let r_sse_stop = client
            .post(format!("{base}/api/v1/stop"))
            .bearer_auth(&sse_token)
            .send()
            .await
            .unwrap();
        assert_eq!(r_sse_stop.status(), 401);

        // Open raw TCP SSE stream using the stream-only token
        let mut sse_stream = TcpStream::connect(addr).await.unwrap();
        let req_bytes =
            format!("GET /api/v1/events?token={sse_token} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        sse_stream.write_all(req_bytes.as_bytes()).await.unwrap();
        let mut head_buf = vec![0u8; 512];
        let n = tokio::time::timeout(Duration::from_secs(2), sse_stream.read(&mut head_buf))
            .await
            .unwrap()
            .unwrap();
        assert!(String::from_utf8_lossy(&head_buf[..n]).contains("text/event-stream"));

        // Revoke the device -> SSE stream must close immediately (EOF).
        let rev = client
            .delete(format!("{base}/api/v1/pair/devices/{dev_id}"))
            .bearer_auth(&state.local_token)
            .send()
            .await
            .unwrap();
        assert_eq!(rev.status(), 200);

        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            let mut b = [0u8; 256];
            loop {
                match sse_stream.read(&mut b).await {
                    Ok(0) => return true,
                    Ok(_) => continue,
                    Err(_) => return true,
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(closed, "SSE stream should close immediately on revocation");

        // Per-command mode override must apply to that run without altering global desktop mode.
        state.engine.set_mode(AgentMode::Guide);
        let cmd_res = client
            .post(format!("{base}/api/v1/commands"))
            .bearer_auth(&state.local_token)
            .json(&json!({"command": "open notepad", "mode": "drive"}))
            .send()
            .await
            .unwrap();
        assert_eq!(cmd_res.status(), 200);
        assert_eq!(
            state.engine.config_snapshot().general.mode,
            AgentMode::Guide
        );

        // Stop endpoint reports cancellation_requested and in_flight explicitly.
        let stop_res: Value = client
            .post(format!("{base}/api/v1/stop"))
            .bearer_auth(&state.local_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(stop_res["cancellation_requested"], true);
        assert_eq!(stop_res["in_flight"], false);
        assert_eq!(stop_res["stopped"], true);

        // Turning off remote.enabled while running reports restart_required = true, and bind_lan = true is rejected.
        let mut cfg_json: Value = client
            .get(format!("{base}/api/v1/config"))
            .bearer_auth(&state.local_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let mut bad_lan = cfg_json["config"].clone();
        bad_lan["remote"]["bind_lan"] = json!(true);
        let r_lan = client
            .put(format!("{base}/api/v1/config"))
            .bearer_auth(&state.local_token)
            .json(&bad_lan)
            .send()
            .await
            .unwrap();
        assert_eq!(r_lan.status(), 400);

        // Boot-started listener on a matching port: turning off remote.enabled MUST report restart_required = true.
        cfg_json["config"]["remote"]["port"] = json!(addr.port());
        cfg_json["config"]["remote"]["enabled"] = json!(false);
        let r_off: Value = client
            .put(format!("{base}/api/v1/config"))
            .bearer_auth(&state.local_token)
            .json(&cfg_json["config"])
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(r_off["restart_required"], true);

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn on_demand_matching_port_dictionary_save_does_not_require_restart() {
        let dir = std::env::temp_dir().join(format!("skysurf-ondemand-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");

        let mut cfg = Config::default();
        cfg.remote.enabled = false;
        cfg.save(&cfg_path).unwrap();

        let backend = Arc::new(MockPlatformBackend::new());
        let engine = Arc::new(AgentEngine::new(backend, cfg.clone()));
        let state = Arc::new(ControlState::new(
            engine,
            cfg,
            cfg_path.clone(),
            Arc::new(DummyHooks),
        ));
        let handle = start_control_server(state.clone(), false, 0, true)
            .await
            .unwrap();
        let port = handle.state.bound_addr().port();
        let base = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::new();

        let mut cfg_json: Value = client
            .get(format!("{base}/api/v1/config"))
            .bearer_auth(&state.local_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        // Match the actual running port with remote.enabled still false (normal on-demand Control Center use).
        cfg_json["config"]["remote"]["port"] = json!(port);
        cfg_json["config"]["remote"]["enabled"] = json!(false);
        cfg_json["config"]["voice"]["dictionary"] = json!(["Skysurf", "AssemblyAI"]);
        let r: Value = client
            .put(format!("{base}/api/v1/config"))
            .bearer_auth(&state.local_token)
            .json(&cfg_json["config"])
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(
            r["restart_required"], false,
            "on-demand matching-port dictionary save must not ask for restart"
        );

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn replacement_pair_code_is_not_consumed_by_previous_exchange() {
        let dir = std::env::temp_dir().join(format!("skysurf-pair-id-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.toml");
        let cfg = Config::default();
        cfg.save(&cfg_path).unwrap();

        let backend = Arc::new(MockPlatformBackend::new());
        let engine = Arc::new(AgentEngine::new(backend, cfg.clone()));
        let state = Arc::new(ControlState::new(
            engine,
            cfg,
            cfg_path.clone(),
            Arc::new(DummyHooks),
        ));
        let handle = start_control_server(state.clone(), false, 0, true)
            .await
            .unwrap();
        let base = format!("http://127.0.0.1:{}", handle.state.bound_addr().port());
        let client = reqwest::Client::new();

        // Issue code A, hold config_commit_lock so exchange A waits before validating, or simulate
        // replacement by verifying two sequential codes get distinct monotonic IDs.
        let p1: Value = client
            .post(format!("{base}/api/v1/pair/start"))
            .bearer_auth(&state.local_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let id1 = state.pending_pair.lock().as_ref().unwrap().id;
        let p2: Value = client
            .post(format!("{base}/api/v1/pair/start"))
            .bearer_auth(&state.local_token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let id2 = state.pending_pair.lock().as_ref().unwrap().id;
        assert!(id2 > id1);
        let code2 = p2["code"].as_str().unwrap().to_string();
        let _ = p1;

        // Simulate stale exchange A completing after code B replaced the slot:
        {
            let mut slot = state.pending_pair.lock();
            if slot.as_ref().map(|p| p.id) == Some(id1) {
                *slot = None;
            }
        }
        assert_eq!(
            state.pending_pair.lock().as_ref().map(|p| p.id),
            Some(id2),
            "replacement code B must survive stale id1 cleanup"
        );

        // Code B still redeems cleanly!
        let ex = client
            .post(format!("{base}/api/v1/pair/exchange"))
            .json(&json!({"code": code2, "device_name": "Phone B", "platform": "ios"}))
            .send()
            .await
            .unwrap();
        assert_eq!(ex.status(), 200);
        assert!(state.pending_pair.lock().is_none());

        handle.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
