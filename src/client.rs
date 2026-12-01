//! Thin async HTTP client over the TCGLense JSON API.
//!
//! Injects the stored credential as `Authorization: Bearer <token>`, transparently
//! refreshes an expired access token once on a `401` — a session by re-presenting
//! the opaque `tcglense_refresh` cookie, an OAuth grant at its token endpoint (also
//! proactively, shortly before `expires_at`) — persists any rotated tokens back to
//! the config file *before* replaying the request, and maps the API's
//! `{ "error": string }` bodies to friendly errors.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use reqwest::{Method, StatusCode, header};
use serde::de::DeserializeOwned;
use tokio::sync::Mutex;

use crate::config::{Auth, Config, oauth_scope_can_write};
use crate::models::AuthResponse;
use crate::oauth;

const REFRESH_COOKIE: &str = "tcglense_refresh";

/// After an OAuth refresh is refused, how often / how long to look for a pair a
/// concurrent invocation is about to store (well inside the server's 5-second
/// benign-race window, and no request is made meanwhile).
const RACE_POLLS: u32 = 8;
const RACE_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// A request body.
pub enum Body {
    Empty,
    Json(serde_json::Value),
    Text(String, &'static str),
}

struct State {
    auth: Option<Auth>,
    /// Where to persist rotated session tokens; `None` for ephemeral credentials
    /// supplied on the command line (never written back).
    persist_to: Option<PathBuf>,
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    base_url: String,
    state: Arc<Mutex<State>>,
    /// Serialises OAuth refreshes within this process, so concurrent requests
    /// (the TUI) spend a refresh token once rather than racing each other.
    oauth_refresh: Arc<Mutex<()>>,
}

/// What kind of credential a response was produced under — picks the hint on a
/// `401` / `403`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CredKind {
    None,
    Session,
    ApiKey,
    OAuthRead,
    OAuthWrite,
}

impl CredKind {
    fn of(auth: Option<&Auth>) -> Self {
        match auth {
            None => CredKind::None,
            Some(Auth::Session { .. }) => CredKind::Session,
            Some(Auth::ApiKey { .. }) => CredKind::ApiKey,
            Some(Auth::OAuth { scope, .. }) if oauth_scope_can_write(scope) => CredKind::OAuthWrite,
            Some(Auth::OAuth { .. }) => CredKind::OAuthRead,
        }
    }
}

/// Why an OAuth refresh is being attempted.
enum RefreshTrigger {
    /// The server answered `401` to this access token.
    Rejected(Option<String>),
    /// The stored token is about to expire.
    Expiring,
}

impl Client {
    pub fn new(
        base_url: String,
        auth: Option<Auth>,
        persist_to: Option<PathBuf>,
    ) -> Result<Client> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("tcglense-cli/", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(60))
            .connect_timeout(Duration::from_secs(15))
            .build()?;
        Ok(Client {
            http,
            base_url: base_url.trim_end_matches('/').to_string(),
            state: Arc::new(Mutex::new(State { auth, persist_to })),
            oauth_refresh: Arc::new(Mutex::new(())),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn current_auth(&self) -> Option<Auth> {
        self.state.lock().await.auth.clone()
    }

    /// The underlying HTTP client (for [`crate::oauth`]'s protocol requests).
    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    async fn cred_kind(&self) -> CredKind {
        CredKind::of(self.state.lock().await.auth.as_ref())
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    async fn bearer(&self) -> Option<String> {
        self.state
            .lock()
            .await
            .auth
            .as_ref()
            .map(|a| a.bearer().to_string())
    }

    fn build(
        &self,
        method: &Method,
        path: &str,
        query: &[(&str, String)],
        body: &Body,
        bearer: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let mut req = self.http.request(method.clone(), self.url(path));
        if !query.is_empty() {
            req = req.query(query);
        }
        if let Some(token) = bearer {
            req = req.bearer_auth(token);
        }
        match body {
            Body::Empty => req,
            Body::Json(v) => req.json(v),
            Body::Text(t, ct) => req.header(header::CONTENT_TYPE, *ct).body(t.clone()),
        }
    }

    /// Send a request, refreshing a stale session / OAuth token once on `401`
    /// (and an OAuth token proactively when it is about to expire).
    async fn send(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Body,
    ) -> Result<reqwest::Response> {
        // A proactive refresh that fails is not fatal here: the route may be
        // public, and an authed one answers 401 below, which reports the failure.
        let mut proactive_failure = None;
        if self.oauth_expiring().await
            && let Err(e) = self.oauth_refresh(RefreshTrigger::Expiring).await
        {
            proactive_failure = Some(e);
        }
        let bearer = self.bearer().await;
        let resp = self
            .build(&method, path, query, &body, bearer.as_deref())
            .send()
            .await
            .map_err(|e| transport_error(&self.base_url, e))?;

        if resp.status() != StatusCode::UNAUTHORIZED {
            return Ok(resp);
        }
        match self.cred_kind().await {
            // A 401 with a session credential: try one refresh, then replay.
            CredKind::Session => {
                if self.refresh().await.is_err() {
                    return Ok(resp);
                }
            }
            // An OAuth grant: refresh (or adopt a pair another process already
            // rotated), persisted before the replay. A grant that is really gone
            // is an error telling the user to sign in again.
            CredKind::OAuthRead | CredKind::OAuthWrite => {
                if let Some(e) = proactive_failure {
                    return Err(e);
                }
                self.oauth_refresh(RefreshTrigger::Rejected(bearer)).await?;
            }
            CredKind::ApiKey | CredKind::None => return Ok(resp),
        }
        let bearer = self.bearer().await;
        let resp = self
            .build(&method, path, query, &body, bearer.as_deref())
            .send()
            .await
            .map_err(|e| transport_error(&self.base_url, e))?;
        Ok(resp)
    }

    /// Send without the stored credential — for the calls that *establish* a new
    /// one, which must neither present nor try to refresh whatever they replace.
    async fn send_anonymous(
        &self,
        method: Method,
        path: &str,
        body: Body,
    ) -> Result<reqwest::Response> {
        self.build(&method, path, &[], &body, None)
            .send()
            .await
            .map_err(|e| transport_error(&self.base_url, e))
    }

    /// Whether the in-memory credential is an OAuth token close to expiry.
    async fn oauth_expiring(&self) -> bool {
        match &self.state.lock().await.auth {
            Some(Auth::OAuth { expires_at, .. }) => {
                oauth::needs_proactive_refresh(*expires_at, oauth::now_unix())
            }
            _ => false,
        }
    }

    /// Refresh the OAuth grant — or, when another invocation sharing this config
    /// already did, adopt the pair it stored — and persist the result before any
    /// request is replayed. See [`oauth::newer_on_disk`] for the concurrency rule.
    async fn oauth_refresh(&self, trigger: RefreshTrigger) -> Result<()> {
        let _serialised = self.oauth_refresh.lock().await;
        let Some(mut current) = self.current_auth().await else {
            return Ok(());
        };
        // Is `auth` already good enough that no refresh is needed?
        let settled = |auth: &Auth| match (&trigger, auth) {
            (RefreshTrigger::Rejected(rejected), a) => rejected.as_deref() != Some(a.bearer()),
            (RefreshTrigger::Expiring, Auth::OAuth { expires_at, .. }) => {
                !oauth::needs_proactive_refresh(*expires_at, oauth::now_unix())
            }
            (RefreshTrigger::Expiring, _) => true,
        };
        // Another task in this process may have refreshed while we waited.
        if settled(&current) {
            return Ok(());
        }
        // Another process may have rotated the pair already: spending our (now
        // stale) refresh token would lose the race — or, if it is old enough,
        // look like a replay and revoke the grant. Use what is on disk instead.
        let Auth::OAuth { refresh_token, .. } = &current else {
            return Ok(());
        };
        if let Some(newer) = oauth::newer_on_disk(refresh_token, self.stored_auth().await.as_ref())
        {
            self.set_auth_in_memory(Some(newer.clone())).await;
            if settled(&newer) {
                return Ok(());
            }
            current = newer;
        }
        let Auth::OAuth {
            refresh_token,
            client_id,
            scope,
            token_endpoint,
            revocation_endpoint,
            ..
        } = current
        else {
            return Ok(());
        };
        oauth::check_same_origin(&self.base_url, &token_endpoint)?;
        let resource = oauth::resource_url(&self.base_url);
        match oauth::refresh(
            &self.http,
            &token_endpoint,
            &client_id,
            &refresh_token,
            &resource,
        )
        .await
        {
            Ok(tokens) => {
                let auth = oauth::auth_from_tokens(
                    tokens,
                    &client_id,
                    &scope,
                    &token_endpoint,
                    &revocation_endpoint,
                    oauth::now_unix(),
                )?;
                // Persist first: the presented refresh token is spent server-side,
                // so the new pair must be on disk before anything else happens.
                self.store_auth(Some(auth)).await.map_err(|e| {
                    anyhow!(
                        "refreshed the OAuth sign-in but could not save it ({e:#}); \
                         run `tcglense login --oauth` again"
                    )
                })
            }
            Err(oauth::TokenError::GrantGone(why)) => {
                // Lost a race with another process, or really signed out? Only a
                // config still holding the very token that was refused means the
                // grant is gone. The winner may still be between its token response
                // and its config write, so look a few times before concluding.
                // Nothing is cleared either way.
                for attempt in 0..RACE_POLLS {
                    if attempt > 0 {
                        tokio::time::sleep(RACE_POLL_INTERVAL).await;
                    }
                    let on_disk = self.stored_auth().await;
                    if let Some(newer) = oauth::newer_on_disk(&refresh_token, on_disk.as_ref()) {
                        self.set_auth_in_memory(Some(newer)).await;
                        return Ok(());
                    }
                }
                bail!(oauth::grant_gone_message(&why))
            }
            Err(oauth::TokenError::Other(e)) => Err(e),
        }
    }

    /// Re-read the credential currently stored on disk (`None` when there is no
    /// config path, no credential, or the file can't be read).
    async fn stored_auth(&self) -> Option<Auth> {
        let path = self.state.lock().await.persist_to.clone()?;
        Config::load(&path).ok().and_then(|c| c.auth)
    }

    async fn set_auth_in_memory(&self, auth: Option<Auth>) {
        self.state.lock().await.auth = auth;
    }

    /// Exchange the refresh cookie for a fresh access token, persisting the rotation.
    async fn refresh(&self) -> Result<()> {
        let refresh_token = {
            let guard = self.state.lock().await;
            match &guard.auth {
                Some(Auth::Session { refresh_token, .. }) => refresh_token.clone(),
                _ => bail!("no session to refresh"),
            }
        };
        let resp = self
            .http
            .post(self.url("/api/auth/refresh"))
            .header(header::COOKIE, format!("{REFRESH_COOKIE}={refresh_token}"))
            .send()
            .await
            .map_err(|e| transport_error(&self.base_url, e))?;
        if !resp.status().is_success() {
            bail!("session expired; run `tcglense login` again");
        }
        let new_refresh = extract_refresh_cookie(&resp).unwrap_or(refresh_token);
        let body: AuthResponse = resp.json().await?;
        let auth = Auth::Session {
            access_token: body.access_token,
            refresh_token: new_refresh,
            user: Some(body.user),
        };
        self.store_auth(Some(auth)).await?;
        Ok(())
    }

    /// Update the in-memory credential and persist it when a config path is set.
    pub async fn store_auth(&self, auth: Option<Auth>) -> Result<()> {
        let mut guard = self.state.lock().await;
        guard.auth = auth.clone();
        if let Some(path) = guard.persist_to.clone() {
            let mut cfg = Config::load(&path)?;
            cfg.auth = auth;
            cfg.save(&path)?;
        }
        Ok(())
    }

    // -- typed helpers -------------------------------------------------------

    pub async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> Result<T> {
        let resp = self.send(Method::GET, path, query, Body::Empty).await?;
        self.decode_json(resp).await
    }

    pub async fn post_json<T: DeserializeOwned>(
        &self,
        path: &str,
        body: serde_json::Value,
    ) -> Result<T> {
        let resp = self.send(Method::POST, path, &[], Body::Json(body)).await?;
        self.decode_json(resp).await
    }

    pub async fn put_json<T: DeserializeOwned>(
        &self,
        path: &str,
        body: serde_json::Value,
    ) -> Result<T> {
        let resp = self.send(Method::PUT, path, &[], Body::Json(body)).await?;
        self.decode_json(resp).await
    }

    /// A PUT/POST whose success body we don't need (2xx incl. 204).
    pub async fn send_no_content(&self, method: Method, path: &str, body: Body) -> Result<()> {
        let resp = self.send(method, path, &[], body).await?;
        self.expect_success(resp).await?;
        Ok(())
    }

    pub async fn delete(&self, path: &str) -> Result<()> {
        self.send_no_content(Method::DELETE, path, Body::Empty)
            .await
    }

    /// A DELETE whose success body we do want (e.g. the life tracker's removals,
    /// which echo the whole re-derived session back).
    pub async fn delete_json<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        let resp = self.send(Method::DELETE, path, &[], Body::Empty).await?;
        self.decode_json(resp).await
    }

    /// GET a probe endpoint, returning `(status, body)` without treating a non-2xx
    /// (e.g. readiness `503`) as an error — the status *is* the information.
    pub async fn probe(&self, path: &str) -> Result<(u16, String)> {
        let resp = self.send(Method::GET, path, &[], Body::Empty).await?;
        let status = resp.status().as_u16();
        let text = resp.text().await?;
        Ok((status, text))
    }

    /// GET returning the raw response bytes (image proxy).
    pub async fn get_bytes(&self, path: &str, query: &[(&str, String)]) -> Result<Vec<u8>> {
        let resp = self.send(Method::GET, path, query, Body::Empty).await?;
        let resp = self.expect_success(resp).await?;
        Ok(resp.bytes().await?.to_vec())
    }

    /// GET returning the raw response body as text (CSV export, OpenAPI document).
    pub async fn get_text(&self, path: &str, query: &[(&str, String)]) -> Result<String> {
        let resp = self.send(Method::GET, path, query, Body::Empty).await?;
        let resp = self.expect_success(resp).await?;
        Ok(resp.text().await?)
    }

    /// POST a raw text body (CSV upload) with query params, decoding a JSON reply.
    pub async fn post_text<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
        text: String,
        content_type: &'static str,
    ) -> Result<T> {
        let resp = self
            .send(Method::POST, path, query, Body::Text(text, content_type))
            .await?;
        self.decode_json(resp).await
    }

    // -- auth flows ----------------------------------------------------------

    /// Exchange a one-time authorization code (from the browser loopback
    /// redirect) plus its PKCE verifier for a session. Mirrors `login`'s result:
    /// captures the refresh cookie, stores the session, and persists it. See
    /// [`crate::weblogin`] for the browser side of the flow.
    pub async fn cli_token_exchange(
        &self,
        code: &str,
        verifier: &str,
    ) -> Result<crate::models::User> {
        let body = serde_json::json!({ "code": code, "code_verifier": verifier });
        let resp = self
            .send_anonymous(Method::POST, "/api/auth/cli/token", Body::Json(body))
            .await?;
        self.consume_auth_response(resp).await
    }

    /// Finish an email-first registration with the completion token.
    pub async fn complete_registration(
        &self,
        token: &str,
        password: &str,
        username: Option<&str>,
        captcha: Option<&str>,
    ) -> Result<crate::models::User> {
        let mut body = serde_json::json!({ "token": token, "password": password });
        if let Some(u) = username {
            body["username"] = serde_json::Value::String(u.to_string());
        }
        if let Some(c) = captcha {
            body["captcha_token"] = serde_json::Value::String(c.to_string());
        }
        let resp = self
            .send_anonymous(
                Method::POST,
                "/api/auth/complete-registration",
                Body::Json(body),
            )
            .await?;
        self.consume_auth_response(resp).await
    }

    /// Shared handler for the two endpoints that return `{access_token, user}` +
    /// a refresh cookie and thereby start a session.
    async fn consume_auth_response(&self, resp: reqwest::Response) -> Result<crate::models::User> {
        let resp = self.expect_success(resp).await?;
        let refresh = extract_refresh_cookie(&resp)
            .ok_or_else(|| anyhow!("server did not return a refresh cookie"))?;
        let body: AuthResponse = resp.json().await?;
        let user = body.user.clone();
        self.store_auth(Some(Auth::Session {
            access_token: body.access_token,
            refresh_token: refresh,
            user: Some(body.user),
        }))
        .await?;
        Ok(user)
    }

    /// Store an API key credential (verifying it first via `/api/auth/me`).
    pub async fn set_api_key(&self, key: String, scope: Option<String>) -> Result<()> {
        self.store_auth(Some(Auth::ApiKey { key, scope })).await
    }

    /// Revoke the stored credential server-side (best effort) and clear it.
    /// Returns a warning to show when an OAuth grant could not be revoked.
    pub async fn logout(&self) -> Result<Option<String>> {
        let auth = self.current_auth().await;
        let mut warning = None;
        match &auth {
            Some(Auth::Session { refresh_token, .. }) => {
                let _ = self
                    .http
                    .post(self.url("/api/auth/logout"))
                    .header(header::COOKIE, format!("{REFRESH_COOKIE}={refresh_token}"))
                    .send()
                    .await;
            }
            Some(oauth_auth @ Auth::OAuth { .. }) => {
                if let Err(e) = self.revoke_oauth(oauth_auth).await {
                    warning = Some(format!(
                        "could not revoke the OAuth grant on the server ({e:#}); it may \
                         remain until it expires — remove it under Connected apps on your \
                         profile page"
                    ));
                }
            }
            _ => {}
        }
        self.store_auth(None).await?;
        Ok(warning)
    }

    /// Revoke an OAuth grant (RFC 7009) by its refresh token. Refuses a stored
    /// revocation endpoint that is not on the configured base URL's origin.
    pub async fn revoke_oauth(&self, auth: &Auth) -> Result<()> {
        let Auth::OAuth {
            refresh_token,
            client_id,
            revocation_endpoint,
            ..
        } = auth
        else {
            return Ok(());
        };
        oauth::check_same_origin(&self.base_url, revocation_endpoint)?;
        oauth::revoke(&self.http, revocation_endpoint, client_id, refresh_token).await
    }

    async fn decode_json<T: DeserializeOwned>(&self, resp: reqwest::Response) -> Result<T> {
        decode_json(resp, self.cred_kind().await).await
    }

    async fn expect_success(&self, resp: reqwest::Response) -> Result<reqwest::Response> {
        expect_success(resp, self.cred_kind().await).await
    }
}

async fn decode_json<T: DeserializeOwned>(resp: reqwest::Response, kind: CredKind) -> Result<T> {
    let resp = expect_success(resp, kind).await?;
    let bytes = resp.bytes().await?;
    serde_json::from_slice(&bytes).map_err(|e| {
        let preview = String::from_utf8_lossy(&bytes);
        let preview: String = preview.chars().take(200).collect();
        anyhow!("could not decode API response: {e}; body was: {preview}")
    })
}

/// Turn a non-2xx response into a friendly error, parsing `{ "error": string }`.
async fn expect_success(resp: reqwest::Response, kind: CredKind) -> Result<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let retry_after = resp
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let body = resp.text().await.unwrap_or_default();
    let message = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(String::from))
        .unwrap_or_else(|| {
            if body.trim().is_empty() {
                status
                    .canonical_reason()
                    .unwrap_or("request failed")
                    .to_string()
            } else {
                body.chars().take(300).collect()
            }
        });

    let hint = match (status, kind) {
        (StatusCode::UNAUTHORIZED, CredKind::OAuthRead | CredKind::OAuthWrite) => {
            " (the OAuth sign-in was not accepted — run `tcglense login --oauth` again)"
        }
        (StatusCode::UNAUTHORIZED, _) => {
            " (not authenticated — run `tcglense login` or `tcglense auth key <tcgl_…>`)"
        }
        (StatusCode::FORBIDDEN, CredKind::OAuthRead) => {
            " (this OAuth sign-in is read-only: run `tcglense login --oauth` to grant write access; account and API-key management need a full `tcglense login`)"
        }
        (StatusCode::FORBIDDEN, CredKind::OAuthWrite) => {
            " (an OAuth sign-in can't do this: it needs a full session — run `tcglense login` without --oauth)"
        }
        (StatusCode::FORBIDDEN, _) => {
            " (forbidden — the credential lacks the required scope; writes need a read_write key, and key management needs a session login)"
        }
        (StatusCode::TOO_MANY_REQUESTS, _) => match &retry_after {
            Some(s) => return Err(anyhow!("rate limited (429): {message}; retry after {s}s")),
            None => " (rate limited)",
        },
        _ => "",
    };
    Err(anyhow!("{} ({}){}", message, status.as_u16(), hint))
}

/// Pull the `tcglense_refresh` value out of the response's `Set-Cookie` headers.
fn extract_refresh_cookie(resp: &reqwest::Response) -> Option<String> {
    for hv in resp.headers().get_all(header::SET_COOKIE) {
        let Ok(s) = hv.to_str() else { continue };
        for part in s.split(';') {
            let part = part.trim();
            if let Some(v) = part.strip_prefix(&format!("{REFRESH_COOKIE}="))
                && !v.is_empty()
            {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn transport_error(base_url: &str, e: reqwest::Error) -> anyhow::Error {
    if e.is_connect() || e.is_timeout() {
        anyhow!(
            "could not reach the API at {base_url}: {e}\nIs the server running? Set the URL with `tcglense --url <URL> …` or `tcglense config url <URL>`."
        )
    } else {
        anyhow!("request to {base_url} failed: {e}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A one-endpoint HTTP stand-in for the token endpoint: answers every request
    /// with `status` + `body`, running `on_request` (with the request body) first —
    /// which is where a test plays "another process rotated the token".
    async fn token_server(
        status: u16,
        body: &'static str,
        on_request: impl Fn(&str) + Send + Sync + 'static,
    ) -> String {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let on_request = Arc::new(on_request);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let on_request = on_request.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        let n = stream.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buf).to_string();
                        if let Some(end) = text.find("\r\n\r\n") {
                            let len = text[..end]
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if buf.len() >= end + 4 + len {
                                on_request(&text[end + 4..]);
                                break;
                            }
                        }
                    }
                    let resp = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });
        format!("http://127.0.0.1:{port}")
    }

    fn new_client(base: &str, auth: Auth, path: &std::path::Path) -> Client {
        // reqwest's rustls backend needs the process-default provider (as `main`).
        let _ = rustls::crypto::ring::default_provider().install_default();
        Client::new(base.to_string(), Some(auth), Some(path.to_path_buf())).unwrap()
    }

    fn grant(base: &str, access: &str, refresh: &str) -> Auth {
        Auth::OAuth {
            access_token: access.into(),
            refresh_token: refresh.into(),
            client_id: "tcgc_c".into(),
            scope: "read write".into(),
            token_endpoint: format!("{base}/api/oauth/token"),
            revocation_endpoint: format!("{base}/api/oauth/revoke"),
            expires_at: None,
        }
    }

    fn temp_config(name: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!(
                "tcglense-client-test-{}-{name}",
                std::process::id()
            ))
            .join("config.json")
    }

    fn save(path: &std::path::Path, auth: Auth) {
        Config {
            base_url: None,
            auth: Some(auth),
        }
        .save(path)
        .unwrap();
    }

    fn stored(path: &std::path::Path) -> Auth {
        Config::load(path).unwrap().auth.unwrap()
    }

    #[tokio::test]
    async fn refresh_persists_the_rotated_pair_and_names_the_resource() {
        let seen = Arc::new(std::sync::Mutex::new(String::new()));
        let seen2 = seen.clone();
        let base = token_server(
            200,
            r#"{"access_token":"tcgo_new","token_type":"Bearer","expires_in":3600,"refresh_token":"tcgr_new","scope":"read write"}"#,
            move |body| *seen2.lock().unwrap() = body.to_string(),
        )
        .await;
        let path = temp_config("ok");
        save(&path, grant(&base, "tcgo_old", "tcgr_old"));
        let client = new_client(&base, grant(&base, "tcgo_old", "tcgr_old"), &path);
        client
            .oauth_refresh(RefreshTrigger::Rejected(Some("tcgo_old".into())))
            .await
            .unwrap();
        assert_eq!(client.bearer().await.as_deref(), Some("tcgo_new"));
        match stored(&path) {
            Auth::OAuth {
                access_token,
                refresh_token,
                expires_at,
                ..
            } => {
                assert_eq!(access_token, "tcgo_new");
                assert_eq!(refresh_token, "tcgr_new");
                assert!(expires_at.is_some());
            }
            other => panic!("{other:?}"),
        }
        let body = seen.lock().unwrap().clone();
        assert!(body.contains("grant_type=refresh_token"), "{body}");
        assert!(body.contains("refresh_token=tcgr_old"), "{body}");
        assert!(
            body.contains(&format!(
                "resource={}",
                format!("{base}/api")
                    .replace(':', "%3A")
                    .replace('/', "%2F")
            )),
            "{body}"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn invalid_grant_after_another_process_rotated_adopts_the_stored_pair() {
        let path = temp_config("race");
        let path_for_server = path.clone();
        // The "other process" wins the race: by the time our refresh is refused,
        // it has stored the next pair.
        let base_cell = Arc::new(std::sync::Mutex::new(String::new()));
        let base_for_server = base_cell.clone();
        let base = token_server(
            400,
            r#"{"error":"invalid_grant","error_description":"refresh token already used"}"#,
            move |_| {
                let base = base_for_server.lock().unwrap().clone();
                save(&path_for_server, grant(&base, "tcgo_theirs", "tcgr_theirs"));
            },
        )
        .await;
        *base_cell.lock().unwrap() = base.clone();
        save(&path, grant(&base, "tcgo_old", "tcgr_old"));
        let client = new_client(&base, grant(&base, "tcgo_old", "tcgr_old"), &path);
        client
            .oauth_refresh(RefreshTrigger::Rejected(Some("tcgo_old".into())))
            .await
            .unwrap();
        assert_eq!(client.bearer().await.as_deref(), Some("tcgo_theirs"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn a_pair_already_rotated_on_disk_is_adopted_without_spending_ours() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits2 = hits.clone();
        let base = token_server(500, "{}", move |_| {
            hits2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
        .await;
        let path = temp_config("pre");
        save(&path, grant(&base, "tcgo_theirs", "tcgr_theirs"));
        let client = new_client(&base, grant(&base, "tcgo_old", "tcgr_old"), &path);
        client
            .oauth_refresh(RefreshTrigger::Rejected(Some("tcgo_old".into())))
            .await
            .unwrap();
        assert_eq!(client.bearer().await.as_deref(), Some("tcgo_theirs"));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn invalid_grant_with_the_same_token_on_disk_is_signed_out_but_clears_nothing() {
        let base = token_server(400, r#"{"error":"invalid_grant"}"#, |_| {}).await;
        let path = temp_config("gone");
        save(&path, grant(&base, "tcgo_old", "tcgr_old"));
        let client = new_client(&base, grant(&base, "tcgo_old", "tcgr_old"), &path);
        let err = client
            .oauth_refresh(RefreshTrigger::Rejected(Some("tcgo_old".into())))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("tcglense login --oauth"), "{err}");
        assert!(
            !err.contains("tcgr_old") && !err.contains("tcgo_old"),
            "{err}"
        );
        assert!(matches!(stored(&path), Auth::OAuth { .. }));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn a_stored_token_endpoint_on_another_origin_is_never_called() {
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits2 = hits.clone();
        let evil = token_server(200, "{}", move |_| {
            hits2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })
        .await;
        let path = temp_config("origin");
        let auth = grant(&evil, "tcgo_old", "tcgr_old");
        save(&path, auth.clone());
        let client = new_client("http://127.0.0.1:1", auth, &path);
        let err = client
            .oauth_refresh(RefreshTrigger::Rejected(Some("tcgo_old".into())))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("not on"), "{err}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn cred_kind_tracks_the_granted_scope() {
        let read = CredKind::of(Some(&Auth::OAuth {
            access_token: String::new(),
            refresh_token: String::new(),
            client_id: String::new(),
            scope: "read".into(),
            token_endpoint: String::new(),
            revocation_endpoint: String::new(),
            expires_at: None,
        }));
        assert_eq!(read, CredKind::OAuthRead);
    }
}
