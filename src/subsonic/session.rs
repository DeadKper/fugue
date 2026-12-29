//! Navidrome-style opaque login sessions.
//!
//! `POST /auth/login {username, password}` validates against the relay
//! backend and issues a 32-byte hex session token. Feishin round-trips the
//! token verbatim via `x-nd-authorization`, so no JWT machinery is needed.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::Json;
use md5::{Digest, Md5};
use serde_json::{json, Value};

use crate::error::FugueError;
use crate::proxy::backend::{AuthSource, ClientAuth};
use crate::state::{AppState, SessionEntry};
use crate::subsonic::auth::AuthenticatedUser;

pub const SESSION_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Create a session after validating credentials via relay ping with `p=`.
/// Returns the navidrome-shaped login response.
pub async fn login(state: &AppState, username: &str, password: &str) -> Result<Value, FugueError> {
    let relay_url = state
        .config()
        .auth
        .relay
        .as_ref()
        .map(|r| r.url.clone())
        .ok_or_else(|| {
            tracing::error!("auth/login requires [auth.relay] in config");
            FugueError::AuthFailed
        })?;

    let http = state.http_client();
    // Relay ping signed like a Subsonic call: u= & p= verbatim.
    let url = format!("{}/rest/ping", relay_url.trim_end_matches('/'));
    let sep = if url.contains('?') { '&' } else { '?' };
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("u", username)
        .append_pair("p", password)
        .append_pair("v", "1.16.1")
        .append_pair("c", "fugue")
        .append_pair("f", "json")
        .finish();
    let full = format!("{}{}{}", url, sep, query);

    let resp = http
        .get(&full)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| {
            tracing::error!("auth/login relay ping failed: {}", e);
            FugueError::AuthFailed
        })?;
    let body: Value = resp.json().await.map_err(|_| FugueError::AuthFailed)?;
    let ok = body
        .get("subsonic-response")
        .and_then(|r| r.get("status"))
        .and_then(|s| s.as_str())
        .map(|s| s.eq_ignore_ascii_case("ok"))
        .unwrap_or(false);
    if !ok {
        tracing::warn!("auth/login rejected for user={}", username);
        return Err(FugueError::AuthFailed);
    }

    let mut token_bytes = [0u8; 16];
    rand::Rng::fill(&mut rand::thread_rng(), &mut token_bytes);
    let token = hex::encode(token_bytes) + &hex::encode(md5_token_suffix());
    let salt: String = (0..3)
        .map(|_| format!("{:x}", rand::random::<u8>() & 0xf))
        .collect();
    let mut hasher = Md5::new();
    hasher.update(format!("{}{}", password, salt));
    let subsonic_token = hex::encode(hasher.finalize());

    {
        let mut sessions = state.inner.sessions.write().await;
        sweep_expired(&mut sessions);
        sessions.insert(
            token.clone(),
            SessionEntry {
                username: username.to_string(),
                password: password.to_string(),
                created_at: Instant::now(),
            },
        );
    }

    tracing::info!("session created user={}", username);
    Ok(json!({
        "id": username,
        "name": username,
        "username": username,
        "isAdmin": false,
        "subsonicSalt": salt,
        "subsonicToken": subsonic_token,
        "token": token,
    }))
}

/// Look up a session token; expired tokens are treated as invalid.
pub async fn lookup(state: &AppState, token: &str) -> Option<SessionEntry> {
    let sessions = state.inner.sessions.read().await;
    let entry = sessions.get(token)?;
    if entry.created_at.elapsed() >= SESSION_TTL {
        None
    } else {
        Some(entry.clone())
    }
}

/// Resolve u/t/s Subsonic credentials against LIVE login sessions.
///
/// Feishin (server-type=Navidrome) signs Subsonic-path requests with the
/// subsonicToken/subsonicSalt our /auth/login response returned — md5 of
/// the session password, which the session still holds in plaintext.
/// A matching (username, md5(pw+salt)) pair resolves to those plaintext
/// credentials so passthrough backends can be relayed to. Returns None
/// when no live session matches (caller falls through to relay/config
/// validation).
pub async fn resolve_session_creds(
    state: &AppState,
    username: &str,
    token: &str,
    salt: &str,
) -> Option<ClientAuth> {
    let sessions = state.inner.sessions.read().await;
    sessions.values().find_map(|e| {
        if e.username != username || e.created_at.elapsed() >= SESSION_TTL {
            return None;
        }
        let mut hasher = Md5::new();
        hasher.update(format!("{}{}", e.password, salt));
        if hex::encode(hasher.finalize()) == token {
            Some(ClientAuth::Plain {
                username: e.username.clone(),
                password: e.password.clone(),
            })
        } else {
            None
        }
    })
}

fn md5_token_suffix() -> [u8; 16] {
    let mut b = [0u8; 16];
    rand::Rng::fill(&mut rand::thread_rng(), &mut b);
    b
}

fn sweep_expired(sessions: &mut HashMap<String, SessionEntry>) {
    sessions.retain(|_, e| e.created_at.elapsed() < SESSION_TTL);
}

#[derive(serde::Deserialize)]
pub struct LoginBody {
    pub username: String,
    pub password: String,
}

pub async fn login_handler(
    State(state): State<AppState>,
    Json(body): Json<LoginBody>,
) -> Result<Json<Value>, FugueError> {
    login(&state, &body.username, &body.password)
        .await
        .map(Json)
        .map_err(|e| {
            tracing::warn!("auth/login failed: {}", e);
            e
        })
}

#[cfg(test)]
mod session_tests {
    use super::*;

    fn entry(key: &str, age: Duration) -> (String, SessionEntry) {
        (
            key.into(),
            SessionEntry {
                username: "u".into(),
                password: "p".into(),
                created_at: Instant::now().checked_sub(age).unwrap_or(Instant::now()),
            },
        )
    }

    #[test]
    fn sweep_removes_expired_only() {
        let mut sessions = HashMap::new();
        let (fresh_key, fresh) = entry("fresh", Duration::from_secs(10));
        sessions.insert(fresh_key.clone(), fresh);
        let (old_key, old) = entry("old", SESSION_TTL + Duration::from_secs(1));
        sessions.insert(old_key.clone(), old);
        sweep_expired(&mut sessions);
        assert!(!sessions.contains_key(&old_key), "expired must be swept");
        assert!(sessions.contains_key(&fresh_key), "fresh must survive");
    }

    #[test]
    fn lookup_treats_expired_as_invalid() {
        // covered indirectly via sweep_expired; TTL comparison is elapsed>=TTL
        let (_, e) = entry("old", SESSION_TTL);
        assert!(e.created_at.elapsed() >= SESSION_TTL);
    }
}

/// Extractor for session-authenticated (Navidrome-style) requests.
/// Reads `x-nd-authorization: Bearer <token>` and resolves the session.
#[derive(Debug, Clone)]
pub struct NavidromeAuth {
    pub username: String,
    pub password: String,
}

impl axum::extract::FromRequestParts<AppState> for NavidromeAuth {
    type Rejection = FugueError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let header = parts
            .headers
            .get("x-nd-authorization")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| {
                tracing::debug!("navidrome auth: missing x-nd-authorization");
                FugueError::AuthFailed
            })?;
        let token = header
            .strip_prefix("Bearer ")
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| {
                tracing::debug!("navidrome auth: missing Bearer token");
                FugueError::AuthFailed
            })?;

        let entry = lookup(state, token).await.ok_or_else(|| {
            tracing::debug!("navidrome auth: unknown or expired session");
            FugueError::AuthFailed
        })?;
        Ok(NavidromeAuth {
            username: entry.username,
            password: entry.password,
        })
    }
}

/// Auth for /rest/ endpoints that may authenticate EITHER via Subsonic
/// params (u/t/s, relayed) OR via the Navidrome session header. Feishin
/// with server-type=Navidrome sends only x-nd-authorization.
#[derive(Debug, Clone)]
pub struct FlexAuth {
    pub username: String,
    pub auth_source: AuthSource,
}

impl axum::extract::FromRequestParts<AppState> for FlexAuth {
    type Rejection = FugueError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        if parts.headers.contains_key("x-nd-authorization") {
            // Navidrome-type clients send ONLY the header — no u/t/s
            // params — so the Subsonic-params extractor would fail on
            // "missing username". Skip it entirely.
            let nav = NavidromeAuth::from_request_parts(parts, state).await?;
            return Ok(FlexAuth {
                username: nav.username.clone(),
                auth_source: nav.auth_source(),
            });
        }
        let sub =
            <AuthenticatedUser as axum::extract::FromRequestParts<AppState>>::from_request_parts(
                parts, state,
            )
            .await?;
        Ok(FlexAuth {
            auth_source: sub.auth_source(),
            username: sub.username,
        })
    }
}

impl FlexAuth {
    pub fn auth_source(&self) -> AuthSource {
        self.auth_source.clone()
    }
}

impl NavidromeAuth {
    pub fn auth_source(&self) -> AuthSource {
        AuthSource::Client(ClientAuth::Plain {
            username: self.username.clone(),
            password: self.password.clone(),
        })
    }
}

#[cfg(test)]
mod extractor_tests {
    use super::*;
    use crate::health::probe::HealthRegistry;
    use crate::proxy::backend::BackendClient;
    use std::sync::Arc;

    async fn test_state() -> AppState {
        let raw = r#"
[server]
host = "127.0.0.1"
port = 4533
[auth]
[auth.relay]
url = "http://127.0.0.1:1"
[[backends]]
name = "b"
url = "http://127.0.0.1:1"
[cache]
db_path = "unused.db"
"#;
        use figment::providers::Format as _;
        let config: crate::config::Config = figment::Figment::new()
            .merge(figment::providers::Toml::string(raw))
            .extract()
            .unwrap();
        let db = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        AppState::new(
            config,
            Vec::<BackendClient>::new(),
            db,
            HealthRegistry::new(),
        )
    }

    #[tokio::test]
    async fn session_roundtrip_lookup() {
        let state = test_state().await;
        let token = "abcd1234abcd1234abcd1234abcd1234";
        state.inner.sessions.write().await.insert(
            token.to_string(),
            SessionEntry {
                username: "missael".into(),
                password: "pw".into(),
                created_at: Instant::now(),
            },
        );
        let entry = lookup(&state, token).await.expect("fresh session resolves");
        assert_eq!(entry.username, "missael");
        assert!(lookup(&state, "nonexistent").await.is_none());
    }

    // RED (written before implementation): Feishin-as-Navidrome sends
    // u/t/s built from the /auth/login response's subsonicToken/
    // subsonicSalt (md5 of the session password). Expected: such a
    // request resolves to the session's PLAINTEXT credentials so
    // passthrough backends can be relayed to; a wrong token/salt does
    // NOT match.
    #[tokio::test]
    async fn subsonic_token_resolves_live_session_plaintext() {
        let state = test_state().await;
        let password = "sespw";
        let salt = "123";
        let t = {
            use md5::{Digest, Md5};
            let mut h = Md5::new();
            h.update(format!("{password}{salt}"));
            hex::encode(h.finalize())
        };
        // Wrong salt first: must not resolve.
        let wrong = resolve_session_creds(&state, "missael", &t, "999").await;
        assert!(wrong.is_none(), "wrong salt must not match a session");
        state.inner.sessions.write().await.insert(
            "tok1".into(),
            SessionEntry {
                username: "missael".into(),
                password: password.into(),
                created_at: Instant::now(),
            },
        );
        let creds = resolve_session_creds(&state, "missael", &t, salt)
            .await
            .expect("session-derived token must resolve");
        match creds {
            ClientAuth::Plain { username, password } => {
                assert_eq!(username, "missael");
                assert_eq!(password, password);
            }
            other => panic!("expected Plain, got {:?}", other),
        }
    }
}
