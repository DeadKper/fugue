//! Application configuration.
//!
//! Configuration is loaded from a TOML file (default: `fugue.toml`) using
//! [figment](https://docs.rs/figment). Every setting can be overridden via
//! environment variables with the `FUGUE_` prefix, where nested keys use
//! underscores as separators:
//!
//! ```text
//! server.port       → FUGUE_SERVER_PORT
//! cache.db_path     → FUGUE_CACHE_DB_PATH
//! social.enabled    → FUGUE_SOCIAL_ENABLED
//! ```
//!
//! Environment variables take precedence over the TOML file. See
//! [`Config::load`] for the merge order.

use figment::{
    providers::{Env, Format, Toml},
    Figment,
};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    pub server: ServerConfig,
    pub backends: Vec<BackendConfig>,
    pub auth: AuthConfig,
    #[serde(default)]
    pub cache: CacheConfig,
    #[serde(default)]
    pub social: SocialConfig,
    #[serde(default)]
    pub scoring: ScoringConfig,
}

/// Search3 relevance-ranking constants (`[scoring]`). Every key optional;
/// unknown keys rejected at load; per-key semantics in the ranking spec.
#[derive(Debug, Default, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub struct ScoringConfig {
    #[serde(default)]
    pub rrf_k: Option<f64>,
    #[serde(default)]
    pub text_bridge_div: Option<f64>,
    #[serde(default)]
    pub similarity_floor: Option<f64>,
    #[serde(default)]
    pub fuzzy_mult: Option<f64>,
    #[serde(default)]
    pub title_mult: Option<f64>,
    #[serde(default)]
    pub artist_mult: Option<f64>,
    #[serde(default)]
    pub album_mult: Option<f64>,
    #[serde(default)]
    pub proximity_decay: Option<f64>,
    #[serde(default)]
    pub cover_sink: Option<f64>,
    #[serde(default)]
    pub cover_cap_fraction: Option<f64>,
    #[serde(default)]
    pub artist_card_inherit: Option<f64>,
    #[serde(default)]
    pub token_score: Option<f64>,
    #[serde(default)]
    pub pair_cap_per_field: Option<usize>,
    #[serde(default)]
    pub max_weight: Option<f64>,
    /// Decay on |query-token − field-word| distance inside a matched pair
    /// (default 0.85). Distinct from `proximity_decay`, which decays
    /// same-artist run adjacency in the merge layer.
    #[serde(default)]
    pub position_penalty: Option<f64>,
    /// Minimum folded length for a query token to initialism-match a word
    /// it is a letters-in-order subsequence of (default 2).
    #[serde(default)]
    pub initialism_min_chars: Option<usize>,
    /// Stricter similarity floor for the artist field (default 0.85):
    /// single-edit artist coincidences like `good`↔`god` (0.75) must not
    /// count as artist matches.
    #[serde(default)]
    pub artist_floor: Option<f64>,
}

/// `ScoringConfig` with every default filled in. Built once at startup.
#[derive(Debug, Clone)]
pub struct ResolvedScoring {
    pub rrf_k: f64,
    pub text_bridge_div: f64,
    pub similarity_floor: f64,
    pub fuzzy_mult: f64,
    pub title_mult: f64,
    pub artist_mult: f64,
    pub album_mult: f64,
    pub proximity_decay: f64,
    pub cover_sink: f64,
    pub cover_cap_fraction: f64,
    pub artist_card_inherit: f64,
    pub token_score: f64,
    pub pair_cap_per_field: usize,
    pub max_weight: Option<f64>,
    pub position_penalty: f64,
    pub initialism_min_chars: usize,
    pub artist_floor: f64,
}

impl ScoringConfig {
    pub fn resolve(&self) -> ResolvedScoring {
        ResolvedScoring {
            rrf_k: self.rrf_k.unwrap_or(10.0),
            text_bridge_div: self.text_bridge_div.unwrap_or(10.0),
            similarity_floor: self.similarity_floor.unwrap_or(0.5),
            fuzzy_mult: self.fuzzy_mult.unwrap_or(0.9),
            title_mult: self.title_mult.unwrap_or(1.0),
            artist_mult: self.artist_mult.unwrap_or(0.8),
            album_mult: self.album_mult.unwrap_or(0.5),
            proximity_decay: self.proximity_decay.unwrap_or(0.85),
            cover_sink: self.cover_sink.unwrap_or(0.8),
            cover_cap_fraction: self.cover_cap_fraction.unwrap_or(0.95),
            artist_card_inherit: self.artist_card_inherit.unwrap_or(0.6),
            token_score: self.token_score.unwrap_or(1.0),
            pair_cap_per_field: self.pair_cap_per_field.unwrap_or(3),
            max_weight: self.max_weight,
            position_penalty: self.position_penalty.unwrap_or(0.85),
            initialism_min_chars: self.initialism_min_chars.unwrap_or(2),
            artist_floor: self.artist_floor.unwrap_or(0.85),
        }
    }
}

/// Ranks the merged search3 output only when the backend's provider order
/// is trusted. `None` backends contribute text scores alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortExpectation {
    None,
    Relevance,
}

/// Range checks that keep a bad `[scoring]` value from silently mis-ranking
/// everything (e.g. `proximity_decay = 2.0` inverts the ordering).
pub fn validate_scoring(scoring: &ResolvedScoring) -> Result<(), String> {
    // Scale knobs — positive, unbounded.
    if scoring.rrf_k <= 0.0 {
        return Err(format!("[scoring].rrf_k = {} must be > 0", scoring.rrf_k));
    }
    if scoring.text_bridge_div <= 0.0 {
        return Err(format!(
            "[scoring].text_bridge_div = {} must be > 0",
            scoring.text_bridge_div
        ));
    }
    // Multipliers/decay/fractions — bounded (0, 1]. A value outside inverts
    // the ordering (e.g. proximity_decay = 2.0 promotes later runs).
    for (name, v) in [
        ("similarity_floor", scoring.similarity_floor),
        ("fuzzy_mult", scoring.fuzzy_mult),
        ("title_mult", scoring.title_mult),
        ("artist_mult", scoring.artist_mult),
        ("album_mult", scoring.album_mult),
        ("position_penalty", scoring.position_penalty),
        ("artist_floor", scoring.artist_floor),
        ("proximity_decay", scoring.proximity_decay),
        ("cover_sink", scoring.cover_sink),
        ("cover_cap_fraction", scoring.cover_cap_fraction),
        ("artist_card_inherit", scoring.artist_card_inherit),
    ] {
        if v <= 0.0 || v > 1.0 {
            return Err(format!("[scoring].{name} = {v} must be in (0, 1]"));
        }
    }
    if scoring.pair_cap_per_field == 0 {
        return Err("[scoring].pair_cap_per_field must be >= 1".into());
    }
    if scoring.initialism_min_chars < 2 {
        return Err(format!(
            "[scoring].initialism_min_chars = {} must be >= 2",
            scoring.initialism_min_chars
        ));
    }
    if let Some(mw) = scoring.max_weight {
        if mw <= 0.0 {
            return Err(format!("[scoring].max_weight = {mw} must be > 0"));
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize, Clone)]
pub struct ServerConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_log_level")]
    pub log_level: String,
    /// serverVersion reported to clients. 0.66.0 unlocks OpenSubsonic
    /// feature gating in Feishin (BFR/TAGS/queue-v2 thresholds at 0.48-0.61).
    #[serde(default = "default_report_version")]
    pub report_version: String,
}

fn default_report_version() -> String {
    "0.66.0".into()
}

fn default_log_level() -> String {
    "info".into()
}

fn default_host() -> String {
    "0.0.0.0".into()
}

fn default_port() -> u16 {
    4533
}

#[derive(Debug, Deserialize, Clone)]
pub struct BackendConfig {
    pub name: String,
    pub url: String,
    /// Static backend credentials. None for passthrough (relay-mode) backends.
    pub username: Option<String>,
    pub password: Option<String>,
    /// `passthrough` (default): relay the client's own credentials to this
    /// backend per request. `static`: sign with the backend's own creds; a
    /// static backend with EMPTY creds signs with the env admin identity
    /// (`NAVIDROME_ADMIN_USER`/`_PASSWORD`, the navidrome instance owner).
    #[serde(default)]
    pub auth_mode: Option<String>,
    #[serde(default)]
    pub weight: i32,
    /// `bandcamp` forces the Bandcamp accommodations. `none` disables
    /// auto-detection. Unset detects `bandcamp.com`.
    #[serde(default)]
    pub quirks: Option<String>,
    /// Whether this backend's search3 lists arrive provider-relevance-ordered.
    /// `relevance` earns an RRF position term; `none` (default) contributes
    /// text scores only.
    #[serde(default)]
    pub search_sorted_by: Option<String>,
    /// Additive RRF numerator boost for search ranking (default 0). Applied
    /// to all backends regardless of `search_sorted_by` (none backends gain
    /// a flat `boost/rrf_k` additive term). Set 0 to disable.
    #[serde(default)]
    pub search_boost: Option<f64>,
    /// This backend is a DOWNLOADER whose files get scanned into the
    /// navidrome instance(s): when a download completes through it, fugue
    /// fires a debounced `startScan` against every non-downloader backend
    /// with its own credentials (static — those are the navidrome
    /// instances; passthrough fiestas are excluded). The scan uses dedicated
    /// admin creds from the `NAVIDROME_ADMIN_USER` /
    /// `NAVIDROME_ADMIN_PASSWORD` environment variables, never the backend's
    /// own user. Playback prefers a matched twin on the navidrome instance
    /// and merges its `replayGain` into `getSong`.
    #[serde(default)]
    pub navidrome_instance: Option<bool>,
}

impl BackendConfig {
    pub fn is_navidrome_instance(&self) -> bool {
        self.navidrome_instance.unwrap_or(false)
    }

    /// A scan target: the navidrome instance itself — any backend that is
    /// NOT a downloader and owns its own credentials (static, with own creds
    /// or the env-admin fallback). Passthrough fiestas are downloaders, not
    /// instances.
    pub fn is_scan_target(&self) -> bool {
        !self.is_navidrome_instance()
            && self.auth_mode.as_deref().unwrap_or("passthrough") != "passthrough"
    }

    /// Dedicated admin creds for navidrome scans, read straight from the
    /// environment (compose maps them from the stack .env; index-fragile
    /// `FUGUE_BACKENDS_x_` overrides would be unusable here). Call this only
    /// on scan-target backends — the `is_scan_target` gate lives at the call
    /// site; here the creds are ALWAYS required (the round-2 bug was passing
    /// `is_navidrome_instance()`, which is false for targets, and
    /// short-circuiting to empty creds).
    pub fn navidrome_admin_creds(&self) -> Result<(String, String), String> {
        let user = env_nonempty(ADMIN_USER_ENV);
        let password = env_nonempty(ADMIN_PASSWORD_ENV);
        check_navidrome_admin_creds(&self.name, true, user, password)
    }
}

const ADMIN_USER_ENV: &str = "NAVIDROME_ADMIN_USER";
const ADMIN_PASSWORD_ENV: &str = "NAVIDROME_ADMIN_PASSWORD";

/// Both static credential fields absent or blank: the static-empty shorthand
/// that signs with the env admin identity (see `auth_mode` docs). A blank
/// string counts as missing, same rule as `env_nonempty`.
fn static_creds_empty(bc: &BackendConfig) -> bool {
    bc.username.as_deref().is_none_or(|u| u.trim().is_empty())
        && bc.password.as_deref().is_none_or(|p| p.trim().is_empty())
}

fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// Validation rule for the navidrome scan credentials, split out of the env
/// read so it can be exercised without mutating process state.
/// `creds_required` means the caller has already gated on a scan target; a
/// required-but-missing pair is an error, never an empty credential (an
/// empty user made navidrome reject scans with "missing parameter: 'u'").
pub fn check_navidrome_admin_creds(
    backend_name: &str,
    creds_required: bool,
    user: Option<String>,
    password: Option<String>,
) -> Result<(String, String), String> {
    if !creds_required {
        return Ok((String::new(), String::new()));
    }
    let mut missing = Vec::new();
    if user.is_none() {
        missing.push(ADMIN_USER_ENV);
    }
    if password.is_none() {
        missing.push(ADMIN_PASSWORD_ENV);
    }
    match (user, password) {
        (Some(u), Some(p)) => Ok((u, p)),
        _ => Err(format!(
            "backend '{}' is a navidrome scan target but the scan admin credentials are missing from the environment: set {}",
            backend_name,
            missing.join(" and ")
        )),
    }
}

impl BackendConfig {
    pub fn sort_expectation(&self) -> Result<SortExpectation, String> {
        match self.search_sorted_by.as_deref() {
            None | Some("none") => Ok(SortExpectation::None),
            Some("relevance") => Ok(SortExpectation::Relevance),
            Some(other) => Err(format!(
                "backend '{}': unknown search_sorted_by = '{other}' (none|relevance)",
                self.name
            )),
        }
    }

    pub fn search_boost(&self) -> Result<f64, String> {
        match self.search_boost {
            None => Ok(0.0),
            Some(b) if b >= 0.0 => Ok(b),
            Some(b) => Err(format!(
                "backend '{}': search_boost = {b} must be >= 0",
                self.name
            )),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct AuthConfig {
    /// Local Subsonic users. Optional in relay mode (validation happens
    /// upstream); kept for static/legacy setups.
    #[serde(default)]
    pub users: Vec<UserCredential>,
    /// Where to relay client credentials for validation (required when any
    /// backend is passthrough). Usually the navidrome URL.
    #[serde(default)]
    pub relay: Option<RelayConfig>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct RelayConfig {
    pub url: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct UserCredential {
    pub username: String,
    pub password: String,
}

#[derive(Debug, Deserialize, Clone)]
pub struct CacheConfig {
    #[serde(default = "default_db_path")]
    pub db_path: PathBuf,
    #[serde(default = "default_refresh_interval")]
    pub refresh_interval_secs: u64,
}

fn default_db_path() -> PathBuf {
    PathBuf::from("fugue.db")
}

fn default_refresh_interval() -> u64 {
    300
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            db_path: default_db_path(),
            refresh_interval_secs: default_refresh_interval(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct SocialConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_display_name")]
    pub display_name: String,
    #[serde(default)]
    pub streaming: StreamingConfig,
}

fn default_display_name() -> String {
    "Fugue User".into()
}

impl Default for SocialConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            display_name: default_display_name(),
            streaming: StreamingConfig::default(),
        }
    }
}

#[derive(Debug, Deserialize, Clone)]
pub struct StreamingConfig {
    /// Max bitrate (kbps) to serve to friends. "0" = no limit (raw/original).
    #[serde(default)]
    pub max_serve_bitrate: u32,
    /// Format to transcode to when serving to friends. "raw" = original format.
    #[serde(default = "default_serve_format")]
    pub serve_format: String,
    /// Preferred bitrate when receiving from friends.
    /// "0" = auto (adaptive based on measured bandwidth).
    /// Any other value = fixed cap in kbps.
    #[serde(default)]
    pub preferred_bitrate: u32,
    /// Preferred format when receiving from friends. "auto" = accept whatever.
    #[serde(default = "default_preferred_format")]
    pub preferred_format: String,
}

fn default_serve_format() -> String {
    "raw".into()
}

fn default_preferred_format() -> String {
    "auto".into()
}

impl Default for StreamingConfig {
    fn default() -> Self {
        Self {
            max_serve_bitrate: 0, // no limit
            serve_format: default_serve_format(),
            preferred_bitrate: 0, // auto
            preferred_format: default_preferred_format(),
        }
    }
}

impl Config {
    pub fn load(path: Option<&str>) -> Result<Self, figment::Error> {
        let mut figment = Figment::new();

        if let Some(path) = path {
            figment = figment.merge(Toml::file(path));
        } else {
            figment = figment.merge(Toml::file("fugue.toml"));
        }

        figment = figment.merge(Env::prefixed("FUGUE_").split("_"));

        figment.extract()
    }

    /// Validate auth-related invariants. Called after load (and in tests).
    /// Passthrough backends need a relay URL; static backends need creds OR
    /// the env admin identity (static-empty = sign with the env admin);
    /// auth_mode internal is retired; unknown modes are errors.
    /// Scan overlay: a downloader (navidrome_instance = true) requires both a
    /// scan target (non-downloader static backend) and the env admin creds on
    /// every target.
    pub fn validate_auth(&self) -> Result<(), String> {
        let any_downloader = self.backends.iter().any(|b| b.is_navidrome_instance());
        if any_downloader && !self.backends.iter().any(|b| b.is_scan_target()) {
            return Err(
                "a backend has navidrome_instance = true (downloader) but no scan target exists: add a non-downloader backend with auth_mode = static (the navidrome instance)".into(),
            );
        }
        let relay_configured = self.auth.relay.as_ref().is_some_and(|r| !r.url.is_empty());
        for bc in &self.backends {
            let mode = bc.auth_mode.as_deref().unwrap_or("passthrough");
            match mode {
                "passthrough" => {
                    if !relay_configured {
                        return Err(format!(
                            "backend '{}' has auth_mode=passthrough but [auth.relay] url is not set",
                            bc.name
                        ));
                    }
                    if bc.username.is_some() || bc.password.is_some() {
                        return Err(format!(
                            "backend '{}' has auth_mode=passthrough but also username/password — remove them (passthrough relays the client's credentials)",
                            bc.name
                        ));
                    }
                }
                "static" => {
                    if static_creds_empty(bc) {
                        // static with no toml creds = sign with the env admin
                        // identity (the navidrome instance owner); error
                        // loudly when the env vars are missing.
                        let user = env_nonempty(ADMIN_USER_ENV);
                        let password = env_nonempty(ADMIN_PASSWORD_ENV);
                        check_navidrome_admin_creds(&bc.name, true, user, password)?;
                    } else if bc.username.is_none() || bc.password.is_none() {
                        return Err(format!(
                            "backend '{}' has auth_mode=static but is missing username or password",
                            bc.name
                        ));
                    }
                }
                "internal" => {
                    return Err(format!(
                        "backend '{}' has auth_mode internal removed; use static (env admin creds)",
                        bc.name
                    ));
                }
                other => {
                    return Err(format!(
                        "backend '{}' has unknown auth_mode '{}' (expected passthrough | static)",
                        bc.name, other
                    ));
                }
            }
            // Scan admin creds are required on the scan TARGETS (the navidrome
            // instances) whenever any downloader (navidrome_instance = true)
            // exists — those are the only creds startScan may use (D3).
            if bc.is_scan_target() && self.backends.iter().any(|b| b.is_navidrome_instance()) {
                let user = env_nonempty(ADMIN_USER_ENV);
                let password = env_nonempty(ADMIN_PASSWORD_ENV);
                check_navidrome_admin_creds(&bc.name, true, user, password)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn base_config(backends_toml: &str, auth_toml: &str) -> Config {
        let raw = format!(
            r#"
[server]
host = "127.0.0.1"
port = 4533
{auth_toml}
[[backends]]
name = "nav"
url = "http://navidrome:4533"
{backends_toml}
"#
        );
        let figment = Figment::new().merge(Toml::string(&raw));
        figment.extract().unwrap()
    }

    #[test]
    fn passthrough_without_relay_url_fails() {
        let config = base_config(r#"auth_mode = "passthrough""#, "[auth]\n");
        assert_eq!(
            config.validate_auth(),
            Err("backend 'nav' has auth_mode=passthrough but [auth.relay] url is not set".into()),
        );
    }

    #[test]
    fn passthrough_with_relay_and_no_creds_is_valid() {
        let config = base_config(
            r#"auth_mode = "passthrough""#,
            r#"[auth]
[auth.relay]
url = "http://navidrome:4533"
"#,
        );
        assert_eq!(config.validate_auth(), Ok(()));
    }

    #[test]
    fn passthrough_with_static_creds_is_rejected() {
        let config = base_config(
            r#"auth_mode = "passthrough"
username = "bob"
password = "x""#,
            r#"[auth]
[auth.relay]
url = "http://navidrome:4533"
"#,
        );
        let msg = config.validate_auth().unwrap_err();
        assert!(
            msg.contains("passthrough but also username/password"),
            "got: {msg}"
        );
    }

    // RED (task 8): auth_mode internal is retired — [auth.internal] no longer
    // exists; the mode must error with the migration hint.
    #[test]
    fn internal_mode_errors() {
        let config = base_config(
            r#"auth_mode = "internal""#,
            r#"[auth]
[auth.relay]
url = "http://navidrome:4533"
"#,
        );
        let msg = config.validate_auth().unwrap_err();
        assert!(msg.contains("internal"), "got: {msg}");
        assert!(msg.contains("static"), "must point at the replacement, got: {msg}");
    }

    // RED (task 8): static with EMPTY toml creds = sign with the env admin
    // identity (the navidrome instance owner). Valid when the env vars resolve.
    #[test]
    fn static_empty_creds_resolve_env_admin() {
        let _env_guard = ENV_LOCK.lock().unwrap();
        let saved_user = std::env::var(ADMIN_USER_ENV).ok();
        let saved_pass = std::env::var(ADMIN_PASSWORD_ENV).ok();
        std::env::set_var(ADMIN_USER_ENV, "env-admin");
        std::env::set_var(ADMIN_PASSWORD_ENV, "env-pw");
        let config = base_config(r#"auth_mode = "static""#, "[auth]\n");
        let result = config.validate_auth();
        if let Some(u) = saved_user {
            std::env::set_var(ADMIN_USER_ENV, u);
        } else {
            std::env::remove_var(ADMIN_USER_ENV);
        }
        if let Some(p) = saved_pass {
            std::env::set_var(ADMIN_PASSWORD_ENV, p);
        } else {
            std::env::remove_var(ADMIN_PASSWORD_ENV);
        }
        assert_eq!(result, Ok(()));
    }

    // RED (task 8): static with EMPTY creds and NO env vars must error loudly
    // naming the env vars — the backend would have nothing to sign with.
    #[test]
    fn static_empty_creds_without_env_names_env_vars() {
        let _env_guard = ENV_LOCK.lock().unwrap();
        let saved_user = std::env::var(ADMIN_USER_ENV).ok();
        let saved_pass = std::env::var(ADMIN_PASSWORD_ENV).ok();
        std::env::remove_var(ADMIN_USER_ENV);
        std::env::remove_var(ADMIN_PASSWORD_ENV);
        let config = base_config(r#"auth_mode = "static""#, "[auth]\n");
        let msg = config.validate_auth().unwrap_err();
        if let Some(u) = saved_user {
            std::env::set_var(ADMIN_USER_ENV, u);
        }
        if let Some(p) = saved_pass {
            std::env::set_var(ADMIN_PASSWORD_ENV, p);
        }
        assert!(msg.contains("NAVIDROME_ADMIN_USER"), "got: {msg}");
        assert!(msg.contains("NAVIDROME_ADMIN_PASSWORD"), "got: {msg}");
        assert!(msg.contains("'nav'"), "must name the backend, got: {msg}");
    }

    // Partial static creds are still a misconfiguration: exactly one field
    // present can neither sign alone nor fall back to the env identity.
    #[test]
    fn static_partial_creds_still_error() {
        let config = base_config(
            r#"auth_mode = "static"
username = "bob""#,
            "[auth]\n",
        );
        let msg = config.validate_auth().unwrap_err();
        assert!(msg.contains("missing username or password"), "got: {msg}");
    }

    #[test]
    fn unknown_auth_mode_is_rejected() {
        let config = base_config(
            r#"auth_mode = "magic""#,
            r#"[auth]
[auth.relay]
url = "http://navidrome:4533"
"#,
        );
        let msg = config.validate_auth().unwrap_err();
        assert!(msg.contains("unknown auth_mode 'magic'"), "got: {msg}");
        assert!(msg.contains("static"), "expected-modes hint must not mention retired modes, got: {msg}");
    }

    #[test]
    fn default_mode_is_passthrough() {
        // No auth_mode at all: defaults to passthrough, so relay is required.
        let config = base_config("", "[auth]\n");
        let msg = config.validate_auth().unwrap_err();
        assert!(msg.contains("[auth.relay]"), "got: {msg}");
    }

    fn scoring_config(scoring_toml: &str) -> Config {
        let raw = format!(
            r#"
[server]
host = "127.0.0.1"
port = 4533
[auth]
[[backends]]
name = "nav"
url = "http://navidrome:4533"
weight = 15
[[backends]]
name = "yt"
url = "http://fiesta-yt:8080"
weight = 5
{scoring_toml}
"#
        );
        Figment::new().merge(Toml::string(&raw)).extract().unwrap()
    }

    #[test]
    fn scoring_defaults_when_section_absent() {
        let config = scoring_config("");
        let resolved = config.scoring.resolve();
        assert_eq!(resolved.rrf_k, 10.0);
        assert_eq!(resolved.text_bridge_div, 10.0);
        assert_eq!(resolved.similarity_floor, 0.5);
        assert_eq!(resolved.fuzzy_mult, 0.9);
        assert_eq!(resolved.title_mult, 1.0);
        assert_eq!(resolved.artist_mult, 0.8);
        assert_eq!(resolved.album_mult, 0.5);
        assert_eq!(resolved.proximity_decay, 0.85);
        assert_eq!(resolved.cover_sink, 0.8);
        assert_eq!(resolved.cover_cap_fraction, 0.95);
        assert_eq!(resolved.artist_card_inherit, 0.6);
        assert_eq!(resolved.token_score, 1.0);
        assert_eq!(resolved.pair_cap_per_field, 3);
        assert!(resolved.max_weight.is_none());
    }

    #[test]
    fn scoring_override_each_key() {
        let config = scoring_config("[scoring]\nrrf_k = 5\ntext_bridge_div = 20\n");
        let resolved = config.scoring.resolve();
        assert_eq!(resolved.rrf_k, 5.0);
        assert_eq!(resolved.text_bridge_div, 20.0);
    }

    #[test]
    fn scoring_unknown_key_rejected() {
        let raw = r#"
[server]
host = "127.0.0.1"
port = 4533
[auth]
[[backends]]
name = "nav"
url = "http://navidrome:4533"
[scoring]
not_a_real_key = 1
"#;
        let result: Result<Config, _> = Figment::new().merge(Toml::string(raw)).extract();
        assert!(result.is_err(), "unknown scoring key must fail load");
    }

    #[test]
    fn scoring_multiplier_out_of_range_rejected() {
        let config = scoring_config("[scoring]\nproximity_decay = 2.0\n");
        let resolved = config.scoring.resolve();
        let msg = validate_scoring(&resolved).unwrap_err();
        assert!(msg.contains("proximity_decay"), "got: {msg}");
    }

    #[test]
    fn search_sorted_by_default_none() {
        let config = scoring_config("");
        assert!(matches!(
            config.backends[0].sort_expectation().unwrap(),
            SortExpectation::None
        ));
    }

    #[test]
    fn search_sorted_by_relevance_accepted() {
        let config = scoring_config(
            "[[backends]]\nname = 'dz'\nurl = 'http://fiesta-dz:8080'\nsearch_sorted_by = 'relevance'\n",
        );
        let dz = config.backends.iter().find(|b| b.name == "dz").unwrap();
        assert!(matches!(
            dz.sort_expectation().unwrap(),
            SortExpectation::Relevance
        ));
    }

    // RED (written before implementation, fix round 2): the knob marks
    // DOWNLOADERS; the scan TARGETS (non-knob static backends) must
    // carry the env creds whenever a downloader exists. A downloader with no
    // static backend has no target — also invalid.

    fn overlay_config(backends_toml: &str) -> Config {
        let raw = format!(
            r#"
[server]
host = "127.0.0.1"
port = 4533
[auth]
[auth.relay]
url = "http://navidrome:4533"
{backends_toml}
"#
        );
        Figment::new().merge(Toml::string(&raw)).extract().unwrap()
    }

    /// Serializes tests that read or mutate the scan-admin env vars: cargo
    /// runs tests in parallel and std::env is process-global, so an env-
    /// setting test racing an env-expecting-unset test flips results.
    /// Shared with main.rs's auth_mode tests (one lock for the whole binary).
    pub(crate) static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn knob_without_env_vars_fails_on_scan_target() {
        let _env_guard = ENV_LOCK.lock().unwrap();
        // Hermetic: whatever the dev shell exports must not leak into this test.
        let saved_user = std::env::var(ADMIN_USER_ENV).ok();
        let saved_pass = std::env::var(ADMIN_PASSWORD_ENV).ok();
        std::env::remove_var(ADMIN_USER_ENV);
        std::env::remove_var(ADMIN_PASSWORD_ENV);
        let config = overlay_config(
            r#"[[backends]]
name = "navidrome"
url = "http://navidrome:4533"
auth_mode = "static"
username = "fugue-internal"
password = "svc"
[[backends]]
name = "fiesta-dz"
url = "http://fiesta-dz:8080"
navidrome_instance = true
"#,
        );
        assert!(config.backends[1].is_navidrome_instance());
        assert!(config.backends[0].is_scan_target());
        assert!(!config.backends[1].is_scan_target());
        let msg = config.validate_auth().unwrap_err();
        if let Some(u) = saved_user {
            std::env::set_var(ADMIN_USER_ENV, u);
        }
        if let Some(p) = saved_pass {
            std::env::set_var(ADMIN_PASSWORD_ENV, p);
        }
        assert!(msg.contains("NAVIDROME_ADMIN_USER"), "got: {msg}");
        assert!(msg.contains("NAVIDROME_ADMIN_PASSWORD"), "got: {msg}");
        assert!(msg.contains("'navidrome'"), "must name the target, got: {msg}");
    }

    #[test]
    fn knob_without_any_scan_target_fails() {
        let config = overlay_config(
            r#"[[backends]]
name = "fiesta-dz"
url = "http://fiesta-dz:8080"
navidrome_instance = true
"#,
        );
        let msg = config.validate_auth().unwrap_err();
        assert!(
            msg.contains("scan target"),
            "must explain no navidrome instance exists, got: {msg}"
        );
    }

    #[test]
    fn knob_defaults_false_without_env_vars() {
        let config = base_config("", "[auth]\n[auth.relay]\nurl = 'http://x'");
        assert!(!config.backends[0].is_navidrome_instance());
        assert_eq!(config.validate_auth(), Ok(()));
    }

    #[test]
    fn knob_false_also_valid_without_env_vars() {
        let config = base_config(
            "navidrome_instance = false",
            "[auth]\n[auth.relay]\nurl = 'http://x'",
        );
        assert!(!config.backends[0].is_navidrome_instance());
        assert_eq!(config.validate_auth(), Ok(()));
    }

    #[test]
    fn knob_downloader_with_target_missing_both_env_vars_names_them() {
        let _env_guard = ENV_LOCK.lock().unwrap();
        // Hermetic: whatever the dev shell exports must not leak into this test.
        let saved_user = std::env::var(ADMIN_USER_ENV).ok();
        let saved_pass = std::env::var(ADMIN_PASSWORD_ENV).ok();
        std::env::remove_var(ADMIN_USER_ENV);
        std::env::remove_var(ADMIN_PASSWORD_ENV);
        let config = overlay_config(
            r#"[[backends]]
name = "nav"
url = "http://navidrome:4533"
auth_mode = "static"
username = "fugue-internal"
password = "svc"
[[backends]]
name = "fiesta-dz"
url = "http://fiesta-dz:8080"
navidrome_instance = true
"#,
        );
        let msg = config.validate_auth().unwrap_err();
        if let Some(u) = saved_user {
            std::env::set_var(ADMIN_USER_ENV, u);
        }
        if let Some(p) = saved_pass {
            std::env::set_var(ADMIN_PASSWORD_ENV, p);
        }
        assert!(msg.contains("NAVIDROME_ADMIN_USER"), "got: {msg}");
        assert!(msg.contains("NAVIDROME_ADMIN_PASSWORD"), "got: {msg}");
        assert!(msg.contains("'nav'"), "must name the scan target, got: {msg}");
    }

    // RED (written before implementation, fix round 3): navidrome_admin_creds
    // short-circuited to Ok(("", "")) for scan targets (the old bool meant
    // "is a navidrome_instance", false for them), so startScan went out with
    // EMPTY creds ("missing parameter: 'u'"). It must return the env creds.
    #[test]
    fn scan_target_admin_creds_return_env_values_not_empty() {
        let _env_guard = ENV_LOCK.lock().unwrap();
        // Hermetic: whatever the dev shell exports must not leak into this test.
        let saved_user = std::env::var(ADMIN_USER_ENV).ok();
        let saved_pass = std::env::var(ADMIN_PASSWORD_ENV).ok();
        std::env::set_var(ADMIN_USER_ENV, "scan-admin-user");
        std::env::set_var(ADMIN_PASSWORD_ENV, "scan-admin-password");
        let config = overlay_config(
            r#"[[backends]]
name = "nav"
url = "http://navidrome:4533"
auth_mode = "static"
username = "fugue-internal"
password = "svc"
[[backends]]
name = "fiesta-dz"
url = "http://fiesta-dz:8080"
navidrome_instance = true
"#,
        );
        let creds = config.backends[0].navidrome_admin_creds();
        if let Some(u) = saved_user {
            std::env::set_var(ADMIN_USER_ENV, u);
        } else {
            std::env::remove_var(ADMIN_USER_ENV);
        }
        if let Some(p) = saved_pass {
            std::env::set_var(ADMIN_PASSWORD_ENV, p);
        } else {
            std::env::remove_var(ADMIN_PASSWORD_ENV);
        }
        let creds = creds.unwrap();
        assert_eq!(
            creds,
            ("scan-admin-user".into(), "scan-admin-password".into()),
            "scan target must get the env creds, not the empty short-circuit"
        );
    }

    #[test]
    fn navidrome_instance_missing_one_env_var_names_only_it() {
        // Only the missing var is named; the present one is consumed.
        let msg = check_navidrome_admin_creds("nav", true, Some("u".into()), None).unwrap_err();
        assert!(msg.contains("NAVIDROME_ADMIN_PASSWORD"), "got: {msg}");
        assert!(!msg.contains("NAVIDROME_ADMIN_USER"), "got: {msg}");
    }

    #[test]
    fn navidrome_instance_with_both_creds_is_valid() {
        let creds = check_navidrome_admin_creds(
            "nav",
            true,
            Some("u".into()),
            Some("p".into()),
        )
        .unwrap();
        assert_eq!(creds, ("u".into(), "p".into()));
    }

    #[test]
    fn blank_env_var_counts_as_missing() {
        // env_nonempty filters blanks before the rule sees them; a blank var
        // must be treated as unset, not as a credential.
        let user = env_nonempty_like("  ");
        let msg = check_navidrome_admin_creds("nav", true, user, Some("p".into())).unwrap_err();
        assert!(msg.contains("NAVIDROME_ADMIN_USER"), "got: {msg}");
    }

    fn env_nonempty_like(value: &str) -> Option<String> {
        Some(value.to_string()).filter(|v| !v.trim().is_empty())
    }

    #[test]
    fn search_sorted_by_invalid_rejected() {
        let config = scoring_config(
            "[[backends]]\nname = 'dz'\nurl = 'http://fiesta-dz:8080'\nsearch_sorted_by = 'yes'\n",
        );
        let dz = config.backends.iter().find(|b| b.name == "dz").unwrap();
        let msg = dz.sort_expectation().unwrap_err();
        assert!(
            msg.contains("dz"),
            "error must name the backend, got: {msg}"
        );
    }
}
