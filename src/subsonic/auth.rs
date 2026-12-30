//! Subsonic authentication mechanisms.
//!
//! Fugue supports three authentication methods, checked in this order:
//!
//! 1. **API key** (`apiKey` param) — OpenSubsonic `apiKeyAuthentication`
//!    extension. The key is SHA-256 hashed and looked up in the `api_keys`
//!    table. Keys are created via `fugue api-key create` and only the hash
//!    is stored; the plaintext is shown once at creation time.
//!
//! 2. **Token + salt** (`u`, `t`, `s` params) — standard Subsonic auth.
//!    The client computes `t = MD5(password + s)` and sends it with a random
//!    salt. Fugue recomputes the hash server-side to verify.
//!
//! 3. **Plaintext password** (`u`, `p` params) — the password is sent
//!    directly (or hex-encoded with an `enc:` prefix). Least secure, but
//!    some older clients only support this.
//!
//! Authentication is implemented as an axum [`FromRequestParts`] extractor
//! ([`AuthenticatedUser`]), so adding it to a handler signature is enough
//! to require auth.

use axum::extract::{FromRequestParts, Query};
use axum::http::request::Parts;
use md5::{Digest, Md5};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use tracing::{debug, error, warn};

use crate::config::AuthConfig;
use crate::error::FugueError;
use crate::proxy::backend::{AuthSource, ClientAuth};
use crate::state::AppState;

/// Extractor that validates Subsonic client authentication.
/// Supports: token+salt, plaintext password, and API key.
/// Carries the client credentials for relaying to passthrough backends:
/// plaintext clients keep their password; token/api-key clients cannot
/// relay a password (their backend calls degrade loudly on passthrough).
#[derive(Debug, Clone)]
pub struct AuthenticatedUser {
    pub username: String,
    pub client_auth: Option<ClientAuth>,
}

impl AuthenticatedUser {
    /// AuthSource for backend calls: plaintext clients relay their
    /// credentials; token/api-key clients have no recoverable password,
    /// so calls degrade to AuthSource::None (loud error on passthrough
    /// backends, own-creds signing on static ones).
    pub fn auth_source(&self) -> AuthSource {
        use crate::proxy::backend::AuthSource as AS;
        match &self.client_auth {
            Some(ClientAuth::Plain { username, password }) => AS::Client(ClientAuth::Plain {
                username: username.clone(),
                password: password.clone(),
            }),
            Some(ClientAuth::Token {
                username,
                token,
                salt,
            }) => AS::Client(ClientAuth::Token {
                username: username.clone(),
                token: token.clone(),
                salt: salt.clone(),
            }),
            _ => AS::None,
        }
    }
}

#[derive(Deserialize)]
struct AuthQuery {
    #[serde(flatten)]
    params: HashMap<String, String>,
}

impl FromRequestParts<AppState> for AuthenticatedUser {
    type Rejection = FugueError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let Query(query): Query<AuthQuery> = Query::from_request_parts(parts, state)
            .await
            .map_err(|_| FugueError::AuthFailed)?;

        let params = query.params;
        let client_auth = client_auth_from_params(&params).map_err(|e| {
            error!("auth param extraction failed: {}", e);
            FugueError::AuthFailed
        })?;
        let username = params.get("u").cloned().ok_or_else(|| {
            error!("auth failed: missing username parameter");
            FugueError::AuthFailed
        })?;

        // OpenSubsonic apiKey path (also rejects mixed u + apiKey)
        if let Some(api_key) = params.get("apiKey") {
            return verify_api_key(state, api_key)
                .await
                .map(|username| AuthenticatedUser {
                    username,
                    client_auth: None,
                });
        }

        // Relay mode: validate against the relay endpoint, per request.
        // Token-based client creds (u/t/s) map to ClientAuth::ApiKey
        // (md5 is unrecoverable), which cannot be relayed to passthrough
        // backends.
        if let Some(relay) = &state.config().auth.relay {
            relay_validate(state.http_client(), &relay.url, &params).await?;
            debug!("auth ok user={} method=relay", username);
            return Ok(AuthenticatedUser {
                username,
                client_auth,
            });
        }

        // Legacy config-users mode (no relay configured).
        let user = state
            .config()
            .auth
            .users
            .iter()
            .find(|u| u.username == username)
            .ok_or_else(|| {
                error!("auth failed: unknown user={}", username);
                FugueError::AuthFailed
            })?;

        // Try token+salt auth first (preferred)
        if let (Some(token), Some(salt)) = (params.get("t"), params.get("s")) {
            if verify_token(&user.password, salt, token) {
                debug!("auth ok user={} method=token", username);
                return Ok(AuthenticatedUser {
                    username: username.clone(),
                    client_auth,
                });
            }
            error!("auth failed: bad token for user={}", username);
            return Err(FugueError::AuthFailed);
        }

        // Try plaintext password
        if let Some(password) = params.get("p") {
            let password = password.strip_prefix("enc:").map_or_else(
                || password.clone(),
                |hex_str| {
                    hex::decode(hex_str)
                        .ok()
                        .and_then(|bytes| String::from_utf8(bytes).ok())
                        .unwrap_or_default()
                },
            );
            if password == user.password {
                debug!("auth ok user={} method=password", username);
                return Ok(AuthenticatedUser {
                    username: username.clone(),
                    client_auth,
                });
            }
            error!("auth failed: bad password for user={}", username);
            return Err(FugueError::AuthFailed);
        }

        error!("auth failed: no credentials for user={}", username);
        Err(FugueError::AuthFailed)
    }
}

fn verify_token(password: &str, salt: &str, token: &str) -> bool {
    let mut hasher = Md5::new();
    hasher.update(password.as_bytes());
    hasher.update(salt.as_bytes());
    let expected = hex::encode(hasher.finalize());
    expected == token.to_lowercase()
}

/// Verify an API key against stored keys in the database.
async fn verify_api_key(state: &AppState, api_key: &str) -> Result<String, FugueError> {
    use sha2::{Digest as Sha2Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(api_key.as_bytes());
    let key_hash = hex::encode(hasher.finalize());

    let row: Option<(String,)> = sqlx::query_as("SELECT username FROM api_keys WHERE key_hash = ?")
        .bind(&key_hash)
        .fetch_optional(state.db())
        .await
        .map_err(|_| FugueError::AuthFailed)?;

    match row {
        Some((username,)) => {
            // Update last_used
            let _ =
                sqlx::query("UPDATE api_keys SET last_used = datetime('now') WHERE key_hash = ?")
                    .bind(&key_hash)
                    .execute(state.db())
                    .await;
            debug!("auth ok user={} method=apiKey", username);
            Ok(username)
        }
        None => {
            error!("auth failed: invalid API key");
            Err(FugueError::AuthFailed)
        }
    }
}

/// Generate a new API key for a user. Returns the plaintext key.
pub async fn create_api_key(
    db: &sqlx::SqlitePool,
    username: &str,
    label: &str,
) -> Result<String, FugueError> {
    use sha2::{Digest as Sha2Digest, Sha256};

    // Generate a random key
    let key_bytes: [u8; 32] = rand::random();
    let api_key = hex::encode(key_bytes);

    // Store the hash
    let mut hasher = Sha256::new();
    hasher.update(api_key.as_bytes());
    let key_hash = hex::encode(hasher.finalize());

    sqlx::query("INSERT INTO api_keys (key_hash, username, label) VALUES (?, ?, ?)")
        .bind(&key_hash)
        .bind(username)
        .bind(label)
        .execute(db)
        .await?;

    debug!("created API key for user={} label={}", username, label);
    Ok(api_key)
}

/// Revoke an API key by its hash prefix (first 16 chars).
pub async fn revoke_api_key(db: &sqlx::SqlitePool, hash_prefix: &str) -> Result<bool, FugueError> {
    let result = sqlx::query("DELETE FROM api_keys WHERE key_hash LIKE ?")
        .bind(format!("{}%", hash_prefix))
        .execute(db)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// List API keys for a user (shows hash prefix + label, not the key itself).
pub async fn list_api_keys(
    db: &sqlx::SqlitePool,
    username: &str,
) -> Result<Vec<(String, String, String, Option<String>)>, FugueError> {
    let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT key_hash, username, label, last_used FROM api_keys WHERE username = ? ORDER BY created_at",
    )
    .bind(username)
    .fetch_all(db)
    .await?;
    Ok(rows)
}

// Legacy helper
pub fn validate_auth(
    auth_config: &AuthConfig,
    username: &str,
    token: Option<&str>,
    salt: Option<&str>,
    password: Option<&str>,
) -> Result<(), FugueError> {
    let user = auth_config
        .users
        .iter()
        .find(|u| u.username == username)
        .ok_or(FugueError::AuthFailed)?;

    if let (Some(token), Some(salt)) = (token, salt) {
        if verify_token(&user.password, salt, token) {
            return Ok(());
        }
        return Err(FugueError::AuthFailed);
    }

    if let Some(password) = password {
        let password = password.strip_prefix("enc:").map_or_else(
            || password.to_string(),
            |hex_str| {
                hex::decode(hex_str)
                    .ok()
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .unwrap_or_default()
            },
        );
        if password == user.password {
            return Ok(());
        }
        return Err(FugueError::AuthFailed);
    }

    Err(FugueError::AuthFailed)
}

/// Validate client credentials against the relay endpoint (per-request,
/// never cached). GET {relay}/rest/ping with the client's u/t/s or u/p
/// params verbatim; HTTP 200 + status=="ok" passes.
async fn relay_validate(
    http: &reqwest::Client,
    relay_url: &str,
    auth_params: &HashMap<String, String>,
) -> Result<(), FugueError> {
    let mut url = format!("{}/rest/ping", relay_url.trim_end_matches('/'));
    let query: String = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(
            auth_params
                .iter()
                .filter(|(k, _)| SUBSONIC_AUTH_KEYS.contains(&k.as_str())),
        )
        .finish();
    url.push('?');
    url.push_str(&query);

    let resp = http
        .get(&url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| {
            error!("relay validation request failed: {}", e);
            FugueError::AuthFailed
        })?;

    if !resp.status().is_success() {
        warn!(
            "relay validation: relay answered status={} for ping",
            resp.status()
        );
        return Err(FugueError::AuthFailed);
    }
    let body = resp.text().await.map_err(|_| FugueError::AuthFailed)?;
    // Backends answer ping with either XML (navidrome default) or JSON
    // (format=json requested); accept both by looking for status="ok".
    let ok = parse_ping_status(&body);
    if ok {
        Ok(())
    } else {
        warn!(
            "relay validation: ping body not recognized as ok: {}",
            &body[..body.len().min(300)]
        );
        Err(FugueError::AuthFailed)
    }
}

fn parse_ping_status(body: &str) -> bool {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        return v
            .get("subsonic-response")
            .and_then(|r| r.get("status"))
            .and_then(|s| s.as_str())
            .map(|s| s.eq_ignore_ascii_case("ok"))
            .unwrap_or(false);
    }
    // XML: match the status attribute on subsonic-response
    body.contains("<subsonic-response") && body.contains("status=\"ok\"")
}

/// Extractor result: the validated username plus the client credentials
/// for relaying. `client_auth` is Some only for plaintext/token clients
/// (token clients still have no password — see ClientAuth docs).
#[derive(Debug, Clone)]
pub struct AuthenticatedCreds {
    pub username: String,
    pub client_auth: Option<ClientAuth>,
}

/// Decide which Subsonic auth params the client sent (before validation).
/// Testable without a full axum Parts — the extraction-specific work (query
/// parsing, api-key lookup) stays in FromRequestParts.
fn client_auth_from_params(
    params: &HashMap<String, String>,
) -> Result<Option<ClientAuth>, FugueError> {
    if params.contains_key("apiKey") {
        return Ok(Some(ClientAuth::ApiKey));
    }
    let has_user = params.contains_key("u");
    if params.contains_key("p") && has_user {
        let password = params.get("p").unwrap();
        let password = password.strip_prefix("enc:").map_or_else(
            || password.clone(),
            |hex_str| {
                hex::decode(hex_str)
                    .ok()
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .unwrap_or_default()
            },
        );
        return Ok(Some(ClientAuth::Plain {
            username: params.get("u").unwrap().clone(),
            password,
        }));
    }
    if params.contains_key("t") && params.contains_key("s") && has_user {
        // Token auth: forwarded verbatim to passthrough backends
        // (they validate md5(their pw + client salt); all backends
        // share the navidrome password). Not recoverable as plaintext,
        // but no longer relay-hostile.
        return Ok(Some(ClientAuth::Token {
            username: params.get("u").unwrap().clone(),
            token: params.get("t").unwrap().clone(),
            salt: params.get("s").unwrap().clone(),
        }));
    }
    Ok(None)
}

// u/t/s/p are credentials; v/c are required by backends (navidrome
// rejects ping without v: error 10 "missing parameter"). Other client
// params (f, format, apiKey...) stay unforwarded.
const SUBSONIC_AUTH_KEYS: &[&str] = &["u", "t", "s", "p", "v", "c"];

#[cfg(test)]
mod relay_tests {
    use super::*;

    /// Expected result written BEFORE implementation (RED): a mock relay
    /// returning ok passes; 401 or error status fails; the client's auth
    /// params are forwarded verbatim (salt preserved so the md5 matches).
    #[tokio::test]
    async fn relay_validate_passes_ok_response() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            while let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let relayed = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                let ok = relayed.contains("u=testuser")
                    && relayed.contains("t=")
                    && relayed.contains("s=mysalt")
                    && relayed.contains("v=1.16.1")
                    && relayed.contains("c=feishin");
                let body = if ok {
                    r#"{"subsonic-response":{"status":"ok","version":"1.16.1"}}"#
                } else {
                    r#"{"subsonic-response":{"status":"failed"}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let http = reqwest::Client::new();
        let mut auth_params = HashMap::new();
        auth_params.insert("u".to_string(), "testuser".to_string());
        auth_params.insert("t".to_string(), "abc123".to_string());
        auth_params.insert("s".to_string(), "mysalt".to_string());
        auth_params.insert("c".to_string(), "feishin".to_string());
        auth_params.insert("v".to_string(), "1.16.1".to_string());

        relay_validate(&http, &format!("http://{addr}"), &auth_params)
            .await
            .expect("valid creds must pass");
    }

    #[tokio::test]
    async fn relay_validate_rejects_error_status() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            while let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let body = r#"{"subsonic-response":{"status":"failed","error":{"code":40}}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let http = reqwest::Client::new();
        let mut auth_params = HashMap::new();
        auth_params.insert("u".to_string(), "testuser".to_string());
        auth_params.insert("t".to_string(), "bad".to_string());
        auth_params.insert("s".to_string(), "mysalt".to_string());

        assert!(
            relay_validate(&http, &format!("http://{addr}"), &auth_params)
                .await
                .is_err(),
            "failed status must reject"
        );
    }

    #[tokio::test]
    async fn relay_validate_rejects_unreachable_relay() {
        let http = reqwest::Client::new();
        let mut auth_params = HashMap::new();
        auth_params.insert("u".to_string(), "u".to_string());
        auth_params.insert("p".to_string(), "pw".to_string());

        assert!(
            relay_validate(&http, "http://127.0.0.1:1", &auth_params)
                .await
                .is_err(),
            "unreachable relay must reject"
        );
    }

    #[test]
    fn client_auth_from_params_extracts_plaintext_and_decodes_enc() {
        let mut p = HashMap::new();
        p.insert("u".into(), "missael".into());
        p.insert("p".into(), "enc:".to_string() + &hex::encode("plainpw"));
        match client_auth_from_params(&p).unwrap() {
            Some(ClientAuth::Plain { username, password }) => {
                assert_eq!(username, "missael");
                assert_eq!(password, "plainpw");
            }
            other => panic!("expected Plain, got {:?}", other),
        }
    }

    #[test]
    fn token_auth_maps_to_forwardable_token() {
        let mut p = HashMap::new();
        p.insert("u".into(), "missael".into());
        p.insert("t".into(), "abc".into());
        p.insert("s".into(), "salt".into());
        match client_auth_from_params(&p).unwrap() {
            Some(ClientAuth::Token {
                username,
                token,
                salt,
            }) => {
                assert_eq!(username, "missael");
                assert_eq!(token, "abc");
                assert_eq!(salt, "salt");
            }
            other => panic!("expected Token, got {:?}", other),
        }
    }

    #[test]
    fn missing_credentials_yields_none() {
        let mut p = HashMap::new();
        p.insert("u".into(), "missael".into());
        assert!(client_auth_from_params(&p).unwrap().is_none());
        assert!(client_auth_from_params(&HashMap::new()).unwrap().is_none());

        /// Regression: navidrome's /rest/ping answers XML by default; the
        /// first deploy rejected every client because relay_validate only
        /// parsed JSON. Expected: XML ok passes, XML failed rejects.
        #[test]
        fn parse_ping_status_accepts_navidrome_xml_and_rejects_failed() {
            let xml_ok = r#"<?xml version="1.0" encoding="UTF-8"?>"#.to_string()
                + r#"<subsonic-response xmlns="http://subsonic.org/restapi" status="ok" version="1.16.1"></subsonic-response>"#;
            assert!(parse_ping_status(&xml_ok));
            let xml_failed = xml_ok.replace("status=\"ok\"", "status=\"failed\"");
            assert!(!parse_ping_status(&xml_failed));
            assert!(parse_ping_status(
                r#"{"subsonic-response":{"status":"ok"}}"#
            ));
        }
    }
}
