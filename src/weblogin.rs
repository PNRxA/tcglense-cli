//! Browser-based sign-in over a **loopback** redirect (RFC 8252) with PKCE, so
//! no `tcglense login` flavour ever takes a password in the terminal.
//!
//! The CLI binds a short-lived HTTP listener on `127.0.0.1:<random port>` and
//! opens the browser to an authorization page carrying that loopback
//! `redirect_uri`, an anti-CSRF `state`, and a PKCE `code_challenge` derived from a
//! private `verifier`. The user authenticates + approves in the browser; the page
//! redirects back to the loopback URL with a one-time `code`, which the CLI then
//! exchanges (presenting the verifier) for a credential. Because the verifier never
//! leaves the CLI, a code observed on the loopback URL is useless to anyone else.
//!
//! Two flows share this module's [`Loopback`] listener, [`Pkce`] secrets and
//! callback handling:
//!
//! - the site's own sign-in (`tcglense login --session`, [`BrowserLogin`]): the SPA's
//!   `/cli-login` page, a hex `SHA-256(verifier)` challenge, and a session result;
//! - OAuth 2.1 (`tcglense login`, the default, [`crate::oauth`]): the discovered
//!   `authorization_endpoint`, an S256 (`BASE64URL-NOPAD(SHA-256)`) challenge, and
//!   a callback that must also carry the expected issuer (`iss`, RFC 9207) and may
//!   carry `error` / `error_description`.

use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use rand::RngCore;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

/// How long to wait for the browser round-trip before giving up. Matches the
/// server's authorization-code lifetime.
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);

/// The loopback listener the browser is redirected back to.
pub struct Loopback {
    listener: TcpListener,
    port: u16,
}

/// What a callback must carry for this listener to hand out its `code`.
pub struct CallbackCheck {
    /// The anti-CSRF nonce sent on the authorization URL, compared exactly.
    pub state: String,
    /// The issuer the callback's `iss` must equal (OAuth, RFC 9207). `None` for
    /// the site's own flow, which sends no `iss`.
    pub issuer: Option<String>,
}

impl Loopback {
    /// Bind the listener on an ephemeral `127.0.0.1` port.
    pub async fn bind() -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("could not open a local port to receive the login redirect")?;
        let port = listener
            .local_addr()
            .context("could not read the local login port")?
            .port();
        Ok(Self { listener, port })
    }

    /// The redirect URI an OAuth client registers: loopback redirects match on any
    /// port (RFC 8252 §7.3), so the ephemeral port is only named at authorize time.
    pub fn portless_redirect_uri() -> String {
        format!("http://127.0.0.1{CALLBACK_PATH}")
    }

    /// The loopback URL the browser is told to return to (port included).
    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}{CALLBACK_PATH}", self.port)
    }

    /// Wait for the browser to hit the loopback `/callback`, validate it against
    /// `check`, and return the one-time authorization `code`. Times out after
    /// [`CALLBACK_TIMEOUT`]; a user cancellation comes back as an `error` param.
    pub async fn wait_for_code(&self, check: &CallbackCheck) -> Result<String> {
        timeout(CALLBACK_TIMEOUT, self.accept_callback(check))
            .await
            .map_err(|_| {
                anyhow!(
                    "timed out waiting for the browser sign-in (no response in 5 minutes); \
                     run the command again to retry"
                )
            })?
    }

    /// Accept loopback connections concurrently until one carries a definitive
    /// `/callback` redirect. Each connection is handled in its own task, so a
    /// stray, slow, or malformed request (a browser pre-connect, a favicon probe,
    /// or a local process poking the port) can neither block nor abort the login —
    /// only the outer [`CALLBACK_TIMEOUT`] is fatal. The first connection carrying
    /// our `state` plus a `code` (or an `error`) resolves the flow.
    async fn accept_callback(&self, check: &CallbackCheck) -> Result<String> {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<String>>(4);
        let check = std::sync::Arc::new(CallbackCheck {
            state: check.state.clone(),
            issuer: check.issuer.clone(),
        });
        loop {
            tokio::select! {
                // The first definitive outcome from any handled connection wins.
                Some(outcome) = rx.recv() => return outcome,
                accepted = self.listener.accept() => {
                    let (stream, _) = accepted
                        .context("failed to accept the login redirect connection")?;
                    let check = check.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        if let Some(outcome) = process_connection(stream, &check).await {
                            let _ = tx.send(outcome).await;
                        }
                    });
                }
            }
        }
    }
}

const CALLBACK_PATH: &str = "/callback";

/// The PKCE verifier: 64 hex chars from the OS CSPRNG — inside RFC 7636's
/// unreserved alphabet and its 43–128 length bounds, so it serves both flows.
pub struct Pkce {
    pub verifier: String,
}

impl Pkce {
    pub fn new() -> Self {
        Self {
            verifier: random_secret(),
        }
    }

    /// The site flow's challenge: `SHA-256(verifier)` in hex.
    pub fn challenge_hex(&self) -> String {
        hex::encode(Sha256::digest(self.verifier.as_bytes()))
    }

    /// The OAuth S256 challenge: `BASE64URL-NOPAD(SHA-256(verifier))`.
    pub fn challenge_s256(&self) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Sha256::digest(self.verifier.as_bytes()))
    }
}

/// One in-progress site sign-in (`tcglense login --session`): the loopback listener plus
/// the PKCE + CSRF secrets that bind the eventual code exchange to this exact CLI
/// invocation.
pub struct BrowserLogin {
    loopback: Loopback,
    /// Anti-CSRF nonce echoed back on the loopback redirect.
    state: String,
    /// The PKCE secrets — the verifier is presented only at the token exchange.
    pub pkce: Pkce,
}

impl BrowserLogin {
    /// Bind the loopback listener and mint fresh PKCE + CSRF secrets.
    pub async fn bind() -> Result<Self> {
        Ok(Self {
            loopback: Loopback::bind().await?,
            state: random_secret(),
            pkce: Pkce::new(),
        })
    }

    /// The absolute sign-in URL to open in the browser, against `site_base` (the
    /// origin that serves the SPA — the same origin the CLI talks to).
    pub fn authorize_url(&self, site_base: &str, client_name: &str) -> Result<String> {
        let base = site_base.trim_end_matches('/');
        let mut url = reqwest::Url::parse(&format!("{base}/cli-login"))
            .with_context(|| format!("invalid base URL: {site_base}"))?;
        url.query_pairs_mut()
            .append_pair("redirect_uri", &self.loopback.redirect_uri())
            .append_pair("state", &self.state)
            .append_pair("code_challenge", &self.pkce.challenge_hex())
            .append_pair("name", client_name);
        Ok(url.to_string())
    }

    /// Wait for the loopback redirect and return the one-time code.
    pub async fn wait_for_code(&self) -> Result<String> {
        self.loopback
            .wait_for_code(&CallbackCheck {
                state: self.state.clone(),
                issuer: None,
            })
            .await
    }
}

/// What to do with one loopback request: the response to send back, and — only
/// for a callback carrying our exact `state` — the definitive outcome.
struct Verdict {
    status: u16,
    page: &'static str,
    outcome: Option<Result<String>>,
}

impl Verdict {
    fn ignore(status: u16) -> Self {
        Verdict {
            status,
            page: PAGE_ERROR,
            outcome: None,
        }
    }
}

/// Handle one loopback connection; see [`judge_callback`].
async fn process_connection(
    mut stream: TcpStream,
    check: &CallbackCheck,
) -> Option<Result<String>> {
    let target = read_request_target(&mut stream).await?;
    let verdict = judge_callback(&target, check);
    respond(&mut stream, verdict.status, verdict.page).await;
    verdict.outcome
}

/// Judge one request target (`/callback?…`). Only a `/callback` carrying our exact
/// `state` yields an outcome that ends the flow; anything else (a non-callback
/// path, an unparseable request, or a wrong/missing `state`) is ignored so a stray
/// or forged local request can neither abort the login nor be handed the code.
/// With an expected issuer (OAuth), a callback whose `iss` is missing or different
/// is a definitive failure — the code it carries is never returned (RFC 9207
/// mix-up defence). The pages served are static: no query value is ever echoed.
fn judge_callback(target: &str, check: &CallbackCheck) -> Verdict {
    // Resolve the path + query against a dummy base to reuse the URL parser.
    let Ok(url) = reqwest::Url::parse(&format!("http://127.0.0.1{target}")) else {
        return Verdict::ignore(400);
    };
    if url.path() != CALLBACK_PATH {
        return Verdict::ignore(404);
    }

    let mut code = None;
    let mut state = None;
    let mut error = None;
    let mut error_description = None;
    let mut iss = None;
    for (k, v) in url.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => error = Some(v.into_owned()),
            "error_description" => error_description = Some(v.into_owned()),
            "iss" => iss = Some(v.into_owned()),
            _ => {}
        }
    }

    // Ignore any callback whose state doesn't match ours — checked before honoring
    // `error`, so a stray `?error=…` (with no/wrong state) can't abort the login.
    if state.as_deref() != Some(check.state.as_str()) {
        return Verdict::ignore(400);
    }

    if let Some(expected) = &check.issuer {
        let matches = iss
            .as_deref()
            .is_some_and(|i| i.trim_end_matches('/') == expected.trim_end_matches('/'));
        if !matches {
            return Verdict {
                status: 400,
                page: PAGE_ERROR,
                outcome: Some(Err(anyhow!(
                    "the sign-in redirect did not come from the expected server \
                     (its `iss` was {}); refusing it",
                    match &iss {
                        Some(i) => format!("`{}`", sanitize(i)),
                        None => "missing".to_string(),
                    }
                ))),
            };
        }
    }

    if let Some(err) = error {
        let err = sanitize(&err);
        // Only a denial is the user cancelling; any other error is a failure the
        // browser tab must not describe as "cancelled".
        let (page, message) = if err == "access_denied" {
            (
                PAGE_DENIED,
                "sign-in was declined in the browser (access_denied)".to_string(),
            )
        } else {
            (
                PAGE_ERROR,
                match error_description.as_deref().map(sanitize) {
                    Some(d) if !d.is_empty() => {
                        format!("the server refused the sign-in: {err}: {d}")
                    }
                    _ => format!("the server refused the sign-in ({err})"),
                },
            )
        };
        return Verdict {
            status: 400,
            page,
            outcome: Some(Err(anyhow!(message))),
        };
    }

    match code {
        Some(code) if !code.is_empty() => Verdict {
            status: 200,
            page: PAGE_OK,
            outcome: Some(Ok(code)),
        },
        _ => Verdict {
            status: 400,
            page: PAGE_ERROR,
            outcome: Some(Err(anyhow!("login redirect carried no authorization code"))),
        },
    }
}

/// Make an attacker-controllable callback value safe to print in a terminal: no
/// control characters (escape sequences), bounded length.
fn sanitize(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(200).collect()
}

/// A best-effort label for the device, shown on the browser consent screen (and,
/// for an OAuth sign-in, under "Connected apps" on the API & apps page).
pub fn client_label() -> String {
    let host = std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok()) // Windows
        // `$HOSTNAME` is a shell variable that is usually not exported.
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|h| {
            h.trim()
                .chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect::<String>()
        })
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "this computer".to_string());
    format!("tcglense CLI on {host}")
}

/// Open `url` in the user's default browser (best effort).
pub fn open_browser(url: &str) -> Result<()> {
    webbrowser::open(url).map_err(|e| anyhow!("could not open a browser: {e}"))?;
    Ok(())
}

/// 32 CSPRNG bytes (the OS-seeded `rand::rng()`), hex-encoded (64 chars) — the same shape as the
/// server's opaque secrets; used for both `state` and the PKCE verifier.
pub fn random_secret() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Read the HTTP request line (up to the first CRLF) and return the request
/// target — the path+query, e.g. `/callback?code=…`. Accumulates across reads so a
/// segmented request line still parses. `None` on an empty, stalled, oversized, or
/// otherwise unusable connection (the caller then ignores it).
async fn read_request_target(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
            let line = String::from_utf8_lossy(&buf[..pos]);
            // "GET /callback?... HTTP/1.1" — the second whitespace-separated token.
            return line.split_whitespace().nth(1).map(str::to_string);
        }
        // The request line for our tiny callback is well under this; a junk flood
        // that never sends a CRLF is dropped rather than buffered unboundedly.
        if buf.len() > 8192 {
            return None;
        }
        let n = match timeout(Duration::from_secs(5), stream.read(&mut chunk)).await {
            Ok(Ok(n)) => n,
            _ => return None, // a stalled read or an I/O error — ignore this connection
        };
        if n == 0 {
            return None; // closed before a full request line
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Write a minimal HTTP response with an HTML body, then close. Best-effort: a
/// browser that already navigated away shouldn't fail the login.
async fn respond(stream: &mut TcpStream, status: u16, body: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        _ => "Not Found",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
}

const PAGE_OK: &str = "<!doctype html><html><head><meta charset=\"utf-8\">\
<title>Signed in</title><style>body{font-family:system-ui,sans-serif;max-width:32rem;\
margin:6rem auto;padding:0 1.5rem;text-align:center;color:#1a1a1a}h1{font-size:1.4rem}\
p{color:#555}</style></head><body><h1>You're signed in \u{2705}</h1>\
<p>You can close this tab and return to the terminal.</p></body></html>";

const PAGE_ERROR: &str = "<!doctype html><html><head><meta charset=\"utf-8\">\
<title>Sign-in error</title><style>body{font-family:system-ui,sans-serif;max-width:32rem;\
margin:6rem auto;padding:0 1.5rem;text-align:center;color:#1a1a1a}h1{font-size:1.4rem}\
p{color:#555}</style></head><body><h1>Sign-in failed</h1>\
<p>Something went wrong. Return to the terminal and try again.</p></body></html>";

const PAGE_DENIED: &str = "<!doctype html><html><head><meta charset=\"utf-8\">\
<title>Sign-in cancelled</title><style>body{font-family:system-ui,sans-serif;max-width:32rem;\
margin:6rem auto;padding:0 1.5rem;text-align:center;color:#1a1a1a}h1{font-size:1.4rem}\
p{color:#555}</style></head><body><h1>Sign-in cancelled</h1>\
<p>You can close this tab and return to the terminal.</p></body></html>";

#[cfg(test)]
mod tests {
    use super::*;

    fn check(issuer: Option<&str>) -> CallbackCheck {
        CallbackCheck {
            state: "s1".into(),
            issuer: issuer.map(str::to_string),
        }
    }

    #[test]
    fn s256_challenge_matches_rfc7636_vector() {
        // RFC 7636 Appendix B.
        let pkce = Pkce {
            verifier: "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".into(),
        };
        assert_eq!(
            pkce.challenge_s256(),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn verifier_is_a_valid_pkce_verifier() {
        let v = Pkce::new().verifier;
        assert!((43..=128).contains(&v.len()));
        assert!(
            v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
        );
        assert_ne!(v, Pkce::new().verifier);
        assert_eq!(Pkce::new().challenge_s256().len(), 43);
    }

    #[test]
    fn site_flow_accepts_code_with_matching_state() {
        let v = judge_callback("/callback?code=abc&state=s1", &check(None));
        assert_eq!(v.status, 200);
        assert_eq!(v.outcome.unwrap().unwrap(), "abc");
    }

    #[test]
    fn wrong_or_missing_state_is_ignored_not_fatal() {
        for t in [
            "/callback?code=abc&state=s2",
            "/callback?code=abc",
            "/callback?error=access_denied",
            "/callback?code=abc&state=S1",
        ] {
            let v = judge_callback(t, &check(Some("https://x")));
            assert!(v.outcome.is_none(), "{t}");
        }
        assert!(
            judge_callback("/favicon.ico", &check(None))
                .outcome
                .is_none()
        );
    }

    #[test]
    fn oauth_requires_matching_iss() {
        let ok = judge_callback(
            "/callback?code=abc&state=s1&iss=https%3A%2F%2Fx",
            &check(Some("https://x")),
        );
        assert_eq!(ok.outcome.unwrap().unwrap(), "abc");
        let ok_slash = judge_callback(
            "/callback?code=abc&state=s1&iss=https%3A%2F%2Fx%2F",
            &check(Some("https://x")),
        );
        assert_eq!(ok_slash.outcome.unwrap().unwrap(), "abc");
        for t in [
            "/callback?code=abc&state=s1",
            "/callback?code=abc&state=s1&iss=https%3A%2F%2Fevil",
        ] {
            let v = judge_callback(t, &check(Some("https://x")));
            assert_eq!(v.status, 400);
            let err = v.outcome.unwrap().unwrap_err().to_string();
            assert!(!err.contains("abc"), "the code must not leak: {err}");
        }
    }

    #[test]
    fn oauth_surfaces_denial_and_error_description() {
        let v = judge_callback(
            "/callback?error=access_denied&error_description=nope&state=s1&iss=https%3A%2F%2Fx",
            &check(Some("https://x")),
        );
        assert_eq!(v.page, PAGE_DENIED);
        let err = v.outcome.unwrap().unwrap_err().to_string();
        assert!(err.contains("declined"), "{err}");
        let v = judge_callback(
            "/callback?error=invalid_scope&error_description=bad%1b%5B31mscope&state=s1&iss=https%3A%2F%2Fx",
            &check(Some("https://x")),
        );
        assert_eq!(v.page, PAGE_ERROR, "a server error is not a cancellation");
        let err = v.outcome.unwrap().unwrap_err().to_string();
        assert!(err.contains("invalid_scope: bad[31mscope"), "{err}");
        assert!(!err.contains('\u{1b}'));
    }

    #[test]
    fn served_pages_never_echo_query_values() {
        let v = judge_callback("/callback?error=%3Cscript%3E&state=s1", &check(None));
        assert!(!v.page.contains("<script>"));
    }
}
