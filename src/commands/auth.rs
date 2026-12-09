//! Authentication + account commands: login/logout/register, API-key management,
//! currency, and username.

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand, ValueEnum};
use serde::Deserialize;

use super::Ctx;
use crate::config::{Auth, Config, oauth_access_label, oauth_scope_can_write};
use crate::models::{ApiKeyList, CreatedApiKey, User, UsernameAvailability};
use crate::output::apikeys_table;

// -- arg types --------------------------------------------------------------

#[derive(Debug, Args)]
pub struct LoginArgs {
    /// Print the sign-in URL instead of opening a browser (for headless / SSH use).
    #[arg(long)]
    pub no_browser: bool,
    /// Require an OAuth sign-in (the default flow): fail if the server doesn't
    /// offer OAuth instead of falling back to a full-session sign-in.
    #[arg(long, conflicts_with = "session")]
    pub oauth: bool,
    /// Sign in with a full session instead of OAuth: needed for the session-only
    /// commands (`api-keys …`).
    #[arg(long)]
    pub session: bool,
    /// Request read-only OAuth access (the default asks to read and modify). Never
    /// falls back to a full session.
    #[arg(long, conflicts_with = "session")]
    pub read_only: bool,
}

/// Which sign-in `tcglense login` runs.
#[derive(Debug)]
pub enum LoginRoute {
    OAuth(Box<crate::oauth::Metadata>),
    /// The site-session sign-in; `fallback` when it was chosen because the server
    /// offers no OAuth (the user is told so).
    Session {
        fallback: bool,
    },
}

/// The login decision, given the flags and (unless `--session`) the discovery
/// result. OAuth is the default; only a server that *doesn't offer* OAuth (not
/// one that is unreachable or failing) falls back to the session sign-in — and
/// never when OAuth was asked for explicitly (`--oauth`) or `--read-only` was (a
/// full session can't honour it, and would grant more than was asked).
pub fn route_login(
    args: &LoginArgs,
    discovery: Option<Result<crate::oauth::Metadata, crate::oauth::DiscoveryError>>,
) -> Result<LoginRoute> {
    use crate::oauth::DiscoveryError;
    if args.session {
        return Ok(LoginRoute::Session { fallback: false });
    }
    match discovery {
        None => bail!("internal error: OAuth discovery was not run"),
        Some(Ok(meta)) => Ok(LoginRoute::OAuth(Box::new(meta))),
        Some(Err(DiscoveryError::NotEnabled(_))) if !args.oauth && !args.read_only => {
            Ok(LoginRoute::Session { fallback: true })
        }
        Some(Err(e @ DiscoveryError::NotEnabled(_))) if args.read_only && !args.oauth => Err(
            anyhow!("{e} (--read-only needs OAuth: a full session can't be limited to reading)"),
        ),
        Some(Err(e)) => Err(e.into()),
    }
}

#[derive(Debug, Args)]
pub struct RegisterArgs {
    /// Email to register.
    pub email: String,
    /// Same-origin path to carry through the completion link.
    #[arg(long)]
    pub redirect: Option<String>,
    #[arg(long)]
    pub captcha: Option<String>,
}

#[derive(Debug, Args)]
pub struct CompleteArgs {
    /// The registration-completion token (from the email link or the dev bypass).
    pub token: String,
    /// The password to set (prompted securely if omitted).
    #[arg(long)]
    pub password: Option<String>,
    /// Optionally claim a public username at signup.
    #[arg(long)]
    pub username: Option<String>,
    #[arg(long)]
    pub captcha: Option<String>,
}

#[derive(Debug, Args)]
pub struct AuthArgs {
    #[command(subcommand)]
    pub command: AuthCommand,
}

#[derive(Debug, Subcommand)]
pub enum AuthCommand {
    /// Store a `tcgl_` API key as the active credential (verified against `/me`).
    Key {
        /// The `tcgl_<hex>` key.
        key: String,
        /// Note the key's scope for display (read | read_write).
        #[arg(long)]
        scope: Option<String>,
    },
}

#[derive(Debug, Args)]
pub struct ApiKeysArgs {
    #[command(subcommand)]
    pub command: ApiKeysCommand,
}

#[derive(Debug, Subcommand)]
pub enum ApiKeysCommand {
    /// List your active API keys.
    List,
    /// Mint a new API key (the plaintext is shown once).
    Create {
        /// A label for the key.
        name: String,
        /// Key scope.
        #[arg(long, value_enum, default_value_t = KeyScope::ReadWrite)]
        scope: KeyScope,
        /// Expire the key after N days (default: never).
        #[arg(long)]
        expires_in_days: Option<i64>,
        /// Also store the new key as the active credential.
        #[arg(long)]
        use_key: bool,
    },
    /// Revoke an API key by id.
    Revoke { id: i64 },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum KeyScope {
    Read,
    #[value(name = "read_write")]
    ReadWrite,
}

impl KeyScope {
    fn as_str(self) -> &'static str {
        match self {
            KeyScope::Read => "read",
            KeyScope::ReadWrite => "read_write",
        }
    }
}

#[derive(Debug, Args)]
pub struct CurrencyArgs {
    /// A supported ISO 4217 code (USD/AUD/CAD/EUR/GBP/JPY/NZD) to set; omit to show.
    pub currency: Option<String>,
}

#[derive(Debug, Args)]
pub struct UsernameArgs {
    #[command(subcommand)]
    pub command: UsernameCommand,
}

#[derive(Debug, Subcommand)]
pub enum UsernameCommand {
    /// Claim / change your public username.
    Set { username: String },
    /// Check whether a username is available.
    Check { username: String },
}

#[derive(Deserialize)]
struct MeResponse {
    user: User,
}

// -- handlers ---------------------------------------------------------------

/// Sign in through the browser. By default with OAuth ([`login_oauth`]), falling
/// back to the site-session sign-in ([`login_session`]) on a server that offers
/// no OAuth; see [`route_login`].
pub async fn login(ctx: &Ctx, args: LoginArgs) -> Result<()> {
    if !args.session && !ctx.client.persists().await {
        // An OAuth grant obtained now could be neither kept nor revoked later.
        bail!(
            "`tcglense login` stores the new sign-in in the config file, but an API key or \
             token is set for this invocation (--api-key / --token, or TCGLENSE_API_KEY / \
             TCGLENSE_TOKEN); unset it and run `tcglense login` again"
        );
    }
    let discovery = if args.session {
        None
    } else {
        Some(crate::oauth::discover(ctx.client.oauth_http(), ctx.client.base_url()).await)
    };
    match route_login(&args, discovery)? {
        LoginRoute::OAuth(meta) => login_oauth(ctx, &args, *meta).await,
        LoginRoute::Session { fallback } => {
            if fallback {
                eprintln!(
                    "This server doesn't offer OAuth sign-in; using the full-session sign-in instead."
                );
            }
            login_session(ctx, &args).await
        }
    }
}

/// The site-session sign-in (`--session`, or the fallback): open the site's
/// sign-in page (so the password is entered on the website, never in the
/// terminal) and capture the result on a loopback listener. See
/// [`crate::weblogin`] for the loopback + PKCE flow.
async fn login_session(ctx: &Ctx, args: &LoginArgs) -> Result<()> {
    let previous = ctx.client.current_auth().await;
    let flow = crate::weblogin::BrowserLogin::bind().await?;
    let label = crate::weblogin::client_label();
    let url = flow.authorize_url(ctx.client.base_url(), &label)?;
    present_sign_in_url(ctx, &url, args.no_browser);

    let code = flow.wait_for_code().await?;
    let user = ctx
        .client
        .cli_token_exchange(&code, &flow.pkce.verifier)
        .await?;
    revoke_replaced_oauth(ctx, previous).await;

    if ctx.printer.json {
        ctx.printer.json(&user)?;
    } else {
        println!("\nLogged in as {} (id {}).", user.email, user.id);
    }
    Ok(())
}

/// The OAuth sign-in: with the discovered metadata, register this CLI as a
/// public client, send the browser to the consent page, and exchange the
/// PKCE-protected code for a scoped, refreshable grant (see [`crate::oauth`]).
async fn login_oauth(ctx: &Ctx, args: &LoginArgs, meta: crate::oauth::Metadata) -> Result<()> {
    use crate::{oauth, weblogin};

    let base = ctx.client.base_url().to_string();
    let http = ctx.client.oauth_http();

    let loopback = weblogin::Loopback::bind().await?;
    let pkce = weblogin::Pkce::new();
    let state = weblogin::random_secret();
    let redirect_uri = loopback.redirect_uri();
    let requested = if args.read_only {
        oauth::SCOPE_READ
    } else {
        oauth::SCOPE_READ_WRITE
    };
    let resource = oauth::resource_url(&base);

    // A fresh client per login; one that never completes a grant is pruned
    // server-side after 24 h. Loopback redirects match on any port, so the
    // registration names none.
    let client_id = oauth::register(
        http,
        &meta,
        &weblogin::client_label(),
        &weblogin::Loopback::portless_redirect_uri(),
    )
    .await?;
    let url = oauth::authorize_url(
        &meta,
        &oauth::AuthorizeRequest {
            client_id: &client_id,
            redirect_uri: &redirect_uri,
            scope: requested,
            state: &state,
            code_challenge: &pkce.challenge_s256(),
            resource: &resource,
        },
    )?;
    present_sign_in_url(ctx, &url, args.no_browser);

    let code = loopback
        .wait_for_code(&weblogin::CallbackCheck {
            state,
            issuer: Some(meta.issuer.clone()),
        })
        .await?;
    let tokens = oauth::exchange_code(
        http,
        &meta.token_endpoint,
        &client_id,
        &code,
        &redirect_uri,
        &pkce.verifier,
        &resource,
    )
    .await
    .map_err(|e| anyhow!("could not complete the OAuth sign-in: {e}"))?;
    let auth = oauth::auth_from_tokens(
        tokens,
        &client_id,
        requested,
        &meta.token_endpoint,
        meta.revocation_endpoint(),
        oauth::now_unix(),
    )?;
    let granted = match &auth {
        Auth::OAuth { scope, .. } => scope.clone(),
        _ => requested.to_string(),
    };

    let previous = ctx.client.current_auth().await;
    if let Err(e) = ctx.client.store_auth(Some(auth.clone())).await {
        // A grant that can't be stored could never be used or revoked: end it now.
        let _ = ctx.client.revoke_oauth(&auth).await;
        return Err(e.context("could not save the OAuth sign-in (the new grant was revoked)"));
    }
    // Replace, don't pile up: the grant this login supersedes is revoked once the
    // new one is safely stored (so a denied or failed login leaves it working).
    revoke_replaced_oauth(ctx, previous).await;

    let user = ctx
        .client
        .get_json::<MeResponse>("/api/auth/me", &[])
        .await
        .map(|m| m.user)
        .ok();
    let access = oauth_access_label(&granted);
    let narrowed = !oauth_scope_can_write(&granted) && oauth_scope_can_write(requested);
    if ctx.printer.json {
        // The session login's shape (the `User`), plus what kind of sign-in it is.
        let mut out = match &user {
            Some(u) => serde_json::to_value(u)?,
            None => serde_json::json!({}),
        };
        out["credential"] = serde_json::Value::String(format!("OAuth, {access}"));
        out["scope"] = serde_json::Value::String(granted.clone());
        ctx.printer.json(&out)?;
    } else {
        match &user {
            Some(u) => println!(
                "\nLogged in as {} (id {}) with OAuth, {access}.",
                u.email, u.id
            ),
            None => println!("\nLogged in with OAuth, {access}."),
        }
        if narrowed {
            println!(
                "Read-only access was granted, so commands that change data will be refused; \
                 run `tcglense login` again to grant write access."
            );
        }
        println!(
            "This sign-in is listed under Connected apps on the API & apps page (account \
             menu → API & apps), where it can be revoked. Commands that need a full \
             session (API-key management) need `tcglense login --session`."
        );
    }
    note_if_not_default_server(ctx, &base);
    Ok(())
}

/// An OAuth sign-in belongs to the server it was made against. If that isn't the
/// server later commands go to by default (`login` ran with `--url` /
/// `TCGLENSE_URL`), say so: those commands won't present it.
fn note_if_not_default_server(ctx: &Ctx, base: &str) {
    let Ok(cfg) = Config::load(&ctx.config_path) else {
        return;
    };
    let default = cfg
        .base_url
        .unwrap_or_else(|| crate::config::DEFAULT_BASE_URL.to_string());
    let here = crate::oauth::origin_of(base);
    if here.is_some() && here != crate::oauth::origin_of(&default) {
        eprintln!(
            "Note: this sign-in belongs to {base}, but commands without --url go to {default}, \
             where it is not used. Run `tcglense config url {base}` to make {base} the default."
        );
    }
}

/// Print the sign-in URL and open the browser unless `--no-browser`. Under
/// `--json` the prompts go to stderr, so stdout stays one JSON document.
fn present_sign_in_url(ctx: &Ctx, url: &str, no_browser: bool) {
    let say = |msg: &str| {
        if ctx.printer.json {
            eprintln!("{msg}");
        } else {
            println!("{msg}");
        }
    };
    if no_browser {
        say(&format!(
            "To sign in, open this URL in your browser:\n\n  {url}\n"
        ));
    } else {
        say("Opening your browser to sign in.");
        say(&format!(
            "If it doesn't open automatically, visit:\n\n  {url}\n"
        ));
        if let Err(e) = crate::weblogin::open_browser(url) {
            eprintln!("(couldn't open a browser automatically: {e})");
        }
    }
    say("Waiting for you to authorize the sign-in in your browser…");
}

/// Best-effort revocation of an OAuth grant that a fresh login just replaced.
async fn revoke_replaced_oauth(ctx: &Ctx, previous: Option<Auth>) {
    if let Some(prev @ Auth::OAuth { .. }) = previous
        && let Err(e) = ctx.client.revoke_oauth(&prev).await
    {
        eprintln!(
            "warning: could not revoke the previous OAuth sign-in ({e:#}); remove it under \
             Connected apps on the API & apps page if it is still listed"
        );
    }
}

pub async fn logout(ctx: &Ctx) -> Result<()> {
    let was_oauth = matches!(ctx.client.current_auth().await, Some(Auth::OAuth { .. }));
    let note = match ctx.client.logout().await? {
        Some(warning) => {
            eprintln!("warning: {warning}");
            "Logged out (the local credential was cleared)."
        }
        None if was_oauth => "Logged out (the OAuth grant was revoked).",
        None => "Logged out.",
    };
    ctx.printer.note(note);
    Ok(())
}

pub async fn register(ctx: &Ctx, args: RegisterArgs) -> Result<()> {
    let mut body = serde_json::json!({ "email": args.email });
    if let Some(r) = &args.redirect {
        body["redirect"] = serde_json::Value::String(r.clone());
    }
    if let Some(c) = &args.captcha {
        body["captcha_token"] = serde_json::Value::String(c.clone());
    }
    let resp: crate::models::RegisterResponse =
        ctx.client.post_json("/api/auth/register", body).await?;
    if ctx.printer.json {
        ctx.printer.json(&resp)?;
        return Ok(());
    }
    match resp.completion_token {
        Some(token) => {
            println!("Registration started (no email provider — dev bypass).");
            println!("Finish with:\n  tcglense complete-registration {token}");
        }
        None => {
            println!(
                "If {} can register, a completion link has been emailed. Follow it, or run\n  tcglense complete-registration <token>",
                args.email
            );
        }
    }
    Ok(())
}

pub async fn complete_registration(ctx: &Ctx, args: CompleteArgs) -> Result<()> {
    let password = match args.password {
        Some(p) => p,
        None => rpassword::prompt_password("New password: ").context("reading password")?,
    };
    let user = ctx
        .client
        .complete_registration(
            &args.token,
            &password,
            args.username.as_deref(),
            args.captcha.as_deref(),
        )
        .await?;
    if ctx.printer.json {
        ctx.printer.json(&user)?;
    } else {
        println!("Registered and signed in as {}.", user.email);
    }
    Ok(())
}

pub async fn whoami(ctx: &Ctx) -> Result<()> {
    let me: MeResponse = ctx.client.get_json("/api/auth/me", &[]).await?;
    if ctx.printer.json {
        ctx.printer.json(&me.user)?;
    } else {
        print_user(&me.user);
    }
    Ok(())
}

pub async fn status(ctx: &Ctx) -> Result<()> {
    let auth = ctx.client.current_auth().await;
    let elsewhere = ctx.client.oauth_bound_elsewhere().await;
    let describe = |a: &Auth| match &elsewhere {
        Some(origin) => format!("{} — belongs to {origin}, not used here", a.describe()),
        None => a.describe(),
    };
    if ctx.printer.json {
        let v = serde_json::json!({
            "base_url": ctx.client.base_url(),
            "config_path": ctx.config_path.display().to_string(),
            "authenticated": auth.is_some() && elsewhere.is_none(),
            "credential": auth.as_ref().map(describe),
        });
        ctx.printer.json(&v)?;
        return Ok(());
    }
    println!("Base URL   : {}", ctx.client.base_url());
    println!("Config     : {}", ctx.config_path.display());
    match auth {
        Some(a) => println!("Credential : {}", describe(&a)),
        None => println!("Credential : (none — run `tcglense login`)"),
    }
    Ok(())
}

pub async fn store_key(ctx: &Ctx, args: AuthArgs) -> Result<()> {
    let AuthCommand::Key { key, scope } = args.command;
    if !key.starts_with("tcgl_") {
        bail!("an API key must start with `tcgl_`");
    }
    let previous = ctx.client.current_auth().await;
    ctx.client.set_api_key(key, scope).await?;
    // Like a login, replacing an OAuth sign-in ends its grant.
    revoke_replaced_oauth(ctx, previous).await;
    // Verify it works and report the account.
    match ctx.client.get_json::<MeResponse>("/api/auth/me", &[]).await {
        Ok(me) => {
            ctx.printer.note(format!(
                "API key stored; authenticated as {}.",
                me.user.email
            ));
        }
        Err(e) => {
            ctx.printer
                .note(format!("API key stored, but verification failed: {e}"));
        }
    }
    Ok(())
}

pub async fn api_keys(ctx: &Ctx, args: ApiKeysArgs) -> Result<()> {
    match args.command {
        ApiKeysCommand::List => {
            let list: ApiKeyList = ctx.client.get_json("/api/auth/api-keys", &[]).await?;
            if ctx.printer.json {
                ctx.printer.json(&list)?;
            } else if list.data.is_empty() {
                println!("No API keys.");
            } else {
                apikeys_table(&list.data);
            }
        }
        ApiKeysCommand::Create {
            name,
            scope,
            expires_in_days,
            use_key,
        } => {
            let body = serde_json::json!({
                "name": name,
                "scope": scope.as_str(),
                "expires_in_days": expires_in_days,
            });
            let created: CreatedApiKey = ctx.client.post_json("/api/auth/api-keys", body).await?;
            if use_key {
                ctx.client
                    .set_api_key(created.key.clone(), Some(created.scope.clone()))
                    .await?;
            }
            if ctx.printer.json {
                ctx.printer.json(&created)?;
            } else {
                println!(
                    "Created API key '{}' (id {}, {}).",
                    created.name, created.id, created.scope
                );
                println!("\n  {}\n", created.key);
                println!("This is the ONLY time the key is shown — copy it now.");
                if use_key {
                    println!("Stored as the active credential.");
                }
            }
        }
        ApiKeysCommand::Revoke { id } => {
            ctx.client
                .delete(&format!("/api/auth/api-keys/{id}"))
                .await?;
            ctx.printer.note(format!("Revoked API key {id}."));
        }
    }
    Ok(())
}

pub async fn currency(ctx: &Ctx, args: CurrencyArgs) -> Result<()> {
    match args.currency {
        Some(cur) => {
            let body = serde_json::json!({ "currency": cur.to_uppercase() });
            let user: User = ctx.client.put_json("/api/auth/currency", body).await?;
            if ctx.printer.json {
                ctx.printer.json(&user)?;
            } else {
                println!("Display currency set to {}.", user.currency);
            }
        }
        None => {
            let me: MeResponse = ctx.client.get_json("/api/auth/me", &[]).await?;
            if ctx.printer.json {
                ctx.printer
                    .json(&serde_json::json!({ "currency": me.user.currency }))?;
            } else {
                println!("Display currency: {}", me.user.currency);
            }
        }
    }
    Ok(())
}

pub async fn username(ctx: &Ctx, args: UsernameArgs) -> Result<()> {
    match args.command {
        UsernameCommand::Set { username } => {
            let body = serde_json::json!({ "username": username });
            let user: User = ctx.client.put_json("/api/auth/username", body).await?;
            if ctx.printer.json {
                ctx.printer.json(&user)?;
            } else {
                println!(
                    "Username set. Handle: {}",
                    user.handle.as_deref().unwrap_or("(pending)")
                );
            }
        }
        UsernameCommand::Check { username } => {
            let avail: UsernameAvailability = ctx
                .client
                .get_json("/api/auth/username/available", &[("username", username)])
                .await?;
            if ctx.printer.json {
                ctx.printer.json(&avail)?;
            } else if avail.valid {
                println!("Available.");
            } else {
                println!(
                    "Unavailable: {}",
                    avail.reason.as_deref().unwrap_or("invalid")
                );
            }
        }
    }
    Ok(())
}

// -- helpers ----------------------------------------------------------------

fn print_user(u: &User) {
    println!("Email      : {}", u.email);
    println!("Id         : {}", u.id);
    println!("Handle     : {}", u.handle.as_deref().unwrap_or("(none)"));
    println!("Currency   : {}", u.currency);
    println!("Member since: {}", u.created_at);
}

/// Load the persisted config (used by config-mutating commands elsewhere).
#[allow(dead_code)]
pub fn reload_config(ctx: &Ctx) -> Result<Config> {
    Config::load(&ctx.config_path)
}

/// Convenience: does the ctx hold a session credential (vs. an API key / none)?
#[allow(dead_code)]
pub async fn is_session(ctx: &Ctx) -> bool {
    matches!(ctx.client.current_auth().await, Some(Auth::Session { .. }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Cli, Command};
    use crate::oauth::{DiscoveryError, Metadata};
    use clap::Parser;

    fn parse(args: &[&str]) -> Result<LoginArgs, clap::Error> {
        let cli = Cli::try_parse_from(std::iter::once("tcglense").chain(args.iter().copied()))?;
        match cli.command {
            Some(Command::Login(a)) => Ok(a),
            other => panic!("{other:?}"),
        }
    }

    fn meta() -> Metadata {
        Metadata {
            issuer: "https://t.example".into(),
            authorization_endpoint: "https://t.example/oauth/authorize".into(),
            token_endpoint: "https://t.example/api/oauth/token".into(),
            registration_endpoint: Some("https://t.example/api/oauth/register".into()),
            revocation_endpoint: Some("https://t.example/api/oauth/revoke".into()),
            code_challenge_methods_supported: vec!["S256".into()],
        }
    }

    fn not_enabled() -> Option<Result<Metadata, DiscoveryError>> {
        Some(Err(DiscoveryError::NotEnabled(
            crate::oauth::oauth_disabled("is missing"),
        )))
    }

    #[test]
    fn login_flags_conflict_where_they_must() {
        assert!(parse(&["login", "--session", "--oauth"]).is_err());
        assert!(parse(&["login", "--session", "--read-only"]).is_err());
        for ok in [
            &["login"][..],
            &["login", "--oauth"],
            &["login", "--read-only"],
            &["login", "--oauth", "--read-only"],
            &["login", "--session", "--no-browser"],
        ] {
            parse(ok).unwrap_or_else(|e| panic!("{ok:?}: {e}"));
        }
    }

    #[test]
    fn oauth_is_the_default_and_falls_back_only_when_not_offered() {
        let plain = parse(&["login"]).unwrap();
        assert!(matches!(
            route_login(&plain, Some(Ok(meta()))).unwrap(),
            LoginRoute::OAuth(_)
        ));
        assert!(matches!(
            route_login(&plain, not_enabled()).unwrap(),
            LoginRoute::Session { fallback: true }
        ));
        // `--session` never discovers.
        let session = parse(&["login", "--session"]).unwrap();
        assert!(matches!(
            route_login(&session, None).unwrap(),
            LoginRoute::Session { fallback: false }
        ));
        // OAuth required, or read-only asked for: no fallback.
        for flags in [&["login", "--oauth"][..], &["login", "--read-only"]] {
            let args = parse(flags).unwrap();
            let err = route_login(&args, not_enabled()).unwrap_err().to_string();
            assert!(err.contains("OAuth is not enabled"), "{flags:?}: {err}");
            assert!(matches!(
                route_login(&args, Some(Ok(meta()))).unwrap(),
                LoginRoute::OAuth(_)
            ));
        }
        // An unreachable or failing server is an error, never a fallback.
        for flags in [&["login"][..], &["login", "--oauth"]] {
            let args = parse(flags).unwrap();
            let failed = Some(Err(DiscoveryError::Failed(anyhow!(
                "OAuth discovery at x failed (502)"
            ))));
            let err = route_login(&args, failed).unwrap_err().to_string();
            assert!(err.contains("502"), "{err}");
        }
    }
}
