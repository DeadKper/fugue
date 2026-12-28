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
    /// backend per request. `static`: sign with the backend's own creds.
    /// `internal`: sign with the shared [auth.internal] service identity.
    #[serde(default)]
    pub auth_mode: Option<String>,
    #[serde(default)]
    pub weight: i32,
    /// `bandcamp` forces the Bandcamp accommodations. `none` disables
    /// auto-detection. Unset detects `bandcamp.com`.
    #[serde(default)]
    pub quirks: Option<String>,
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
    /// Shared service identity for internal callers (cache refresh, health
    /// probe, `fugue check`).
    #[serde(default)]
    pub internal: Option<UserCredential>,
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
    /// Passthrough backends need a relay URL; static backends need creds;
    /// internal backends need [auth.internal]; unknown modes are errors.
    pub fn validate_auth(&self) -> Result<(), String> {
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
                    if bc.username.is_none() || bc.password.is_none() {
                        return Err(format!(
                            "backend '{}' has auth_mode=static but is missing username or password",
                            bc.name
                        ));
                    }
                }
                "internal" => {
                    let internal = self.auth.internal.as_ref();
                    let ok = internal.is_some_and(|i| !i.username.is_empty() && !i.password.is_empty());
                    if !ok {
                        return Err(format!(
                            "backend '{}' has auth_mode=internal but [auth.internal] username/password is missing",
                            bc.name
                        ));
                    }
                }
                other => {
                    return Err(format!(
                        "backend '{}' has unknown auth_mode '{}' (expected passthrough | static | internal)",
                        bc.name, other
                    ));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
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
        let config = base_config(
            r#"auth_mode = "passthrough""#,
            "[auth]\n",
        );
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
"#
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
"#
        );
        let msg = config.validate_auth().unwrap_err();
        assert!(msg.contains("passthrough but also username/password"), "got: {msg}");
    }

    #[test]
    fn static_requires_creds() {
        let config = base_config(
            r#"auth_mode = "static""#,
            "[auth]\n",
        );
        assert_eq!(
            config.validate_auth(),
            Err("backend 'nav' has auth_mode=static but is missing username or password".into()),
        );
    }

    #[test]
    fn internal_requires_auth_internal() {
        let config = base_config(
            r#"auth_mode = "internal""#,
            r#"[auth]
[auth.relay]
url = "http://navidrome:4533"
"#
        );
        let msg = config.validate_auth().unwrap_err();
        assert!(msg.contains("[auth.internal]"), "got: {msg}");
    }

    #[test]
    fn internal_with_auth_internal_is_valid() {
        let config = base_config(
            r#"auth_mode = "internal""#,
            r#"[auth]
[auth.relay]
url = "http://navidrome:4533"
[auth.internal]
username = "fugue-internal"
password = "svc""#,
        );
        assert_eq!(config.validate_auth(), Ok(()));
    }

    #[test]
    fn unknown_auth_mode_is_rejected() {
        let config = base_config(
            r#"auth_mode = "magic""#,
            r#"[auth]
[auth.relay]
url = "http://navidrome:4533"
"#
        );
        let msg = config.validate_auth().unwrap_err();
        assert!(msg.contains("unknown auth_mode 'magic'"), "got: {msg}");
    }

    #[test]
    fn default_mode_is_passthrough() {
        // No auth_mode at all: defaults to passthrough, so relay is required.
        let config = base_config("", "[auth]\n");
        let msg = config.validate_auth().unwrap_err();
        assert!(msg.contains("[auth.relay]"), "got: {msg}");
    }
}
