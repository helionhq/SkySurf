//! "Sign in with ChatGPT": the OAuth (PKCE) flow used by Codex-compatible clients, ported from
//! pi-ai's `openai-codex` provider. Tokens are used against the ChatGPT Codex Responses backend.

use crate::settings::ChatgptAuth;
use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const AUTHORIZE_URL: &str = "https://auth.openai.com/oauth/authorize";
const TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const SCOPE: &str = "openid profile email offline_access";
const JWT_CLAIM_PATH: &str = "https://api.openai.com/auth";
pub const ORIGINATOR: &str = "pi";

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    rand::fill(&mut b[..]);
    b
}

struct Pkce {
    verifier: String,
    challenge: String,
}

fn pkce() -> Pkce {
    let verifier = b64url(&random_bytes::<32>());
    let challenge = b64url(&Sha256::digest(verifier.as_bytes()));
    Pkce {
        verifier,
        challenge,
    }
}

fn decode_jwt(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn account_id(access: &str) -> Option<String> {
    decode_jwt(access)?
        .get(JWT_CLAIM_PATH)?
        .get("chatgpt_account_id")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn email_from(id_token: Option<&str>, access: &str) -> String {
    let from = |t: &str| {
        let v = decode_jwt(t)?;
        v.get("email")
            .or_else(|| v.pointer("/https:~1~1api.openai.com~1profile/email"))
            .and_then(|e| e.as_str())
            .map(str::to_string)
    };
    id_token
        .and_then(from)
        .or_else(|| from(access))
        .unwrap_or_default()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

async fn token_request(form: &[(&str, &str)]) -> Result<Value> {
    let resp = crate::agent::chat::http_client()
        .post(TOKEN_URL)
        .form(form)
        .send()
        .await
        .context("could not reach auth.openai.com")?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        bail!(
            "ChatGPT sign-in failed ({status}): {}",
            crate::agent::truncate(&text, 300)
        );
    }
    serde_json::from_str(&text).context("bad token response")
}

fn auth_from_tokens(v: &Value, previous_email: &str) -> Result<ChatgptAuth> {
    let access = v
        .get("access_token")
        .and_then(|s| s.as_str())
        .ok_or_else(|| anyhow!("token response missing access_token"))?;
    let refresh = v
        .get("refresh_token")
        .and_then(|s| s.as_str())
        .ok_or_else(|| anyhow!("token response missing refresh_token"))?;
    let expires_in = v.get("expires_in").and_then(|n| n.as_i64()).unwrap_or(3600);
    let account_id = account_id(access)
        .ok_or_else(|| anyhow!("Could not read your ChatGPT account id from the token"))?;
    let mut email = email_from(v.get("id_token").and_then(|s| s.as_str()), access);
    if email.is_empty() {
        email = previous_email.to_string();
    }
    Ok(ChatgptAuth {
        access: access.to_string(),
        refresh: refresh.to_string(),
        expires: now_ms() + expires_in * 1000,
        account_id,
        email,
    })
}

/// Refreshes the token if it expires within five minutes. Returns true if it changed.
pub async fn ensure_fresh(auth: &mut ChatgptAuth) -> Result<bool> {
    if auth.expires - now_ms() > 5 * 60 * 1000 {
        return Ok(false);
    }
    refresh(auth).await?;
    Ok(true)
}

pub async fn refresh(auth: &mut ChatgptAuth) -> Result<()> {
    let v = token_request(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", auth.refresh.as_str()),
        ("client_id", CLIENT_ID),
    ])
    .await
    .map_err(|e| anyhow!("Your ChatGPT sign-in expired. Sign in again in Settings. ({e})"))?;
    *auth = auth_from_tokens(&v, &auth.email)?;
    Ok(())
}

/// Runs the browser sign-in: starts the localhost callback server, opens the browser via
/// `open_url`, waits for the redirect (up to 5 minutes or until cancelled), exchanges the code.
pub async fn login(
    open_url: impl FnOnce(&str) -> Result<()>,
    cancel: CancellationToken,
) -> Result<ChatgptAuth> {
    let pk = pkce();
    let state = hex(&random_bytes::<16>());
    let listener = TcpListener::bind("127.0.0.1:1455").await.map_err(|_| {
        anyhow!("Port 1455 is busy (another sign-in, or the Codex CLI, may be waiting). Close it and try again.")
    })?;

    let mut url = reqwest::Url::parse(AUTHORIZE_URL)?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", REDIRECT_URI)
        .append_pair("scope", SCOPE)
        .append_pair("code_challenge", &pk.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", &state)
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("originator", ORIGINATOR);
    open_url(url.as_str())?;

    let code = tokio::select! {
        _ = cancel.cancelled() => bail!("Sign-in cancelled"),
        _ = tokio::time::sleep(Duration::from_secs(300)) => bail!("Sign-in timed out"),
        code = wait_for_code(&listener, &state) => code?,
    };
    drop(listener);

    let v = token_request(&[
        ("grant_type", "authorization_code"),
        ("client_id", CLIENT_ID),
        ("code", code.as_str()),
        ("code_verifier", pk.verifier.as_str()),
        ("redirect_uri", REDIRECT_URI),
    ])
    .await?;
    auth_from_tokens(&v, "")
}

async fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String> {
    loop {
        let (mut sock, _) = listener.accept().await?;
        let mut buf = vec![0u8; 8192];
        let n = match tokio::time::timeout(Duration::from_secs(10), sock.read(&mut buf)).await {
            Ok(Ok(n)) => n,
            _ => continue,
        };
        let req = String::from_utf8_lossy(&buf[..n]);
        let path = req
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .unwrap_or("/");
        let parsed = reqwest::Url::parse(&format!("http://localhost{path}")).ok();
        let (status, body, code) = match parsed {
            Some(u) if u.path() == "/auth/callback" => {
                let q: std::collections::HashMap<_, _> = u.query_pairs().into_owned().collect();
                if let Some(err) = q.get("error") {
                    (400, page("ChatGPT was not connected", err), None)
                } else if q.get("state").map(String::as_str) != Some(state) {
                    (
                        400,
                        page(
                            "Sign-in failed",
                            "State mismatch. Please try again from Skysurf.",
                        ),
                        None,
                    )
                } else if let Some(code) = q.get("code") {
                    (
                        200,
                        page(
                            "You're signed in",
                            "Skysurf is connected to ChatGPT. You can close this tab.",
                        ),
                        Some(code.clone()),
                    )
                } else {
                    (
                        400,
                        page("Sign-in failed", "Missing authorization code."),
                        None,
                    )
                }
            }
            _ => (404, page("Not found", ""), None),
        };
        let resp = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = sock.write_all(resp.as_bytes()).await;
        let _ = sock.shutdown().await;
        if let Some(c) = code {
            return Ok(c);
        }
    }
}

fn page(title: &str, msg: &str) -> String {
    format!(
        "<!doctype html><html><head><meta charset=utf-8><title>Skysurf</title><style>body{{font-family:Segoe UI,system-ui,sans-serif;background:#0b0d12;color:#e8ecf4;display:grid;place-items:center;height:100vh;margin:0}}div{{text-align:center}}h1{{font-weight:600;font-size:26px}}p{{color:#9aa4b8}}</style></head><body><div><h1>{}</h1><p>{}</p></div></body></html>",
        html_escape(title),
        html_escape(msg)
    )
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_is_s256_of_verifier() {
        let p = pkce();
        assert_eq!(p.challenge, b64url(&Sha256::digest(p.verifier.as_bytes())));
        assert!(p.verifier.len() >= 43);
    }

    #[test]
    fn reads_account_id_from_jwt() {
        let payload = b64url(
            br#"{"https://api.openai.com/auth":{"chatgpt_account_id":"acc_1"},"email":"a@b.c"}"#,
        );
        let token = format!("x.{payload}.y");
        assert_eq!(account_id(&token).as_deref(), Some("acc_1"));
        assert_eq!(email_from(None, &token), "a@b.c");
    }
}
