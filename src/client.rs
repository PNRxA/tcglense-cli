//! Thin async HTTP client over the TCGLense JSON API.
//!
//! Injects the stored credential as `Authorization: Bearer <token>`, transparently
//! refreshes an expired access token once on a `401` — a session by re-presenting
//! the opaque `tcglense_refresh` cookie, an OAuth grant at its token endpoint (also
//! proactively, shortly before `expires_at`) — persists any rotated tokens back to
//! the config file *before* replaying the request, and maps the API's
//! `{ "error": string }` bodies to friendly errors.
//!
//! An OAuth credential is bound to the origin that issued it: it is presented
//! (and refreshed) only when the base URL is on that origin, so `--url` pointing
//! elsewhere never hands the token to another server.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use reqwest::{Method, StatusCode, header};
use serde::de::DeserializeOwned;
use tokio::sync::Mutex;

use crate::config::{Auth, Config, oauth_scope_can_write};
use crate::models::AuthResponse;
use crate::oauth::{self, OnDisk};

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
    /// A refresh token the token endpoint refused definitively (other than as
    /// `invalid_grant`, which is recorded on the credential itself as
    /// `grant_gone`), with the error: it is not presented again in this process.
    refused: Option<(String, String)>,
}

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    /// For OAuth protocol requests: follows no redirects ([`oauth::protocol_client`]).
    oauth_http: reqwest::Client,
    base_url: String,
    state: Arc<Mutex<State>>,
    /// Serialises OAuth refreshes within this process, so concurrent requests
    /// (the TUI) spend a refresh token once rather than racing each other.
    oauth_refresh: Arc<Mutex<()>>,
}

/// What kind of credential a request was sent with — picks the hint on a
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

/// Install the process-wide rustls crypto provider reqwest's rustls backend needs
/// (ring, matching the CLI's rustls feature). Idempotent; done by every
/// [`Client::new`], so no caller (a test included) can build a client without it.
pub fn ensure_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn http_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .user_agent(concat!("tcglense-cli/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(15))
}

impl Client {
    pub fn new(
        base_url: String,
        auth: Option<Auth>,
        persist_to: Option<PathBuf>,
    ) -> Result<Client> {
        ensure_crypto_provider();
        Ok(Client {
            http: http_builder().build()?,
            oauth_http: oauth::protocol_client(http_builder())?,
            base_url: base_url.trim_end_matches('/').to_string(),
            state: Arc::new(Mutex::new(State {
                auth,
                persist_to,
                refused: None,
            })),
            oauth_refresh: Arc::new(Mutex::new(())),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub async fn current_auth(&self) -> Option<Auth> {
        self.state.lock().await.auth.clone()
    }

    /// Whether a new credential would be persisted (`false` when `--api-key` /
    /// `--token` supplies an ephemeral one for this invocation).
    pub async fn persists(&self) -> bool {
        self.state.lock().await.persist_to.is_some()
    }

    /// The HTTP client for OAuth protocol requests (for [`crate::oauth`]): it
    /// follows no redirects.
    pub fn oauth_http(&self) -> &reqwest::Client {
        &self.oauth_http
    }

    /// The origin a stored OAuth credential belongs to, when that is *not* the
    /// base URL's origin — the credential is then neither presented nor refreshed.
    pub async fn oauth_bound_elsewhere(&self) -> Option<String> {
        let state = self.state.lock().await;
        bound_elsewhere(state.auth.as_ref(), &self.base_url)
    }

    /// The kind of credential requests are actually sent with.
    async fn cred_kind(&self) -> CredKind {
        let state = self.state.lock().await;
        match bound_elsewhere(state.auth.as_ref(), &self.base_url) {
            Some(_) => CredKind::None,
            None => CredKind::of(state.auth.as_ref()),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// The bearer to present to the base URL: the stored credential's, except an
    /// OAuth token issued by another origin.
    async fn bearer(&self) -> Option<String> {
        let state = self.state.lock().await;
        let auth = state.auth.as_ref()?;
        if bound_elsewhere(Some(auth), &self.base_url).is_some() {
            return None;
        }
        Some(auth.bearer().to_string())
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
        if let Some(origin) = self.oauth_bound_elsewhere().await {
            bail!(foreign_origin_message(&origin, &self.base_url));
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

    /// Whether the in-memory credential is an OAuth token for this origin, close
    /// to expiry, and still worth refreshing (no refusal already on record).
    async fn oauth_expiring(&self) -> bool {
        let state = self.state.lock().await;
        match &state.auth {
            Some(
                auth @ Auth::OAuth {
                    expires_at,
                    refresh_token,
                    grant_gone: None,
                    ..
                },
            ) => {
                oauth::needs_proactive_refresh(*expires_at, oauth::now_unix())
                    && bound_elsewhere(Some(auth), &self.base_url).is_none()
                    && !state
                        .refused
                        .as_ref()
                        .is_some_and(|(t, _)| t == refresh_token)
            }
            _ => false,
        }
    }

    /// Refresh the OAuth grant — or, when another invocation sharing this config
    /// already did (or replaced the credential), adopt what it stored — and persist
    /// the result before any request is replayed. See [`oauth::on_disk`] for the
    /// concurrency rule.
    ///
    /// A refresh token the server refused for good is never presented again: an
    /// `invalid_grant` that no concurrent rotation explains is recorded on the
    /// stored credential (`grant_gone`, so later invocations fail fast too), any
    /// other definitive refusal for the rest of this process.
    async fn oauth_refresh(&self, trigger: RefreshTrigger) -> Result<()> {
        let serialised = self.oauth_refresh.lock().await;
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
        // Another process may have rotated the pair already (spending our now
        // stale refresh token would lose the race — or, if it is old enough, look
        // like a replay and revoke the grant), or replaced the credential: what is
        // on disk is newer, so use it instead.
        let Auth::OAuth {
            refresh_token,
            client_id,
            ..
        } = &current
        else {
            return Ok(());
        };
        if let OnDisk::Superseded(disk) = self.disk_verdict(refresh_token, client_id).await {
            self.set_auth_in_memory(disk.clone()).await;
            match disk {
                Some(newer @ Auth::OAuth { .. }) if !settled(&newer) => current = newer,
                _ => return Ok(()),
            }
        }
        let Auth::OAuth {
            refresh_token,
            client_id,
            scope,
            token_endpoint,
            revocation_endpoint,
            grant_gone,
            ..
        } = current
        else {
            return Ok(());
        };
        if let Some(why) = grant_gone {
            bail!(oauth::grant_gone_message(&why));
        }
        if let Some((token, err)) = &self.state.lock().await.refused
            && *token == refresh_token
        {
            bail!("{err}");
        }
        oauth::check_same_origin(&self.base_url, &token_endpoint)?;
        let resource = oauth::resource_url(&self.base_url);
        match oauth::refresh(
            &self.oauth_http,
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
                self.persist_refreshed(&refresh_token, &client_id, auth)
                    .await
                    .map_err(|e| {
                        anyhow!(
                            "refreshed the OAuth sign-in but could not save it ({e:#}); \
                             run `tcglense login` again"
                        )
                    })
            }
            Err(oauth::TokenError::GrantGone(why)) => {
                // Lost a race with another process, or really signed out? Only a
                // config still holding the very token that was refused means the
                // grant is gone. The winner may still be between its token response
                // and its config write, so look a few times before concluding —
                // without holding the refresh lock: the refusal is on record in
                // memory first, so this process's other requests fail fast rather
                // than queue behind the wait (or spend the token again).
                self.mark_gone_in_memory(&refresh_token, &why).await;
                drop(serialised);
                for attempt in 0..RACE_POLLS {
                    if attempt > 0 {
                        tokio::time::sleep(RACE_POLL_INTERVAL).await;
                    }
                    if let OnDisk::Superseded(disk) =
                        self.disk_verdict(&refresh_token, &client_id).await
                    {
                        self.adopt_if_still(&refresh_token, disk).await;
                        return Ok(());
                    }
                }
                // Really gone: record it, so no later invocation tries again.
                self.persist_gone(&refresh_token, &client_id, &why).await;
                bail!(oauth::grant_gone_message(&why))
            }
            Err(oauth::TokenError::Refused(e)) => {
                let message = format!("{e:#}");
                self.state.lock().await.refused = Some((refresh_token, message.clone()));
                bail!("{message}")
            }
            Err(oauth::TokenError::Other(e)) => Err(e),
        }
    }

    /// What disk says about the grant holding `refresh_token` ([`oauth::on_disk`]).
    /// Unknown — no config path, or a config that can't be read — counts as
    /// unchanged.
    async fn disk_verdict(&self, refresh_token: &str, client_id: &str) -> OnDisk {
        let Some(path) = self.state.lock().await.persist_to.clone() else {
            return OnDisk::Unchanged;
        };
        match Config::load(&path) {
            Ok(cfg) => oauth::on_disk(refresh_token, client_id, cfg.auth.as_ref()),
            Err(_) => OnDisk::Unchanged,
        }
    }

    async fn set_auth_in_memory(&self, auth: Option<Auth>) {
        self.state.lock().await.auth = auth;
    }

    /// Replace the in-memory credential with `disk`, unless this process has moved
    /// on from `refresh_token` meanwhile.
    async fn adopt_if_still(&self, refresh_token: &str, disk: Option<Auth>) {
        let mut state = self.state.lock().await;
        if holds_refresh_token(state.auth.as_ref(), refresh_token) {
            state.auth = disk;
        }
    }

    async fn mark_gone_in_memory(&self, refresh_token: &str, why: &str) {
        let mut state = self.state.lock().await;
        if holds_refresh_token(state.auth.as_ref(), refresh_token)
            && let Some(Auth::OAuth { grant_gone, .. }) = &mut state.auth
        {
            *grant_gone = Some(why.to_string());
        }
    }

    /// Persist a rotated pair — only over the grant and refresh token it was
    /// rotated from. If disk holds anything else, another process replaced or
    /// removed the credential meanwhile: that is newer, so it is adopted, never
    /// overwritten (and never resurrected after a logout).
    async fn persist_refreshed(&self, spent: &str, client_id: &str, fresh: Auth) -> Result<()> {
        let mut state = self.state.lock().await;
        let Some(path) = state.persist_to.clone() else {
            state.auth = Some(fresh);
            return Ok(());
        };
        let mut superseded = None;
        Config::update(&path, |cfg| {
            match oauth::on_disk(spent, client_id, cfg.auth.as_ref()) {
                OnDisk::Unchanged => {
                    cfg.set_auth(Some(fresh.clone()));
                    true
                }
                OnDisk::Superseded(disk) => {
                    superseded = Some(disk);
                    false
                }
            }
        })?;
        state.auth = match superseded {
            None => Some(fresh),
            Some(disk) => disk,
        };
        Ok(())
    }

    /// Record on disk (best effort) that `refresh_token`'s grant is gone — again
    /// only if disk still holds exactly that grant and token.
    async fn persist_gone(&self, refresh_token: &str, client_id: &str, why: &str) {
        let Some(path) = self.state.lock().await.persist_to.clone() else {
            return;
        };
        let _ = Config::update(&path, |cfg| {
            if !matches!(
                oauth::on_disk(refresh_token, client_id, cfg.auth.as_ref()),
                OnDisk::Unchanged
            ) {
                return false;
            }
            if let Some(Auth::OAuth { grant_gone, .. }) = &mut cfg.auth {
                *grant_gone = Some(why.to_string());
            }
            true
        });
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
            Config::update(&path, |cfg| {
                cfg.set_auth(auth);
                true
            })?;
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
        // Sent anonymously (`send_anonymous`), so the hint must not be the stored
        // credential's.
        let resp = expect_success(resp, CredKind::None).await?;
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
                if let Some(origin) = bound_elsewhere(Some(oauth_auth), &self.base_url) {
                    warning = Some(format!(
                        "this OAuth sign-in belongs to {origin}, so it was not revoked from \
                         here — remove it under Connected apps on the API & apps page at \
                         {origin}"
                    ));
                } else if let Err(e) = self.revoke_oauth(oauth_auth).await {
                    warning = Some(format!(
                        "could not revoke the OAuth grant on the server ({e:#}); it may \
                         remain until it expires — remove it under Connected apps on the \
                         API & apps page"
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
        oauth::revoke(
            &self.oauth_http,
            revocation_endpoint,
            client_id,
            refresh_token,
        )
        .await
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

/// Turn a non-2xx response into a friendly error, parsing
/// `{ "error": string, "code"?: string }`.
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
    let parsed = serde_json::from_str::<serde_json::Value>(&body).ok();
    let field = |name: &str| {
        parsed
            .as_ref()
            .and_then(|v| v.get(name).and_then(|e| e.as_str()).map(String::from))
    };
    // `code`: the server's machine-readable reason, absent from older servers.
    let code = field("code");
    let message = field("error").unwrap_or_else(|| {
        if body.trim().is_empty() {
            status
                .canonical_reason()
                .unwrap_or("request failed")
                .to_string()
        } else {
            body.chars().take(300).collect()
        }
    });

    if status == StatusCode::TOO_MANY_REQUESTS
        && let Some(s) = &retry_after
    {
        return Err(anyhow!("rate limited (429): {message}; retry after {s}s"));
    }
    let hint = failure_hint(status, kind, code.as_deref(), &message);
    Err(anyhow!("{} ({}){}", message, status.as_u16(), hint))
}

/// Why the server refused a credential with a `403`, as far as the CLI can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    /// A read-only API key or OAuth grant attempted a write.
    ReadOnly,
    /// A delegated credential (API key or OAuth token) hit a session-only route.
    SessionOnly,
}

/// The refusal reason: the server's machine-readable `code` when it sends one we
/// know, otherwise (an older server, or a code this CLI predates) the English
/// wording of its message.
fn refusal(code: Option<&str>, message: &str) -> Option<Refusal> {
    match code {
        Some("read_only_credential") => Some(Refusal::ReadOnly),
        Some("session_required") => Some(Refusal::SessionOnly),
        _ if message.contains("read-only access") => Some(Refusal::ReadOnly),
        _ if message.contains("cannot use this route") => Some(Refusal::SessionOnly),
        _ => None,
    }
}

/// The hint appended to an error: what the user can do about it, given the
/// credential the request was sent with and — for a `403` under an OAuth grant —
/// why the server refused it (a read-only grant writing vs. a session-only route).
fn failure_hint(
    status: StatusCode,
    kind: CredKind,
    code: Option<&str>,
    message: &str,
) -> &'static str {
    let oauth = matches!(kind, CredKind::OAuthRead | CredKind::OAuthWrite);
    match status {
        StatusCode::UNAUTHORIZED if oauth => {
            " (the OAuth sign-in was not accepted — run `tcglense login` again)"
        }
        StatusCode::UNAUTHORIZED => {
            " (not authenticated — run `tcglense login` or `tcglense auth key <tcgl_…>`)"
        }
        StatusCode::FORBIDDEN if oauth => match refusal(code, message) {
            Some(Refusal::ReadOnly) => {
                " (this OAuth sign-in is read-only: run `tcglense login` to grant write access)"
            }
            Some(Refusal::SessionOnly) => {
                " (an OAuth sign-in can't do this: it needs a full session — run `tcglense login --session`)"
            }
            // Some other refusal (signups closed, …): not about the credential.
            None => "",
        },
        StatusCode::FORBIDDEN => {
            " (forbidden — the credential lacks the required scope; writes need a read_write key, and key management needs `tcglense login --session`)"
        }
        StatusCode::TOO_MANY_REQUESTS => " (rate limited)",
        _ => "",
    }
}

/// The origin `auth` belongs to when it is an OAuth credential issued by an
/// origin other than `base_url`'s (a credential whose endpoint doesn't parse
/// belongs nowhere, so it too is "elsewhere").
fn bound_elsewhere(auth: Option<&Auth>, base_url: &str) -> Option<String> {
    let auth @ Auth::OAuth { token_endpoint, .. } = auth? else {
        return None;
    };
    let base = oauth::origin_of(base_url);
    match oauth::credential_origin(auth) {
        Some(origin) if Some(&origin) == base.as_ref() => None,
        Some(origin) => Some(origin),
        None => Some(token_endpoint.chars().take(200).collect()),
    }
}

/// The error for an authenticated request made with `--url` (or a config) naming
/// a different server from the one an OAuth sign-in belongs to.
fn foreign_origin_message(origin: &str, base_url: &str) -> String {
    let here = oauth::origin_of(base_url).unwrap_or_else(|| base_url.to_string());
    format!(
        "not authenticated at {here}: your OAuth sign-in belongs to {origin} and is never \
         sent to another server. Run the command against {origin} (`--url {origin}`, or \
         `tcglense config url {origin}`), or sign in to {here} with `tcglense login`."
    )
}

fn holds_refresh_token(auth: Option<&Auth>, token: &str) -> bool {
    matches!(auth, Some(Auth::OAuth { refresh_token, .. }) if refresh_token == token)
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
    use crate::test_support::{Reply, Seen, Stub, stub};

    const NEW_PAIR: &str = r#"{"access_token":"tcgo_new","token_type":"Bearer","expires_in":3600,"refresh_token":"tcgr_new","scope":"read write"}"#;
    const ME: &str = r#"{"user":{"id":1,"email":"a@b.c","created_at":"2026-01-01T00:00:00Z","username":null,"discriminator":null,"handle":null,"currency":"USD","accent":"pink"}}"#;

    fn new_client(base: &str, auth: Auth, path: &std::path::Path) -> Client {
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
            grant_gone: None,
        }
    }

    fn temp_config(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tcglense-client-test-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("config.json")
    }

    fn save(path: &std::path::Path, auth: Option<Auth>) {
        Config::new(None, auth).save(path).unwrap();
    }

    fn stored(path: &std::path::Path) -> Option<Auth> {
        Config::load(path).unwrap().auth
    }

    fn cleanup(path: &std::path::Path) {
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    fn bearer_of(r: &Seen) -> Option<String> {
        r.header("authorization").map(str::to_string)
    }

    /// A stub API: `/api/oauth/token` answers `token(status, body)` (counting
    /// hits), `/api/auth/me` is `200` only for `Bearer tcgo_new`, `/api/games` is
    /// public.
    async fn api(token: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> Stub {
        stub(move |r| {
            if r.path.starts_with("/api/oauth/token") {
                token(r)
            } else if r.path.starts_with("/api/auth/me") {
                if r.header("authorization") == Some("Bearer tcgo_new") {
                    Reply::json(200, ME)
                } else {
                    Reply::json(401, r#"{"error":"unauthorized"}"#)
                }
            } else if r.path.starts_with("/api/games") {
                Reply::json(200, r#"{"data":[]}"#)
            } else {
                Reply::json(404, r#"{"error":"not found"}"#)
            }
        })
        .await
    }

    #[tokio::test]
    async fn refresh_persists_the_rotated_pair_and_names_the_resource() {
        let srv = api(|_| Reply::json(200, NEW_PAIR)).await;
        let base = srv.base.clone();
        let path = temp_config("ok");
        save(&path, Some(grant(&base, "tcgo_old", "tcgr_old")));
        let client = new_client(&base, grant(&base, "tcgo_old", "tcgr_old"), &path);
        client
            .oauth_refresh(RefreshTrigger::Rejected(Some("tcgo_old".into())))
            .await
            .unwrap();
        assert_eq!(client.bearer().await.as_deref(), Some("tcgo_new"));
        match stored(&path) {
            Some(Auth::OAuth {
                access_token,
                refresh_token,
                expires_at,
                ..
            }) => {
                assert_eq!(access_token, "tcgo_new");
                assert_eq!(refresh_token, "tcgr_new");
                assert!(expires_at.is_some());
            }
            other => panic!("{other:?}"),
        }
        let body = srv.requests()[0].body.clone();
        assert!(body.contains("grant_type=refresh_token"), "{body}");
        assert!(body.contains("refresh_token=tcgr_old"), "{body}");
        let resource = format!("{base}/api")
            .replace(':', "%3A")
            .replace('/', "%2F");
        assert!(body.contains(&format!("resource={resource}")), "{body}");
        cleanup(&path);
    }

    #[tokio::test]
    async fn a_401_refreshes_then_replays_with_the_new_bearer() {
        let srv = api(|_| Reply::json(200, NEW_PAIR)).await;
        let path = temp_config("replay");
        save(&path, Some(grant(&srv.base, "tcgo_old", "tcgr_old")));
        let client = new_client(&srv.base, grant(&srv.base, "tcgo_old", "tcgr_old"), &path);
        let me: serde_json::Value = client.get_json("/api/auth/me", &[]).await.unwrap();
        assert_eq!(me["user"]["email"], "a@b.c");
        let me_calls: Vec<_> = srv
            .requests()
            .into_iter()
            .filter(|r| r.path.starts_with("/api/auth/me"))
            .collect();
        assert_eq!(me_calls.len(), 2);
        assert_eq!(bearer_of(&me_calls[0]).as_deref(), Some("Bearer tcgo_old"));
        assert_eq!(bearer_of(&me_calls[1]).as_deref(), Some("Bearer tcgo_new"));
        assert!(
            matches!(stored(&path), Some(Auth::OAuth { refresh_token, .. }) if refresh_token == "tcgr_new")
        );
        cleanup(&path);
    }

    #[tokio::test]
    async fn a_token_about_to_expire_is_refreshed_before_the_request() {
        let srv = api(|_| Reply::json(200, NEW_PAIR)).await;
        let path = temp_config("proactive");
        let mut auth = grant(&srv.base, "tcgo_old", "tcgr_old");
        if let Auth::OAuth { expires_at, .. } = &mut auth {
            *expires_at = Some(oauth::now_unix() + 10);
        }
        save(&path, Some(auth.clone()));
        let client = new_client(&srv.base, auth, &path);
        let _: serde_json::Value = client.get_json("/api/auth/me", &[]).await.unwrap();
        let reqs = srv.requests();
        assert!(reqs[0].path.starts_with("/api/oauth/token"), "{reqs:?}");
        assert_eq!(srv.hits("/api/auth/me"), 1, "no 401 round trip");
        assert_eq!(bearer_of(&reqs[1]).as_deref(), Some("Bearer tcgo_new"));
        cleanup(&path);
    }

    #[tokio::test]
    async fn invalid_grant_after_another_process_rotated_adopts_the_stored_pair() {
        // The "other process" wins the race but stores its pair only *after* our
        // refusal arrives: the poll has to wait for it.
        let path = temp_config("race");
        let path_srv = path.clone();
        let base_cell = Arc::new(std::sync::Mutex::new(String::new()));
        let base_srv = base_cell.clone();
        let srv = api(move |_| {
            let base = base_srv.lock().unwrap().clone();
            let path = path_srv.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(600));
                save(&path, Some(grant(&base, "tcgo_theirs", "tcgr_theirs")));
            });
            Reply::json(
                400,
                r#"{"error":"invalid_grant","error_description":"refresh token already used"}"#,
            )
        })
        .await;
        *base_cell.lock().unwrap() = srv.base.clone();
        save(&path, Some(grant(&srv.base, "tcgo_old", "tcgr_old")));
        let client = new_client(&srv.base, grant(&srv.base, "tcgo_old", "tcgr_old"), &path);
        let started = std::time::Instant::now();
        client
            .oauth_refresh(RefreshTrigger::Rejected(Some("tcgo_old".into())))
            .await
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(500));
        assert_eq!(client.bearer().await.as_deref(), Some("tcgo_theirs"));
        assert!(matches!(
            stored(&path),
            Some(Auth::OAuth {
                grant_gone: None,
                ..
            })
        ));
        cleanup(&path);
    }

    #[tokio::test]
    async fn a_pair_already_rotated_on_disk_is_adopted_without_spending_ours() {
        let srv = api(|_| Reply::json(500, "{}")).await;
        let path = temp_config("pre");
        save(&path, Some(grant(&srv.base, "tcgo_theirs", "tcgr_theirs")));
        let client = new_client(&srv.base, grant(&srv.base, "tcgo_old", "tcgr_old"), &path);
        client
            .oauth_refresh(RefreshTrigger::Rejected(Some("tcgo_old".into())))
            .await
            .unwrap();
        assert_eq!(client.bearer().await.as_deref(), Some("tcgo_theirs"));
        assert_eq!(srv.hits("/api/oauth/token"), 0);
        cleanup(&path);
    }

    #[tokio::test]
    async fn a_credential_replaced_on_disk_is_adopted_not_refreshed() {
        let srv = api(|_| Reply::json(200, NEW_PAIR)).await;
        let path = temp_config("replaced");
        let key = Auth::ApiKey {
            key: "tcgl_new".into(),
            scope: None,
        };
        save(&path, Some(key));
        let client = new_client(&srv.base, grant(&srv.base, "tcgo_old", "tcgr_old"), &path);
        client
            .oauth_refresh(RefreshTrigger::Rejected(Some("tcgo_old".into())))
            .await
            .unwrap();
        assert_eq!(client.bearer().await.as_deref(), Some("tcgl_new"));
        assert_eq!(srv.hits("/api/oauth/token"), 0);
        assert!(matches!(stored(&path), Some(Auth::ApiKey { .. })));
        cleanup(&path);
    }

    #[tokio::test]
    async fn a_rotated_pair_never_overwrites_a_credential_replaced_meanwhile() {
        // While our refresh is in flight, another process stores an API key (or
        // logs out): the rotated pair must not be written over it.
        for replacement in [
            Some(Auth::ApiKey {
                key: "tcgl_theirs".into(),
                scope: None,
            }),
            None,
        ] {
            let path = temp_config("cas");
            let path_srv = path.clone();
            let replacement_srv = replacement.clone();
            let srv = api(move |_| {
                save(&path_srv, replacement_srv.clone());
                Reply::json(200, NEW_PAIR)
            })
            .await;
            save(&path, Some(grant(&srv.base, "tcgo_old", "tcgr_old")));
            let client = new_client(&srv.base, grant(&srv.base, "tcgo_old", "tcgr_old"), &path);
            client
                .oauth_refresh(RefreshTrigger::Rejected(Some("tcgo_old".into())))
                .await
                .unwrap();
            match (&replacement, stored(&path), client.current_auth().await) {
                (Some(_), Some(Auth::ApiKey { key, .. }), Some(Auth::ApiKey { key: mem, .. })) => {
                    assert_eq!(key, "tcgl_theirs");
                    assert_eq!(mem, "tcgl_theirs");
                }
                (None, None, None) => {}
                other => panic!("{other:?}"),
            }
            cleanup(&path);
        }
    }

    #[tokio::test]
    async fn a_dead_grant_is_recorded_and_never_retried() {
        let srv = api(|_| {
            Reply::json(
                400,
                r#"{"error":"invalid_grant","error_description":"revoked"}"#,
            )
        })
        .await;
        let path = temp_config("gone");
        save(&path, Some(grant(&srv.base, "tcgo_old", "tcgr_old")));
        let client = new_client(&srv.base, grant(&srv.base, "tcgo_old", "tcgr_old"), &path);
        let err = client
            .get_json::<serde_json::Value>("/api/auth/me", &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no longer valid") && err.contains("tcglense login"),
            "{err}"
        );
        assert!(
            !err.contains("tcgr_old") && !err.contains("tcgo_old"),
            "{err}"
        );
        // Kept (nothing is cleared), but marked.
        assert!(
            matches!(stored(&path), Some(Auth::OAuth { grant_gone: Some(_), refresh_token, .. }) if refresh_token == "tcgr_old")
        );
        assert_eq!(srv.hits("/api/oauth/token"), 1);

        // The same process: fails at once, no second refresh.
        let started = std::time::Instant::now();
        let err = client
            .get_json::<serde_json::Value>("/api/auth/me", &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("no longer valid"), "{err}");
        assert!(started.elapsed() < Duration::from_millis(200));
        assert_eq!(srv.hits("/api/oauth/token"), 1);

        // A later invocation with an expired token: a public route is not delayed
        // and nothing is refreshed; an authed one fails at once with the reason.
        let mut on_disk = stored(&path).unwrap();
        if let Auth::OAuth { expires_at, .. } = &mut on_disk {
            *expires_at = Some(oauth::now_unix() - 100);
        }
        save(&path, Some(on_disk.clone()));
        let later = new_client(&srv.base, on_disk, &path);
        let started = std::time::Instant::now();
        let _: serde_json::Value = later.get_json("/api/games", &[]).await.unwrap();
        let err = later
            .get_json::<serde_json::Value>("/api/auth/me", &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("revoked") && err.contains("tcglense login"),
            "{err}"
        );
        assert!(started.elapsed() < Duration::from_millis(200));
        assert_eq!(srv.hits("/api/oauth/token"), 1);
        cleanup(&path);
    }

    #[tokio::test]
    async fn a_token_endpoint_that_redirects_is_not_followed() {
        let elsewhere = stub(|_| Reply::json(200, NEW_PAIR)).await;
        let target = format!("{}/steal", elsewhere.base);
        let srv = api(move |_| Reply {
            status: 308,
            headers: vec![("Location", target.clone())],
            body: String::new(),
        })
        .await;
        let path = temp_config("redirect");
        save(&path, Some(grant(&srv.base, "tcgo_old", "tcgr_old")));
        let client = new_client(&srv.base, grant(&srv.base, "tcgo_old", "tcgr_old"), &path);
        let err = client
            .oauth_refresh(RefreshTrigger::Rejected(Some("tcgo_old".into())))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("redirect"), "{err}");
        assert_eq!(elsewhere.requests().len(), 0);
        cleanup(&path);
    }

    #[tokio::test]
    async fn an_oauth_token_is_never_sent_to_another_origin() {
        let issuer = api(|_| Reply::json(200, NEW_PAIR)).await;
        let other = stub(|r| {
            if r.path.starts_with("/api/auth/me") {
                Reply::json(401, r#"{"error":"unauthorized"}"#)
            } else {
                Reply::json(200, r#"{"data":[]}"#)
            }
        })
        .await;
        let path = temp_config("origin");
        let mut auth = grant(&issuer.base, "tcgo_old", "tcgr_old");
        if let Auth::OAuth { expires_at, .. } = &mut auth {
            *expires_at = Some(oauth::now_unix() - 1); // would want a refresh
        }
        save(&path, Some(auth.clone()));
        let client = new_client(&other.base, auth, &path);
        assert_eq!(
            client.oauth_bound_elsewhere().await.as_deref(),
            Some(issuer.base.as_str())
        );
        let _: serde_json::Value = client.get_json("/api/games", &[]).await.unwrap();
        let err = client
            .get_json::<serde_json::Value>("/api/auth/me", &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("belongs to") && err.contains(&issuer.base),
            "{err}"
        );
        assert!(other.requests().iter().all(|r| bearer_of(r).is_none()));
        assert!(
            issuer.requests().is_empty(),
            "no refresh for a foreign base"
        );
        cleanup(&path);
    }

    #[tokio::test]
    async fn logout_revokes_or_warns_and_always_clears() {
        for (status, warns) in [(200, false), (500, true)] {
            let srv = stub(move |_| Reply::json(status, "")).await;
            let path = temp_config("logout");
            save(&path, Some(grant(&srv.base, "tcgo_a", "tcgr_a")));
            let client = new_client(&srv.base, grant(&srv.base, "tcgo_a", "tcgr_a"), &path);
            let warning = client.logout().await.unwrap();
            assert_eq!(warning.is_some(), warns, "{warning:?}");
            assert!(stored(&path).is_none());
            let revoke = &srv.requests()[0];
            assert_eq!(revoke.method, "POST");
            assert!(revoke.path.starts_with("/api/oauth/revoke"));
            assert!(
                revoke.body.contains("token=tcgr_a") && revoke.body.contains("client_id=tcgc_c")
            );
            cleanup(&path);
        }
    }

    #[tokio::test]
    async fn an_anonymous_sign_in_exchange_gets_the_generic_hint() {
        let srv = stub(|_| Reply::json(401, r#"{"error":"invalid or expired code"}"#)).await;
        let path = temp_config("anon");
        let client = new_client(&srv.base, grant(&srv.base, "tcgo_a", "tcgr_a"), &path);
        let err = client
            .cli_token_exchange("c", "v")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid or expired code"), "{err}");
        assert!(!err.contains("OAuth"), "{err}");
        assert!(srv.requests().iter().all(|r| bearer_of(r).is_none()));
        cleanup(&path);
    }

    #[test]
    fn hints_follow_the_credential_and_the_servers_reason() {
        let ro = "this app was granted read-only access; re-authorise it with write access to modify data";
        let session = "an app's oauth access token cannot use this route; sign in to TCGLense to do this yourself";
        let f = StatusCode::FORBIDDEN;
        let u = StatusCode::UNAUTHORIZED;
        for kind in [CredKind::OAuthRead, CredKind::OAuthWrite] {
            // No `code` (an older server): the message's wording decides.
            assert!(failure_hint(f, kind, None, ro).contains("read-only"));
            assert!(failure_hint(f, kind, None, session).contains("tcglense login --session"));
            assert_eq!(failure_hint(f, kind, None, "signups are closed"), "");
            assert!(failure_hint(u, kind, None, "x").contains("OAuth sign-in was not accepted"));
        }
        for kind in [CredKind::None, CredKind::Session, CredKind::ApiKey] {
            assert!(failure_hint(u, kind, None, "x").contains("not authenticated"));
            assert!(failure_hint(f, kind, None, "x").contains("read_write key"));
        }
        assert_eq!(
            failure_hint(StatusCode::NOT_FOUND, CredKind::OAuthRead, None, "x"),
            ""
        );
        assert_eq!(
            failure_hint(StatusCode::TOO_MANY_REQUESTS, CredKind::None, None, "x"),
            " (rate limited)"
        );
    }

    #[test]
    fn a_known_code_decides_the_hint_over_the_message() {
        let f = StatusCode::FORBIDDEN;
        let ro = Some("read_only_credential");
        let session = Some("session_required");
        // Wording that matches neither text heuristic — or the *other* one.
        let neutral = "forbidden";
        let ro_text = "this app was granted read-only access";
        let session_text = "an app's oauth access token cannot use this route";
        for kind in [CredKind::OAuthRead, CredKind::OAuthWrite] {
            for message in [neutral, session_text] {
                let hint = failure_hint(f, kind, ro, message);
                assert!(hint.contains("OAuth sign-in is read-only"), "{hint}");
            }
            for message in [neutral, ro_text] {
                let hint = failure_hint(f, kind, session, message);
                assert!(hint.contains("tcglense login --session"), "{hint}");
                assert!(!hint.contains("read-only"), "{hint}");
            }
        }
        // An API key's 403 hint already covers both reasons (a read_write key for
        // writes, a session for key management); a code keeps it.
        for kind in [CredKind::ApiKey, CredKind::Session, CredKind::None] {
            for code in [ro, session] {
                let hint = failure_hint(f, kind, code, neutral);
                assert!(hint.contains("read_write key"), "{hint}");
                assert!(!hint.contains("OAuth"), "{hint}");
            }
        }
        // An unrecognised code never yields a wrong hint: the message decides.
        let unknown = Some("some_future_reason");
        for kind in [CredKind::OAuthRead, CredKind::OAuthWrite] {
            assert_eq!(failure_hint(f, kind, unknown, neutral), "");
            assert!(failure_hint(f, kind, unknown, ro_text).contains("read-only"));
            assert!(failure_hint(f, kind, unknown, session_text).contains("--session"));
        }
        assert!(failure_hint(f, CredKind::ApiKey, unknown, neutral).contains("read_write key"));
        // A code on another status changes nothing.
        assert_eq!(
            failure_hint(StatusCode::NOT_FOUND, CredKind::OAuthRead, session, neutral),
            ""
        );
    }

    #[tokio::test]
    async fn a_403_bodys_code_reaches_the_hint() {
        let srv = stub(|_| {
            Reply::json(
                403,
                r#"{"error":"not allowed here","code":"session_required"}"#,
            )
        })
        .await;
        let path = temp_config("code403");
        let client = new_client(&srv.base, grant(&srv.base, "tcgo_a", "tcgr_a"), &path);
        let err = client
            .get_json::<serde_json::Value>("/api/x", &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("not allowed here (403)"), "{err}");
        assert!(err.contains("tcglense login --session"), "{err}");
        cleanup(&path);
    }

    #[test]
    fn cred_kind_tracks_the_granted_scope() {
        let mut auth = grant("https://x", "a", "r");
        assert_eq!(CredKind::of(Some(&auth)), CredKind::OAuthWrite);
        if let Auth::OAuth { scope, .. } = &mut auth {
            *scope = "read".into();
        }
        assert_eq!(CredKind::of(Some(&auth)), CredKind::OAuthRead);
        assert_eq!(CredKind::of(None), CredKind::None);
    }
}
