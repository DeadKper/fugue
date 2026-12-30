use crate::config;
use md5::{Digest, Md5};
use rand::Rng;
use reqwest::Client;
use serde_json::Value;
use tracing::{debug, error};

use crate::error::FugueError;
use crate::proxy::quirks::{self, BackendQuirks, PlannedCall};

/// The client's Subsonic credentials as extracted per-request.
/// Token auth arrives as u/t/s, but tokens are one-way hashes of the
/// password — unrecoverable, so only plaintext (`p=`) credentials can be
/// relayed. ApiKey clients cannot relay at all.
#[derive(Debug, Clone)]
pub enum ClientAuth {
    /// Validated plaintext u/p credentials (from relay validation).
    Plain { username: String, password: String },
    /// Validated u/t/s token credentials: forwarded VERBATIM to
    /// passthrough backends (they validate md5(their pw + client salt)
    /// — all backends share the navidrome password).
    Token {
        username: String,
        token: String,
        salt: String,
    },
    /// apiKey-authenticated client: navidrome-scoped key, no relay.
    ApiKey,
}

/// Which credentials a call should sign with.
#[derive(Debug, Clone, Default)]
pub enum AuthSource {
    /// Sign with the client's relayed credentials.
    Client(ClientAuth),
    /// Sign with [auth.internal] service identity.
    Internal,
    /// Sign with explicit credentials regardless of the backend's own
    /// auth_mode. Used by the navidrome scan trigger: startScan must go out
    /// with the dedicated admin env creds, never the backend's own user
    /// (that account is a possibly-non-admin client account).
    Override { username: String, password: String },
    /// No client context (legacy call sites). Passthrough backends error
    /// loudly here; Static backends fall back to their own creds.
    #[default]
    None,
}

/// How a backend call is authenticated.
#[derive(Debug, Clone)]
pub enum AuthMode {
    /// Sign with this backend's own credentials (bandcamp-style backends,
    /// or a backend that keeps its own login).
    Static { username: String, password: String },
    /// Relay the client's own Subsonic credentials verbatim (per-request
    /// validation happens at the relay, usually navidrome).
    Passthrough,
    /// Sign with the shared [auth.internal] service identity (cache
    /// refresh, health probe, `fugue check`).
    Internal { username: String, password: String },
}

#[derive(Clone)]
pub struct BackendClient {
    pub index: usize,
    pub name: String,
    pub base_url: String,
    pub auth_mode: AuthMode,
    pub weight: i32,
    pub quirks: BackendQuirks,
    /// Resolved once at startup from the config's `search_sorted_by`.
    pub sort_expectation: config::SortExpectation,
    /// Additive RRF numerator boost for search ranking (default 0).
    pub search_boost: f64,
    /// This backend is a DOWNLOADER whose downloads get scanned into the
    /// navidrome instance(s) (config knob `navidrome_instance = true`).
    /// The scan trigger fires on its completions; the overlay prefers a
    /// twin on the instance instead of its own bytes.
    pub navidrome_instance: bool,
    /// Dedicated admin creds (env `NAVIDROME_ADMIN_USER`/`_PASSWORD`),
    /// resolved at startup, attached to two kinds of backends: the scan
    /// TARGETS (navidrome instances — non-downloader static/internal) for
    /// `startScan`, and the PASSTHROUGH downloaders (fiesta) for cache-refresh
    /// auth — fiesta validates forwarded creds by pinging navidrome with
    /// them, so any valid navidrome credentials let fugue cache its catalog.
    /// Static/internal backends keep None (their own creds work). Never a
    /// backend's own configured user for scans (D3).
    pub scan_admin: Option<(String, String)>,
    http: Client,
}

impl BackendClient {
    /// A scan target: the navidrome instance itself — a non-downloader
    /// backend that owns its own credentials (static/internal).
    pub fn is_scan_target(&self) -> bool {
        !self.navidrome_instance && !matches!(self.auth_mode, AuthMode::Passthrough)
    }

    /// Auth source for fugue's own background calls (cache refresh, health
    /// probe, collection fingerprint). Internal-mode and static backends sign
    /// with their own identity; passthrough backends have no user store
    /// (fiesta validates forwarded creds by pinging navidrome), so they sign
    /// with the dedicated admin creds — `AuthSource::None` (empty creds →
    /// guaranteed 401) only when none were resolved.
    pub fn refresh_auth(&self) -> AuthSource {
        if !matches!(self.auth_mode, AuthMode::Passthrough) {
            return AuthSource::Internal;
        }
        self.scan_admin
            .clone()
            .map(|(username, password)| AuthSource::Override { username, password })
            .unwrap_or(AuthSource::None)
    }
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        index: usize,
        name: String,
        base_url: String,
        auth_mode: AuthMode,
        weight: i32,
        quirks: Option<&str>,
        sort_expectation: config::SortExpectation,
        search_boost: f64,
    ) -> Self {
        Self::new_with_navidrome(
            index,
            name,
            base_url,
            auth_mode,
            weight,
            quirks,
            sort_expectation,
            search_boost,
            false,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    /// Navidrome-aware constructor: the standard one delegates here with the
    /// overlay fields off.
    pub fn new_with_navidrome(
        index: usize,
        name: String,
        base_url: String,
        auth_mode: AuthMode,
        weight: i32,
        quirks: Option<&str>,
        sort_expectation: config::SortExpectation,
        search_boost: f64,
        navidrome_instance: bool,
        scan_admin: Option<(String, String)>,
    ) -> Self {
        let base_url = base_url.trim_end_matches('/').to_string();
        let quirks = BackendQuirks::detect(&base_url, quirks);
        // Bandcamp stream and cover art answer with a 302 to a CDN. Follow that
        // hop ourselves so the Subsonic token stays on the first request and the
        // client's Range header is sent to the file host.
        let redirect = if quirks.is_bandcamp() {
            reqwest::redirect::Policy::none()
        } else {
            reqwest::redirect::Policy::default()
        };
        let http = Client::builder()
            .redirect(redirect)
            .pool_max_idle_per_host(4)
            .build()
            .expect("Failed to build HTTP client");

        Self {
            index,
            name,
            base_url,
            auth_mode,
            weight,
            quirks,
            sort_expectation,
            search_boost,
            navidrome_instance,
            scan_admin,
            http,
        }
    }

    /// Password check. Bandcamp `ping` succeeds even when the password is wrong.
    pub async fn probe_login(&self) -> Result<Value, FugueError> {
        self.request_json(self.quirks.login_probe(), &[], &AuthSource::None)
            .await
    }

    /// Build the full URL with auth params and extra params encoded in the query string.
    /// `source` supplies credentials for Passthrough backends and, as
    /// `AuthSource::Override`, for ANY auth_mode (navidrome scan admin creds);
    /// otherwise Static and Internal backends sign with their own identity.
    fn build_url(
        &self,
        endpoint: &str,
        extra_params: &[(&str, &str)],
        source: &AuthSource,
    ) -> String {
        enum Creds {
            Sign(String, String),
            Verbatim(String, String, String),
            Empty,
        }
        let creds = match (source, &self.auth_mode) {
            (AuthSource::Override { username, password }, _) => {
                Creds::Sign(username.clone(), password.clone())
            }
            (_, AuthMode::Static { username, password }) => {
                Creds::Sign(username.clone(), password.clone())
            }
            (_, AuthMode::Internal { username, password }) => {
                Creds::Sign(username.clone(), password.clone())
            }
            (_, AuthMode::Passthrough) => match source {
                AuthSource::Client(ClientAuth::Plain { username, password }) => {
                    Creds::Sign(username.clone(), password.clone())
                }
                AuthSource::Client(ClientAuth::Token {
                    username,
                    token,
                    salt,
                }) => Creds::Verbatim(username.clone(), token.clone(), salt.clone()),
                other => {
                    error!(
                        "backend {} is passthrough but call has no relayable client credentials (source={:?}); misconfigured caller or api-key client",
                        self.name, other
                    );
                    Creds::Empty
                }
            },
        };
        let mut pairs: Vec<(&str, String)> = match creds {
            Creds::Verbatim(username, token, salt) => vec![
                ("u", username),
                ("t", token),
                ("s", salt),
                ("v", "1.16.1".into()),
                ("c", "fugue".into()),
                ("f", "json".into()),
            ],
            Creds::Sign(username, password) => {
                let salt: String = rand::rng()
                    .sample_iter(&rand::distr::Alphanumeric)
                    .take(16)
                    .map(char::from)
                    .collect();
                let mut hasher = Md5::new();
                hasher.update(password.as_bytes());
                hasher.update(salt.as_bytes());
                let token = hex::encode(hasher.finalize());
                vec![
                    ("u", username),
                    ("t", token),
                    ("s", salt),
                    ("v", "1.16.1".into()),
                    ("c", "fugue".into()),
                    ("f", "json".into()),
                ]
            }
            Creds::Empty => vec![
                ("u", "".into()),
                ("t", "".into()),
                ("s", "".into()),
                ("v", "1.16.1".into()),
                ("c", "fugue".into()),
                ("f", "json".into()),
            ],
        };
        for (k, v) in extra_params {
            pairs.push((k, v.to_string()));
        }

        let query = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(pairs.iter().map(|(k, v)| (*k, v.as_str())))
            .finish();

        let method = quirks::method_name(self.quirks, endpoint);
        format!("{}/rest/{method}?{query}", self.base_url)
    }

    /// Make a request to the backend and parse the JSON response.
    /// Returns the inner subsonic-response object.
    pub async fn request_json(
        &self,
        endpoint: &str,
        extra_params: &[(&str, &str)],
        auth: &AuthSource,
    ) -> Result<Value, FugueError> {
        let planned = quirks::plan_call(self.quirks, endpoint, extra_params);
        if let Some(local) = planned.local {
            debug!(
                "backend {} method {} is not implemented upstream; returning an empty result",
                self.name, endpoint
            );
            return Ok(local);
        }
        debug!(
            "request_json endpoint={} upstream={} backend={}",
            endpoint, planned.endpoint, self.name
        );
        let body = self
            .send_json(&planned.endpoint, &planned.params, auth)
            .await?;
        let mut inner = self.unwrap_subsonic(endpoint, body)?;
        quirks::normalize_payload(self.quirks, endpoint, &mut inner);
        Ok(quirks::reshape(planned.reshape, inner))
    }

    async fn send_json(
        &self,
        endpoint: &str,
        params: &[(String, String)],
        client_auth: &AuthSource,
    ) -> Result<Value, FugueError> {
        let refs: Vec<(&str, &str)> = params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let url = self.build_url(endpoint, &refs, client_auth);

        let resp = self.http.get(&url).send().await.map_err(|e| {
            error!("backend {} request failed: {}", self.name, e);
            FugueError::Backend(format!("{}: {e}", self.name))
        })?;

        if !resp.status().is_success() {
            let status = resp.status();
            error!("backend {} returned HTTP {}", self.name, status);
            if self.quirks.is_bandcamp() && status.as_u16() == 500 {
                return Err(FugueError::Backend(format!(
                    "{}: HTTP 500 (Bandcamp uses this for a bad Subsonic login; ping still returns ok)",
                    self.name
                )));
            }
            return Err(FugueError::Backend(format!(
                "{}: HTTP {}",
                self.name, status
            )));
        }

        resp.json::<Value>().await.map_err(|e| {
            error!("backend {} JSON parse error: {}", self.name, e);
            FugueError::Backend(format!("{}: parse error: {e}", self.name))
        })
    }

    fn unwrap_subsonic(&self, endpoint: &str, json: Value) -> Result<Value, FugueError> {
        if let Some(message) = quirks::private_api_error(&json) {
            error!(
                "backend {} method {} never reached Subsonic: {}",
                self.name, endpoint, message
            );
            return Err(FugueError::Backend(format!("{}: {message}", self.name)));
        }

        let inner = json.get("subsonic-response").cloned().unwrap_or(json);

        if inner.get("status").and_then(|s: &Value| s.as_str()) == Some("failed") {
            if let Some(err) = inner.get("error") {
                let code = err
                    .get("code")
                    .and_then(|c: &Value| c.as_u64())
                    .unwrap_or(0) as u32;
                let message = err
                    .get("message")
                    .and_then(|m: &Value| m.as_str())
                    .unwrap_or("Unknown error")
                    .to_string();
                error!(
                    "backend {} subsonic error code={}: {}",
                    self.name, code, message
                );
                return Err(FugueError::Subsonic { code, message });
            }
        }

        Ok(inner)
    }

    /// Make a request to the backend and return the raw response for streaming.
    pub async fn request_stream(
        &self,
        endpoint: &str,
        extra_params: &[(&str, &str)],
        auth: &AuthSource,
    ) -> Result<reqwest::Response, FugueError> {
        self.request_stream_range(endpoint, extra_params, None, auth)
            .await
    }

    pub async fn request_stream_range(
        &self,
        endpoint: &str,
        extra_params: &[(&str, &str)],
        range: Option<&str>,
        auth: &AuthSource,
    ) -> Result<reqwest::Response, FugueError> {
        let PlannedCall {
            endpoint: upstream, ..
        } = quirks::plan_call(self.quirks, endpoint, extra_params);
        let url = self.build_url(&upstream, extra_params, auth);
        debug!(
            "request_stream endpoint={} upstream={} backend={}",
            endpoint, upstream, self.name
        );

        let mut request = self.http.get(&url);
        if let Some(range) = range {
            request = request.header(reqwest::header::RANGE, range);
        }

        let resp = request.send().await.map_err(|e| {
            error!("backend {} stream request failed: {}", self.name, e);
            FugueError::Backend(format!("{}: {e}", self.name))
        })?;

        let resp = self.follow_redirect(resp, range).await?;

        if !resp.status().is_success() {
            let id = extra_params
                .iter()
                .find(|(key, _)| *key == "id")
                .map(|(_, value)| *value)
                .unwrap_or("");
            error!(
                "backend {} stream id={} returned HTTP {}",
                self.name,
                id,
                resp.status()
            );
            return Err(FugueError::Backend(format!(
                "{}: HTTP {}",
                self.name,
                resp.status()
            )));
        }

        Ok(resp)
    }

    async fn follow_redirect(
        &self,
        resp: reqwest::Response,
        range: Option<&str>,
    ) -> Result<reqwest::Response, FugueError> {
        if !self.quirks.is_bandcamp() || !resp.status().is_redirection() {
            return Ok(resp);
        }

        let location = resp
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
            .ok_or_else(|| {
                FugueError::Backend(format!("{}: redirect with no Location", self.name))
            })?;

        let host = reqwest::Url::parse(&location)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .unwrap_or_else(|| "unknown".into());
        debug!("backend {} streaming redirect to {}", self.name, host);

        let mut follow = self.http.get(location);
        if let Some(range) = range {
            follow = follow.header(reqwest::header::RANGE, range);
        }
        follow.send().await.map_err(|e| {
            error!("backend {} redirect failed: {}", self.name, e);
            FugueError::Backend(format!("{}: redirect: {e}", self.name))
        })
    }
}

#[cfg(test)]
mod token_forwarding_tests {
    use super::*;

    // RED (written before implementation): a token-authed client's u/t/s
    // must be forwarded VERBATIM to a passthrough backend (fiesta validates
    // md5(its pw + client salt) — same navidrome password everywhere).
    // Previously token auth degraded to AuthSource::None → passthrough 401.
    #[test]
    fn token_client_creds_forwarded_verbatim() {
        let client = BackendClient::new(
            0,
            "dz".into(),
            "http://dz".into(),
            AuthMode::Passthrough,
            10,
            None,
            crate::config::SortExpectation::None,
            0.0,
        );
        let source = AuthSource::Client(ClientAuth::Token {
            username: "missael".into(),
            token: "tok123".into(),
            salt: "salt456".into(),
        });
        let url = client.build_url("search3", &[("query", "x")], &source);
        assert!(url.contains("u=missael"), "u must be forwarded: {url}");
        assert!(url.contains("t=tok123"), "t must be verbatim: {url}");
        assert!(url.contains("s=salt456"), "s must be verbatim: {url}");
        // the signed-token path must NOT have replaced the client token
        assert!(!url.contains("t=0872ab"), "no signed token: {url}");
    }

    #[test]
    fn api_key_client_still_rejected_loudly() {
        let client = BackendClient::new(
            0,
            "dz".into(),
            "http://dz".into(),
            AuthMode::Passthrough,
            10,
            None,
            crate::config::SortExpectation::None,
            0.0,
        );
        let url = client.build_url("search3", &[], &AuthSource::Client(ClientAuth::ApiKey));
        // falls back to empty creds (loud error logged) — must NOT panic
        assert!(url.contains("u="));
    }

    // RED (written before implementation): the navidrome scan trigger signs
    // startScan with the dedicated admin env creds, even when the backend's
    // own auth_mode is internal/static — the backend's own user is a possibly
    // non-admin client account and must never sign scans (D3).
    #[test]
    fn override_source_signs_with_explicit_creds_on_internal_backend() {
        let client = BackendClient::new(
            0,
            "nav".into(),
            "http://nav".into(),
            AuthMode::Internal {
                username: "fugue-internal".into(),
                password: "internal-pw".into(),
            },
            15,
            None,
            crate::config::SortExpectation::None,
            0.0,
        );
        let url = client.build_url(
            "startScan",
            &[],
            &AuthSource::Override {
                username: "scan-admin".into(),
                password: "scan-pw".into(),
            },
        );
        assert!(url.contains("u=scan-admin"), "override user must sign: {url}");
        assert!(!url.contains("fugue-internal"), "backend user must not sign: {url}");
    }

    // RED (written before implementation, fix round 4): refresh.rs signs every
    // call AuthSource::Internal; for passthrough backends that resolves to
    // Creds::Empty → 401, so fiesta catalogs were NEVER cached and the overlay
    // could never form a cross-backend dedup group. refresh_auth() must map
    // passthrough+creds → Override, passthrough w/o creds → None (loud),
    // static/internal → Internal.
    #[test]
    fn refresh_auth_passthrough_with_creds_overrides() {
        let client = BackendClient::new_with_navidrome(
            1,
            "fiesta-dz".into(),
            "http://dz".into(),
            AuthMode::Passthrough,
            10,
            None,
            crate::config::SortExpectation::None,
            0.0,
            true,
            Some(("admin".into(), "pw".into())),
        );
        match client.refresh_auth() {
            AuthSource::Override { username, password } => {
                assert_eq!(username, "admin");
                assert_eq!(password, "pw");
            }
            other => panic!("expected Override, got {other:?}"),
        }
    }

    #[test]
    fn refresh_auth_passthrough_without_creds_is_none() {
        let client = BackendClient::new_with_navidrome(
            1,
            "fiesta-dz".into(),
            "http://dz".into(),
            AuthMode::Passthrough,
            10,
            None,
            crate::config::SortExpectation::None,
            0.0,
            true,
            None,
        );
        assert!(matches!(client.refresh_auth(), AuthSource::None));
    }

    #[test]
    fn refresh_auth_static_and_internal_use_own_identity() {
        let internal = BackendClient::new_with_navidrome(
            0,
            "nav".into(),
            "http://nav".into(),
            AuthMode::Internal {
                username: "fugue-internal".into(),
                password: "pw".into(),
            },
            15,
            None,
            crate::config::SortExpectation::None,
            0.0,
            false,
            None,
        );
        assert!(matches!(internal.refresh_auth(), AuthSource::Internal));

        let mut static_backend = internal.clone();
        static_backend.auth_mode = AuthMode::Static {
            username: "own".into(),
            password: "creds".into(),
        };
        assert!(matches!(static_backend.refresh_auth(), AuthSource::Internal));
    }
}
