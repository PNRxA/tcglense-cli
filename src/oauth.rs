//! OAuth 2.1 sign-in (`tcglense login`, the default; `--oauth` requires it): the protocol steps against the
//! server's authorization server — discovery (RFC 8414), dynamic client
//! registration (RFC 7591), the authorization URL, the PKCE code exchange, refresh
//! and revocation (RFC 7009) — plus the small pure rules the client applies to a
//! stored grant (same-origin checks, proactive-refresh timing, and how a lost
//! concurrent refresh race is told apart from a dead grant).
//!
//! The browser half (loopback listener, PKCE secrets, callback validation incl.
//! `iss`) is shared with the site sign-in in [`crate::weblogin`]. Using the token
//! (bearer injection, refresh-on-401, persisting the rotated pair) lives in
//! [`crate::client`].
//!
//! The resulting credential is delegated: it works on the REST routes an API key
//! works on (a `read` grant gets `403` on writes) and never on session-only routes.
//! Every token request names `resource={base}/api` — tokens are bound to one
//! resource, and a server that also runs an MCP endpoint would otherwise issue a
//! token the REST API rejects.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use reqwest::StatusCode;
use serde::Deserialize;

use crate::config::Auth;

/// The scope requested by default: read and modify.
pub const SCOPE_READ_WRITE: &str = "read write";
/// The scope requested with `--read-only`.
pub const SCOPE_READ: &str = "read";

/// Refresh proactively when the access token has less than this left.
const EXPIRY_MARGIN_SECS: i64 = 60;

/// Shown when discovery finds no metadata document: OAuth is opt-in for
/// self-hosters, and older servers lack it entirely. `why` says what came back.
pub fn oauth_disabled(why: &str) -> String {
    format!(
        "OAuth is not enabled on this server (its /.well-known/oauth-authorization-server \
         document {why}). Sign in with `tcglense login --session` instead, or ask the \
         server's operator to set OAUTH_ENABLED=true."
    )
}

/// The HTTP client for OAuth protocol requests (discovery, registration, token,
/// revocation). It follows **no** redirects — a redirected token or revocation
/// POST would re-send its form body (refresh token, code + PKCE verifier) to
/// wherever `Location` points, past every same-origin check — and every caller
/// treats a `3xx` as an error ([`refuse_redirect`]).
pub fn protocol_client(builder: reqwest::ClientBuilder) -> reqwest::Result<reqwest::Client> {
    builder.redirect(reqwest::redirect::Policy::none()).build()
}

/// The error for an OAuth endpoint that answered with a redirect.
fn refuse_redirect(what: &str, url: &str, resp: &reqwest::Response) -> anyhow::Error {
    let location = resp
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(|l| format!(" to {}", sanitize(l)))
        .unwrap_or_default();
    anyhow!(
        "the OAuth {what} at {url} answered with a redirect ({}{location}); refusing to \
         follow it. Point the CLI at the server's exact public origin (`tcglense config url …`).",
        resp.status().as_u16()
    )
}

/// The authorization-server metadata (the fields the CLI uses).
#[derive(Debug, Clone, Deserialize)]
pub struct Metadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default)]
    pub registration_endpoint: Option<String>,
    #[serde(default)]
    pub revocation_endpoint: Option<String>,
    #[serde(default)]
    pub code_challenge_methods_supported: Vec<String>,
}

impl Metadata {
    pub fn registration_endpoint(&self) -> &str {
        self.registration_endpoint.as_deref().unwrap_or_default()
    }
    pub fn revocation_endpoint(&self) -> &str {
        self.revocation_endpoint.as_deref().unwrap_or_default()
    }
}

/// The REST API resource every token is requested for: `{base}/api`.
pub fn resource_url(base_url: &str) -> String {
    format!("{}/api", base_url.trim_end_matches('/'))
}

/// Why discovery produced no usable metadata.
#[derive(Debug)]
pub enum DiscoveryError {
    /// The server does not offer OAuth: the metadata document is missing (`404`),
    /// or a successful response is not OAuth metadata (a server that also serves
    /// the web app answers unknown paths with its `index.html` and a `200`).
    NotEnabled(String),
    /// Anything else: unreachable, a `5xx` / other error status, a redirect, or a
    /// metadata document that doesn't describe this server.
    Failed(anyhow::Error),
}

impl std::fmt::Display for DiscoveryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DiscoveryError::NotEnabled(m) => write!(f, "{m}"),
            DiscoveryError::Failed(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for DiscoveryError {}

/// `GET {base}/.well-known/oauth-authorization-server`, validated against `base`.
pub async fn discover(http: &reqwest::Client, base_url: &str) -> Result<Metadata, DiscoveryError> {
    use DiscoveryError::{Failed, NotEnabled};
    let base = base_url.trim_end_matches('/');
    let url = format!("{base}/.well-known/oauth-authorization-server");
    let resp = http
        .get(&url)
        .send()
        .await
        .with_context(|| format!("could not reach {base} for OAuth discovery"))
        .map_err(Failed)?;
    let status = resp.status();
    if status.is_redirection() {
        return Err(Failed(refuse_redirect("discovery document", &url, &resp)));
    }
    if status == StatusCode::NOT_FOUND {
        return Err(NotEnabled(oauth_disabled("is missing")));
    }
    if !status.is_success() {
        return Err(Failed(anyhow!(
            "OAuth discovery at {base} failed ({})",
            status.as_u16()
        )));
    }
    // A server without OAuth that also serves the web app (the combined image's
    // `WEB_ROOT`) answers every unknown path with the SPA's `index.html` and a
    // `200` — so "not JSON" means "not enabled", just like a 404.
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !content_type.contains("json") {
        let got = if content_type.contains("html") {
            "a web page".to_string()
        } else if content_type.is_empty() {
            "a document of no stated type".to_string()
        } else {
            format!("`{}`", sanitize(&content_type))
        };
        return Err(NotEnabled(oauth_disabled(&format!(
            "is not there: the server answered with {got} instead"
        ))));
    }
    let bytes = resp
        .bytes()
        .await
        .with_context(|| format!("could not read the OAuth discovery document from {base}"))
        .map_err(Failed)?;
    let meta: Metadata = serde_json::from_slice(&bytes)
        .map_err(|_| NotEnabled(oauth_disabled("is not valid OAuth metadata")))?;
    validate_metadata(base, &meta).map_err(Failed)?;
    Ok(meta)
}

/// The discovered document must describe *this* server: its `issuer` equals the
/// base URL (trailing-slash-insensitive), every endpoint is on the same origin, the
/// registration and revocation endpoints exist, and S256 PKCE is supported.
pub fn validate_metadata(base_url: &str, meta: &Metadata) -> Result<()> {
    let base = base_url.trim_end_matches('/');
    if meta.issuer.trim_end_matches('/') != base {
        bail!(
            "the server's OAuth issuer ({}) does not match the URL the CLI uses ({base}); \
             refusing to sign in. Point the CLI at the issuer's URL (`tcglense config url …`).",
            meta.issuer
        );
    }
    let registration = meta
        .registration_endpoint
        .as_deref()
        .ok_or_else(|| anyhow!("the server's OAuth metadata has no registration_endpoint"))?;
    let revocation = meta
        .revocation_endpoint
        .as_deref()
        .ok_or_else(|| anyhow!("the server's OAuth metadata has no revocation_endpoint"))?;
    for (name, endpoint) in [
        (
            "authorization_endpoint",
            meta.authorization_endpoint.as_str(),
        ),
        ("token_endpoint", meta.token_endpoint.as_str()),
        ("registration_endpoint", registration),
        ("revocation_endpoint", revocation),
    ] {
        check_same_origin(base, endpoint).with_context(|| format!("OAuth {name}"))?;
    }
    if !meta.code_challenge_methods_supported.is_empty()
        && !meta
            .code_challenge_methods_supported
            .iter()
            .any(|m| m == "S256")
    {
        bail!("the server's OAuth metadata does not offer S256 PKCE");
    }
    Ok(())
}

/// Refuse an endpoint that is not on `base_url`'s origin (scheme, host and port).
/// Run on discovery and again before every use of a stored endpoint, so a stale or
/// hand-edited config can never send a refresh token to another host.
pub fn check_same_origin(base_url: &str, endpoint: &str) -> Result<()> {
    let base = reqwest::Url::parse(base_url.trim_end_matches('/'))
        .with_context(|| format!("invalid base URL: {base_url}"))?;
    let url = reqwest::Url::parse(endpoint)
        .with_context(|| format!("invalid OAuth endpoint URL: {endpoint}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.origin() != base.origin() {
        bail!(
            "the OAuth endpoint {endpoint} is not on {} — refusing to use it \
             (run `tcglense login` again against this server)",
            base.origin().ascii_serialization()
        );
    }
    Ok(())
}

/// Register a public client (RFC 7591) and return its `client_id`. Loopback
/// redirect URIs match on any port, so `redirect_uri` is registered port-less.
pub async fn register(
    http: &reqwest::Client,
    meta: &Metadata,
    client_name: &str,
    redirect_uri: &str,
) -> Result<String> {
    #[derive(Deserialize)]
    struct Registered {
        client_id: String,
    }
    let resp = http
        .post(meta.registration_endpoint())
        .json(&serde_json::json!({
            "client_name": client_name,
            "redirect_uris": [redirect_uri],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
        }))
        .send()
        .await
        .context("OAuth client registration request failed")?;
    if resp.status().is_redirection() {
        return Err(refuse_redirect(
            "registration endpoint",
            meta.registration_endpoint(),
            &resp,
        ));
    }
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let err = OAuthErrorBody::read(resp).await;
        bail!("OAuth client registration was refused ({status}): {err}");
    }
    let reg: Registered = resp
        .json()
        .await
        .context("could not read the OAuth client registration response")?;
    Ok(reg.client_id)
}

/// The authorization request the browser is sent to.
pub struct AuthorizeRequest<'a> {
    pub client_id: &'a str,
    pub redirect_uri: &'a str,
    pub scope: &'a str,
    pub state: &'a str,
    pub code_challenge: &'a str,
    pub resource: &'a str,
}

/// `{authorization_endpoint}?response_type=code&…&code_challenge_method=S256&resource=…`.
pub fn authorize_url(meta: &Metadata, req: &AuthorizeRequest<'_>) -> Result<String> {
    let mut url = reqwest::Url::parse(&meta.authorization_endpoint)
        .context("invalid OAuth authorization_endpoint")?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", req.client_id)
        .append_pair("redirect_uri", req.redirect_uri)
        .append_pair("scope", req.scope)
        .append_pair("state", req.state)
        .append_pair("code_challenge", req.code_challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("resource", req.resource);
    Ok(url.to_string())
}

/// A successful token-endpoint response. `Debug` is redacted.
#[derive(Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub token_type: Option<String>,
    #[serde(default)]
    pub expires_in: Option<i64>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
}

impl std::fmt::Debug for TokenResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenResponse")
            .field("access_token", &"<redacted>")
            .field("token_type", &self.token_type)
            .field("expires_in", &self.expires_in)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("scope", &self.scope)
            .finish()
    }
}

/// Why a token request failed.
#[derive(Debug)]
pub enum TokenError {
    /// `invalid_grant` / `invalid_client`: the grant (or the client) is gone, or —
    /// on a refresh — another process may have rotated the token first.
    GrantGone(String),
    /// A definitive refusal that retrying the same request will not change: any
    /// other `4xx` (a different OAuth error, the endpoint missing because OAuth was
    /// turned off, a redirect).
    Refused(anyhow::Error),
    /// Possibly transient: transport, `429`, `5xx`, an unreadable success body.
    Other(anyhow::Error),
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TokenError::GrantGone(why) => write!(f, "{why}"),
            TokenError::Refused(e) | TokenError::Other(e) => write!(f, "{e:#}"),
        }
    }
}

/// Exchange the authorization code (+ PKCE verifier) for the first token pair.
pub async fn exchange_code(
    http: &reqwest::Client,
    token_endpoint: &str,
    client_id: &str,
    code: &str,
    redirect_uri: &str,
    verifier: &str,
    resource: &str,
) -> Result<TokenResponse, TokenError> {
    token_request(
        http,
        token_endpoint,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("code_verifier", verifier),
            ("resource", resource),
        ],
    )
    .await
}

/// Spend `refresh_token` for a new access + refresh pair (rotation).
pub async fn refresh(
    http: &reqwest::Client,
    token_endpoint: &str,
    client_id: &str,
    refresh_token: &str,
    resource: &str,
) -> Result<TokenResponse, TokenError> {
    token_request(
        http,
        token_endpoint,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
            ("resource", resource),
        ],
    )
    .await
}

async fn token_request(
    http: &reqwest::Client,
    token_endpoint: &str,
    form: &[(&str, &str)],
) -> Result<TokenResponse, TokenError> {
    let resp = http
        .post(token_endpoint)
        .form(form)
        .send()
        .await
        // reqwest errors name the URL only; the form body (with the secrets) is
        // never part of the message.
        .map_err(|e| TokenError::Other(anyhow!("OAuth token request failed: {e}")))?;
    let status = resp.status();
    if status.is_redirection() {
        return Err(TokenError::Refused(refuse_redirect(
            "token endpoint",
            token_endpoint,
            &resp,
        )));
    }
    if !status.is_success() {
        let err = OAuthErrorBody::read(resp).await;
        if status == StatusCode::BAD_REQUEST
            && matches!(err.error.as_str(), "invalid_grant" | "invalid_client")
        {
            return Err(TokenError::GrantGone(err.to_string()));
        }
        let e = anyhow!(
            "the OAuth token endpoint refused the request ({}): {err}",
            status.as_u16()
        );
        return Err(
            if status.is_client_error() && status != StatusCode::TOO_MANY_REQUESTS {
                TokenError::Refused(e)
            } else {
                TokenError::Other(e)
            },
        );
    }
    let tokens: TokenResponse = resp
        .json()
        .await
        .map_err(|e| TokenError::Other(anyhow!("could not read the OAuth token response: {e}")))?;
    if let Some(t) = &tokens.token_type
        && !t.eq_ignore_ascii_case("bearer")
    {
        return Err(TokenError::Other(anyhow!(
            "the OAuth token endpoint returned an unsupported token type ({t})"
        )));
    }
    Ok(tokens)
}

/// Revoke (RFC 7009) the grant `token` belongs to. The server answers `200` for
/// every well-formed request, so success means "nothing of this grant is live".
pub async fn revoke(
    http: &reqwest::Client,
    revocation_endpoint: &str,
    client_id: &str,
    token: &str,
) -> Result<()> {
    let resp = http
        .post(revocation_endpoint)
        .form(&[("token", token), ("client_id", client_id)])
        .send()
        .await
        .map_err(|e| anyhow!("the revocation request failed: {e}"))?;
    if resp.status().is_redirection() {
        return Err(refuse_redirect(
            "revocation endpoint",
            revocation_endpoint,
            &resp,
        ));
    }
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let err = OAuthErrorBody::read(resp).await;
        bail!("the server refused the revocation ({status}): {err}");
    }
    Ok(())
}

/// Build the stored credential from a token response. `fallback_scope` is used
/// when the server omits `scope` (it then means "as requested" / "unchanged").
pub fn auth_from_tokens(
    tokens: TokenResponse,
    client_id: &str,
    fallback_scope: &str,
    token_endpoint: &str,
    revocation_endpoint: &str,
    now: i64,
) -> Result<Auth> {
    let refresh_token = tokens
        .refresh_token
        .filter(|t| !t.is_empty())
        .ok_or_else(|| anyhow!("the OAuth token response carried no refresh token"))?;
    Ok(Auth::OAuth {
        access_token: tokens.access_token,
        refresh_token,
        client_id: client_id.to_string(),
        scope: tokens
            .scope
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| fallback_scope.to_string()),
        token_endpoint: token_endpoint.to_string(),
        revocation_endpoint: revocation_endpoint.to_string(),
        expires_at: tokens.expires_in.map(|s| now + s),
        grant_gone: None,
    })
}

/// Whether a stored access token should be refreshed before it is used.
pub fn needs_proactive_refresh(expires_at: Option<i64>, now: i64) -> bool {
    expires_at.is_some_and(|t| t - now <= EXPIRY_MARGIN_SECS)
}

/// What the config on disk says about the grant this process holds.
#[derive(Debug)]
pub enum OnDisk {
    /// Disk still holds this very grant and refresh token: nothing newer exists.
    Unchanged,
    /// Disk holds something else — the pair another process rotated, a newer
    /// login (OAuth or not), an API key, or nothing (signed out). Whatever it is,
    /// it is newer than what this process holds, so it wins.
    Superseded(Option<Auth>),
}

/// The concurrent-update rule, applied before spending a refresh token, before
/// concluding that a refused one means the grant is gone, and before persisting a
/// rotated pair. Two `tcglense` processes sharing a config can both spend the same
/// refresh token; the loser gets `invalid_grant` even though the grant is fine —
/// and another process may have replaced the credential outright (`auth key`,
/// `login`, `logout`). So compare with disk: unless it still holds the grant
/// (`client_id`) *and* the refresh token this process presented, disk is newer —
/// adopt it, never spend the stale token, never write over it.
pub fn on_disk(presented_refresh: &str, client_id: &str, disk: Option<&Auth>) -> OnDisk {
    match disk {
        Some(Auth::OAuth {
            refresh_token,
            client_id: disk_client,
            ..
        }) if refresh_token == presented_refresh && disk_client == client_id => OnDisk::Unchanged,
        other => OnDisk::Superseded(other.cloned()),
    }
}

/// The origin (`scheme://host[:port]`) of a URL, if it parses.
pub fn origin_of(url: &str) -> Option<String> {
    reqwest::Url::parse(url.trim_end_matches('/'))
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .map(|u| u.origin().ascii_serialization())
}

/// The origin an OAuth credential belongs to: the server that issued it. Its
/// endpoints were checked against the base URL's origin at login, so this is the
/// origin the CLI signed in against. `None` for a non-OAuth credential, or for a
/// stored endpoint that doesn't parse (then it belongs nowhere).
pub fn credential_origin(auth: &Auth) -> Option<String> {
    match auth {
        Auth::OAuth { token_endpoint, .. } => origin_of(token_endpoint),
        _ => None,
    }
}

/// The message for a grant that is really gone (revoked from Connected apps,
/// expired, or killed by a replayed refresh token).
pub fn grant_gone_message(why: &str) -> String {
    format!(
        "your OAuth sign-in is no longer valid ({why}) — it may have been revoked under \
         Connected apps on the API & apps page. Run `tcglense login` to sign in again."
    )
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// An RFC 6749 §5.2 error body, sanitised for printing.
struct OAuthErrorBody {
    error: String,
    description: Option<String>,
}

impl OAuthErrorBody {
    async fn read(resp: reqwest::Response) -> Self {
        let body = resp.text().await.unwrap_or_default();
        Self::parse(&body)
    }

    fn parse(body: &str) -> Self {
        let v = serde_json::from_str::<serde_json::Value>(body).ok();
        let field = |k: &str| {
            v.as_ref()
                .and_then(|v| v.get(k))
                .and_then(|e| e.as_str())
                .map(sanitize)
        };
        Self {
            error: field("error").unwrap_or_else(|| "unknown_error".into()),
            description: field("error_description").filter(|d| !d.is_empty()),
        }
    }
}

impl std::fmt::Display for OAuthErrorBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.description {
            Some(d) => write!(f, "{}: {d}", self.error),
            None => write!(f, "{}", self.error),
        }
    }
}

fn sanitize(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(300).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(base: &str) -> Metadata {
        Metadata {
            issuer: base.to_string(),
            authorization_endpoint: format!("{base}/oauth/authorize"),
            token_endpoint: format!("{base}/api/oauth/token"),
            registration_endpoint: Some(format!("{base}/api/oauth/register")),
            revocation_endpoint: Some(format!("{base}/api/oauth/revoke")),
            code_challenge_methods_supported: vec!["S256".into()],
        }
    }

    fn oauth(access: &str, refresh: &str) -> Auth {
        Auth::OAuth {
            access_token: access.into(),
            refresh_token: refresh.into(),
            client_id: "tcgc_x".into(),
            scope: "read write".into(),
            token_endpoint: "https://t.example/api/oauth/token".into(),
            revocation_endpoint: "https://t.example/api/oauth/revoke".into(),
            expires_at: None,
            grant_gone: None,
        }
    }

    #[test]
    fn metadata_on_the_same_origin_validates() {
        validate_metadata("https://t.example", &meta("https://t.example")).unwrap();
        // Trailing slashes on either side are tolerated.
        validate_metadata("https://t.example/", &meta("https://t.example")).unwrap();
        let mut m = meta("https://t.example");
        m.issuer = "https://t.example/".into();
        validate_metadata("https://t.example", &m).unwrap();
    }

    #[test]
    fn metadata_from_another_issuer_or_origin_is_refused() {
        assert!(validate_metadata("https://t.example", &meta("https://evil.example")).is_err());
        for tamper in 0..4 {
            let mut m = meta("https://t.example");
            let evil = "https://evil.example/x".to_string();
            match tamper {
                0 => m.authorization_endpoint = evil,
                1 => m.token_endpoint = evil,
                2 => m.registration_endpoint = Some(evil),
                _ => m.revocation_endpoint = Some(evil),
            }
            assert!(
                validate_metadata("https://t.example", &m).is_err(),
                "{tamper}"
            );
        }
        // Same host, different scheme or port: a different origin.
        let mut m = meta("https://t.example");
        m.token_endpoint = "http://t.example/api/oauth/token".into();
        assert!(validate_metadata("https://t.example", &m).is_err());
        let mut m = meta("https://t.example");
        m.token_endpoint = "https://t.example:8443/api/oauth/token".into();
        assert!(validate_metadata("https://t.example", &m).is_err());
        let mut m = meta("https://t.example");
        m.revocation_endpoint = None;
        assert!(validate_metadata("https://t.example", &m).is_err());
        let mut m = meta("https://t.example");
        m.code_challenge_methods_supported = vec!["plain".into()];
        assert!(validate_metadata("https://t.example", &m).is_err());
    }

    #[test]
    fn stored_endpoints_are_checked_against_the_configured_origin() {
        check_same_origin(
            "http://127.0.0.1:8080",
            "http://127.0.0.1:8080/api/oauth/token",
        )
        .unwrap();
        assert!(
            check_same_origin(
                "http://127.0.0.1:8080",
                "http://127.0.0.1:9090/api/oauth/token"
            )
            .is_err()
        );
        assert!(check_same_origin("https://t.example", "https://t.example.evil/x").is_err());
        assert!(check_same_origin("https://t.example", "not a url").is_err());
    }

    #[test]
    fn authorize_url_carries_every_parameter() {
        let url = authorize_url(
            &meta("https://t.example"),
            &AuthorizeRequest {
                client_id: "tcgc_1",
                redirect_uri: "http://127.0.0.1:5000/callback",
                scope: SCOPE_READ_WRITE,
                state: "st",
                code_challenge: "ch",
                resource: &resource_url("https://t.example/"),
            },
        )
        .unwrap();
        let parsed = reqwest::Url::parse(&url).unwrap();
        assert_eq!(parsed.path(), "/oauth/authorize");
        let q: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["client_id"], "tcgc_1");
        assert_eq!(q["redirect_uri"], "http://127.0.0.1:5000/callback");
        assert_eq!(q["scope"], "read write");
        assert_eq!(q["state"], "st");
        assert_eq!(q["code_challenge"], "ch");
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["resource"], "https://t.example/api");
    }

    #[test]
    fn tokens_become_a_stored_credential_with_the_granted_scope() {
        let tokens = TokenResponse {
            access_token: "tcgo_a".into(),
            token_type: Some("Bearer".into()),
            expires_in: Some(3600),
            refresh_token: Some("tcgr_r".into()),
            scope: Some("read".into()),
        };
        let auth = auth_from_tokens(tokens, "tcgc_1", SCOPE_READ_WRITE, "t", "r", 100).unwrap();
        match auth {
            Auth::OAuth {
                scope, expires_at, ..
            } => {
                assert_eq!(scope, "read", "the narrower granted scope wins");
                assert_eq!(expires_at, Some(3700));
            }
            _ => panic!(),
        }
        let no_refresh = TokenResponse {
            access_token: "tcgo_a".into(),
            token_type: None,
            expires_in: None,
            refresh_token: None,
            scope: None,
        };
        assert!(auth_from_tokens(no_refresh, "c", "read", "t", "r", 0).is_err());
    }

    #[test]
    fn token_response_debug_is_redacted() {
        let tokens = TokenResponse {
            access_token: "tcgo_secret".into(),
            token_type: None,
            expires_in: None,
            refresh_token: Some("tcgr_secret".into()),
            scope: None,
        };
        assert!(!format!("{tokens:?}").contains("secret"));
    }

    #[test]
    fn proactive_refresh_timing() {
        assert!(!needs_proactive_refresh(None, 1000));
        assert!(!needs_proactive_refresh(Some(2000), 1000));
        assert!(needs_proactive_refresh(Some(1050), 1000));
        assert!(needs_proactive_refresh(Some(900), 1000));
    }

    #[test]
    fn a_lost_refresh_race_adopts_the_pair_on_disk() {
        // Another process rotated: disk holds a different refresh token → adopt it.
        let disk = oauth("tcgo_new", "tcgr_new");
        match on_disk("tcgr_old", "tcgc_x", Some(&disk)) {
            OnDisk::Superseded(Some(Auth::OAuth {
                access_token,
                refresh_token,
                ..
            })) => {
                assert_eq!(access_token, "tcgo_new");
                assert_eq!(refresh_token, "tcgr_new");
            }
            other => panic!("expected to adopt, got {other:?}"),
        }
    }

    #[test]
    fn only_the_very_token_presented_on_disk_is_unchanged() {
        let disk = oauth("tcgo_old", "tcgr_old");
        assert!(matches!(
            on_disk("tcgr_old", "tcgc_x", Some(&disk)),
            OnDisk::Unchanged
        ));
        // Anything else on disk is newer than this process's grant and wins:
        // signed out elsewhere, an API key stored over it, another client's grant.
        assert!(matches!(
            on_disk("tcgr_old", "tcgc_x", None),
            OnDisk::Superseded(None)
        ));
        let key = Auth::ApiKey {
            key: "tcgl_x".into(),
            scope: None,
        };
        assert!(matches!(
            on_disk("tcgr_old", "tcgc_x", Some(&key)),
            OnDisk::Superseded(Some(Auth::ApiKey { .. }))
        ));
        assert!(matches!(
            on_disk("tcgr_old", "tcgc_other", Some(&disk)),
            OnDisk::Superseded(Some(Auth::OAuth { .. }))
        ));
    }

    #[test]
    fn a_credential_belongs_to_its_token_endpoints_origin() {
        assert_eq!(
            credential_origin(&oauth("a", "r")).as_deref(),
            Some("https://t.example")
        );
        let key = Auth::ApiKey {
            key: "tcgl_x".into(),
            scope: None,
        };
        assert_eq!(credential_origin(&key), None);
        assert_eq!(
            origin_of("http://127.0.0.1:8080/").as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert_eq!(origin_of("not a url"), None);
    }

    #[test]
    fn error_bodies_are_parsed_and_sanitised() {
        let e = OAuthErrorBody::parse(
            r#"{"error":"invalid_grant","error_description":"gone\u001b[2J"}"#,
        );
        assert_eq!(e.to_string(), "invalid_grant: gone[2J");
        assert_eq!(OAuthErrorBody::parse("<html>").to_string(), "unknown_error");
    }

    fn http() -> reqwest::Client {
        crate::client::ensure_crypto_provider();
        protocol_client(reqwest::Client::builder()).unwrap()
    }

    async fn discover_against(
        reply: impl Fn(&str) -> crate::test_support::Reply + Send + Sync + 'static,
    ) -> (String, Result<Metadata, DiscoveryError>) {
        use crate::test_support::stub;
        let base_cell = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let cell = base_cell.clone();
        let srv = stub(move |_| reply(&cell.lock().unwrap())).await;
        *base_cell.lock().unwrap() = srv.base.clone();
        let result = discover(&http(), &srv.base).await;
        (srv.base, result)
    }

    #[tokio::test]
    async fn discovery_tells_not_enabled_from_failing() {
        use crate::test_support::Reply;
        // OAuth on: a valid document for this origin.
        let (_, ok) = discover_against(|base| {
            let m = meta(base);
            Reply::json(
                200,
                serde_json::json!({
                    "issuer": m.issuer,
                    "authorization_endpoint": m.authorization_endpoint,
                    "token_endpoint": m.token_endpoint,
                    "registration_endpoint": m.registration_endpoint,
                    "revocation_endpoint": m.revocation_endpoint,
                    "code_challenge_methods_supported": ["S256"],
                })
                .to_string(),
            )
        })
        .await;
        ok.unwrap();
        // Not enabled: a 404, the SPA's index.html with a 200, or a 2xx that is
        // not OAuth metadata.
        let html = |_: &str| Reply {
            status: 200,
            headers: vec![("Content-Type", "text/html; charset=utf-8".into())],
            body: "<!doctype html><html></html>".into(),
        };
        for result in [
            discover_against(|_| Reply::json(404, "")).await.1,
            discover_against(html).await.1,
            discover_against(|_| Reply::json(200, "[1,2]")).await.1,
        ] {
            match result {
                Err(DiscoveryError::NotEnabled(m)) => {
                    assert!(m.contains("OAuth is not enabled"), "{m}");
                    assert!(m.contains("tcglense login --session"), "{m}");
                }
                other => panic!("{other:?}"),
            }
        }
        // Failing, not "not enabled": a 5xx, a redirect, an unreachable server, a
        // document for another issuer.
        let redirect = |_: &str| Reply {
            status: 308,
            headers: vec![("Location", "https://elsewhere.example/x".into())],
            body: String::new(),
        };
        let foreign = |_: &str| {
            Reply::json(
                200,
                serde_json::json!({
                    "issuer": "https://evil.example",
                    "authorization_endpoint": "https://evil.example/a",
                    "token_endpoint": "https://evil.example/t",
                    "registration_endpoint": "https://evil.example/r",
                    "revocation_endpoint": "https://evil.example/v",
                })
                .to_string(),
            )
        };
        for (want, result) in [
            (
                "failed (500)",
                discover_against(|_| Reply::json(500, "{}")).await.1,
            ),
            ("redirect", discover_against(redirect).await.1),
            ("does not match", discover_against(foreign).await.1),
            (
                "could not reach",
                discover(&http(), "http://127.0.0.1:1").await,
            ),
        ] {
            match result {
                Err(DiscoveryError::Failed(e)) => {
                    let e = format!("{e:#}");
                    assert!(e.contains(want), "{want}: {e}");
                }
                other => panic!("{want}: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn revocation_and_registration_refuse_redirects() {
        use crate::test_support::{Reply, stub};
        let elsewhere = stub(|_| Reply::json(200, r#"{"client_id":"tcgc_x"}"#)).await;
        let target = format!("{}/x", elsewhere.base);
        let srv = stub(move |_| Reply {
            status: 307,
            headers: vec![("Location", target.clone())],
            body: String::new(),
        })
        .await;
        let err = revoke(
            &http(),
            &format!("{}/api/oauth/revoke", srv.base),
            "c",
            "tcgr_x",
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("redirect"), "{err:#}");
        let err = register(
            &http(),
            &meta(&srv.base),
            "cli",
            "http://127.0.0.1/callback",
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("redirect"), "{err:#}");
        assert!(elsewhere.requests().is_empty());
    }
}
