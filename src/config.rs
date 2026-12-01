//! Persistent CLI configuration: the API base URL and stored credentials.
//!
//! Lives at `$TCGLENSE_CONFIG`, else `<config-dir>/tcglense/config.json`
//! (`~/.config/tcglense/config.json` on Linux). The file may hold a long-lived
//! credential (a session refresh token or an API key), so it is written `0600`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::models::User;

/// The production TCGLense origin. Override for a self-host or local dev with
/// `--url` / `TCGLENSE_URL`, or persist one with `tcglense config url <URL>`.
pub const DEFAULT_BASE_URL: &str = "https://tcglense.com";

/// Stored credential, tagged by `kind` on the wire:
///
/// - `session` — the browser sign-in path (the loopback + PKCE web flow → a
///   short-lived access token plus the opaque refresh token captured from the
///   `tcglense_refresh` cookie). The full-access credential.
/// - `api_key` — a `tcgl_` programmatic key.
/// - `oauth` — a delegated OAuth 2.1 grant (`tcglense login --oauth`): a `tcgo_`
///   access token plus a rotating `tcgr_` refresh token, scoped `read` or
///   `read write`, revocable from the profile's "Connected apps". See
///   [`crate::oauth`].
///
/// `Debug` is hand-written so a stray `{:?}` can never print a secret.
// `Auth::OAuth` reads better than any rename that dodges the "ends with the
// enum's name" lint.
#[allow(clippy::enum_variant_names)]
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Auth {
    ApiKey {
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
    },
    Session {
        access_token: String,
        refresh_token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user: Option<User>,
    },
    #[serde(rename = "oauth")]
    OAuth {
        access_token: String,
        refresh_token: String,
        /// The dynamically registered public client (`tcgc_…`) the grant belongs to.
        client_id: String,
        /// The granted scope as the token endpoint reported it (`read` or
        /// `read write`) — possibly narrower than what was requested.
        scope: String,
        /// Where to refresh / revoke, captured from discovery at login so neither
        /// needs another round-trip. Re-validated against the configured base URL's
        /// origin before every use ([`crate::oauth::check_same_origin`]).
        token_endpoint: String,
        revocation_endpoint: String,
        /// When the access token expires (Unix seconds), for a proactive refresh.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<i64>,
    },
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Auth::ApiKey { scope, .. } => f
                .debug_struct("ApiKey")
                .field("key", &"<redacted>")
                .field("scope", scope)
                .finish(),
            Auth::Session { user, .. } => f
                .debug_struct("Session")
                .field("access_token", &"<redacted>")
                .field("refresh_token", &"<redacted>")
                .field("user", &user.as_ref().map(|u| &u.email))
                .finish(),
            Auth::OAuth {
                client_id,
                scope,
                token_endpoint,
                revocation_endpoint,
                expires_at,
                ..
            } => f
                .debug_struct("OAuth")
                .field("access_token", &"<redacted>")
                .field("refresh_token", &"<redacted>")
                .field("client_id", client_id)
                .field("scope", scope)
                .field("token_endpoint", token_endpoint)
                .field("revocation_endpoint", revocation_endpoint)
                .field("expires_at", expires_at)
                .finish(),
        }
    }
}

impl Auth {
    /// The bearer credential to present as `Authorization: Bearer <token>`.
    pub fn bearer(&self) -> &str {
        match self {
            Auth::ApiKey { key, .. } => key,
            Auth::Session { access_token, .. } | Auth::OAuth { access_token, .. } => access_token,
        }
    }

    /// A short human label for `status`/`config show` output. Never includes a
    /// token beyond an API key's non-secret `tcgl_` prefix.
    pub fn describe(&self) -> String {
        match self {
            Auth::ApiKey { key, scope } => {
                let prefix: String = key.chars().take(13).collect();
                match scope {
                    Some(s) => format!("API key {prefix}… ({s})"),
                    None => format!("API key {prefix}…"),
                }
            }
            Auth::Session { user, .. } => match user {
                Some(u) => format!("session as {}", u.email),
                None => "session".to_string(),
            },
            Auth::OAuth { scope, .. } => format!("OAuth, {}", oauth_access_label(scope)),
        }
    }

    /// A copy safe to print (`config show --json`): every secret replaced.
    pub fn redacted(&self) -> Auth {
        const R: &str = "<redacted>";
        match self.clone() {
            Auth::ApiKey { key, scope } => Auth::ApiKey {
                key: format!("{}…", key.chars().take(13).collect::<String>()),
                scope,
            },
            Auth::Session { user, .. } => Auth::Session {
                access_token: R.into(),
                refresh_token: R.into(),
                user,
            },
            Auth::OAuth {
                client_id,
                scope,
                token_endpoint,
                revocation_endpoint,
                expires_at,
                ..
            } => Auth::OAuth {
                access_token: R.into(),
                refresh_token: R.into(),
                client_id,
                scope,
                token_endpoint,
                revocation_endpoint,
                expires_at,
            },
        }
    }
}

/// Whether an OAuth scope string (space-delimited) includes `write`.
pub fn oauth_scope_can_write(scope: &str) -> bool {
    scope.split_whitespace().any(|s| s == "write")
}

/// "read-only" / "read and modify" — how a granted OAuth scope is described.
pub fn oauth_access_label(scope: &str) -> &'static str {
    if oauth_scope_can_write(scope) {
        "read and modify"
    } else {
        "read-only"
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<Auth>,
}

impl Config {
    /// Resolve the config file path from an explicit override, `$TCGLENSE_CONFIG`,
    /// or the platform config directory.
    pub fn resolve_path(explicit: Option<PathBuf>) -> Result<PathBuf> {
        if let Some(p) = explicit {
            return Ok(p);
        }
        if let Ok(env) = std::env::var("TCGLENSE_CONFIG")
            && !env.is_empty()
        {
            return Ok(PathBuf::from(env));
        }
        let dir = dirs::config_dir()
            .context("could not determine a config directory; set TCGLENSE_CONFIG")?;
        Ok(dir.join("tcglense").join("config.json"))
    }

    /// Load the config from `path`, returning defaults when the file is absent.
    pub fn load(path: &Path) -> Result<Config> {
        match std::fs::read(path) {
            Ok(bytes) => {
                let cfg = serde_json::from_slice(&bytes)
                    .with_context(|| format!("parsing config at {}", path.display()))?;
                Ok(cfg)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("reading config at {}", path.display())),
        }
    }

    /// Persist the config to `path` (creating parent dirs), durably and atomically:
    /// the JSON goes to a sibling temp file (created owner-only on Unix, since it
    /// may hold a credential), is fsynced, then renamed over the target. A crash
    /// or a concurrent reader therefore sees either the old file or the new one,
    /// never a torn write — which matters for a rotated OAuth refresh token, whose
    /// predecessor is already spent server-side.
    pub fn save(&self, path: &Path) -> Result<()> {
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
        if let Some(parent) = parent {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating config dir {}", parent.display()))?;
        }
        let json = serde_json::to_vec_pretty(self)?;
        let file_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "config.json".into());
        let tmp = path.with_file_name(format!(".{file_name}.tmp.{}", std::process::id()));
        let result = write_synced(&tmp, &json).and_then(|()| {
            std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
        });
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result.with_context(|| format!("writing config at {}", path.display()))?;
        restrict_permissions(path);
        sync_dir(parent);
        Ok(())
    }
}

/// Create `path` fresh (owner-only on Unix), write `bytes` and fsync it.
fn write_synced(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    restrict_permissions(path);
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

/// Fsync the directory so the rename itself is durable (best effort; Unix only).
#[cfg(unix)]
fn sync_dir(dir: Option<&Path>) {
    let dir = dir.unwrap_or(Path::new("."));
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: Option<&Path>) {}

#[cfg(unix)]
fn restrict_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_round_trips_through_json() {
        let cfg = Config {
            base_url: Some("https://example.com".into()),
            auth: Some(Auth::ApiKey {
                key: "tcgl_abc123".into(),
                scope: Some("read_write".into()),
            }),
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let back: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(back.base_url.as_deref(), Some("https://example.com"));
        match back.auth {
            Some(Auth::ApiKey { key, scope }) => {
                assert_eq!(key, "tcgl_abc123");
                assert_eq!(scope.as_deref(), Some("read_write"));
            }
            _ => panic!("expected an ApiKey credential"),
        }
    }

    #[test]
    fn session_auth_serializes_with_kind_tag() {
        let auth = Auth::Session {
            access_token: "at".into(),
            refresh_token: "rt".into(),
            user: None,
        };
        let json = serde_json::to_string(&auth).unwrap();
        assert!(json.contains("\"kind\":\"session\""), "got {json}");
        assert_eq!(auth.bearer(), "at");
    }

    #[test]
    fn empty_config_defaults_when_file_absent() {
        let path = std::path::Path::new("/nonexistent/tcglense/does-not-exist.json");
        let cfg = Config::load(path).unwrap();
        assert!(cfg.base_url.is_none());
        assert!(cfg.auth.is_none());
    }

    fn oauth_auth() -> Auth {
        Auth::OAuth {
            access_token: "tcgo_access".into(),
            refresh_token: "tcgr_refresh".into(),
            client_id: "tcgc_client".into(),
            scope: "read".into(),
            token_endpoint: "https://example.com/api/oauth/token".into(),
            revocation_endpoint: "https://example.com/api/oauth/revoke".into(),
            expires_at: Some(1_700_000_000),
        }
    }

    #[test]
    fn oauth_auth_round_trips_with_kind_tag() {
        let cfg = Config {
            base_url: Some("https://example.com".into()),
            auth: Some(oauth_auth()),
        };
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"kind\":\"oauth\""), "got {json}");
        let back: Config = serde_json::from_str(&json).unwrap();
        match back.auth {
            Some(Auth::OAuth {
                access_token,
                refresh_token,
                client_id,
                scope,
                token_endpoint,
                revocation_endpoint,
                expires_at,
            }) => {
                assert_eq!(access_token, "tcgo_access");
                assert_eq!(refresh_token, "tcgr_refresh");
                assert_eq!(client_id, "tcgc_client");
                assert_eq!(scope, "read");
                assert_eq!(token_endpoint, "https://example.com/api/oauth/token");
                assert_eq!(revocation_endpoint, "https://example.com/api/oauth/revoke");
                assert_eq!(expires_at, Some(1_700_000_000));
            }
            other => panic!("expected an OAuth credential, got {other:?}"),
        }
    }

    #[test]
    fn existing_configs_still_parse() {
        // Configs written by earlier releases, byte-for-byte shapes.
        let session = r#"{
  "base_url": "https://tcglense.com",
  "auth": {
    "kind": "session",
    "access_token": "eyJ.at",
    "refresh_token": "rt"
  }
}"#;
        let cfg: Config = serde_json::from_str(session).unwrap();
        assert!(matches!(cfg.auth, Some(Auth::Session { .. })));
        let key = r#"{"auth":{"kind":"api_key","key":"tcgl_abc"}}"#;
        let cfg: Config = serde_json::from_str(key).unwrap();
        assert!(matches!(cfg.auth, Some(Auth::ApiKey { scope: None, .. })));
        let cfg: Config = serde_json::from_str("{}").unwrap();
        assert!(cfg.auth.is_none() && cfg.base_url.is_none());
    }

    #[test]
    fn oauth_without_expiry_parses() {
        let json = r#"{"kind":"oauth","access_token":"a","refresh_token":"r","client_id":"c",
            "scope":"read write","token_endpoint":"t","revocation_endpoint":"v"}"#;
        let auth: Auth = serde_json::from_str(json).unwrap();
        assert!(matches!(
            auth,
            Auth::OAuth {
                expires_at: None,
                ..
            }
        ));
    }

    #[test]
    fn oauth_describe_reports_granted_access() {
        assert_eq!(oauth_auth().describe(), "OAuth, read-only");
        let mut rw = oauth_auth();
        if let Auth::OAuth { scope, .. } = &mut rw {
            *scope = "read write".into();
        }
        assert_eq!(rw.describe(), "OAuth, read and modify");
    }

    #[test]
    fn debug_and_redacted_never_show_secrets() {
        let auth = oauth_auth();
        let dbg = format!("{auth:?}");
        assert!(
            !dbg.contains("tcgo_access") && !dbg.contains("tcgr_refresh"),
            "{dbg}"
        );
        let json = serde_json::to_string(&auth.redacted()).unwrap();
        assert!(
            !json.contains("tcgo_access") && !json.contains("tcgr_refresh"),
            "{json}"
        );
        let session = Auth::Session {
            access_token: "secret-at".into(),
            refresh_token: "secret-rt".into(),
            user: None,
        };
        let json = serde_json::to_string(&session.redacted()).unwrap();
        assert!(!json.contains("secret-"), "{json}");
        assert!(!format!("{session:?}").contains("secret-"));
        let key = Auth::ApiKey {
            key: "tcgl_0123456789abcdef".into(),
            scope: None,
        };
        let json = serde_json::to_string(&key.redacted()).unwrap();
        assert!(!json.contains("abcdef"), "{json}");
    }

    #[test]
    fn save_is_atomic_and_owner_only() {
        let dir = std::env::temp_dir().join(format!("tcglense-cfg-test-{}", std::process::id()));
        let path = dir.join("config.json");
        let cfg = Config {
            base_url: None,
            auth: Some(oauth_auth()),
        };
        cfg.save(&path).unwrap();
        cfg.save(&path).unwrap(); // overwrite in place
        let back = Config::load(&path).unwrap();
        assert!(matches!(back.auth, Some(Auth::OAuth { .. })));
        // No temp file left behind.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name() != "config.json")
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
