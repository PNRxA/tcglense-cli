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
    /// Sign in with OAuth instead: a scoped, revocable credential listed under
    /// "Connected apps" on your profile. It works wherever an API key does, but not
    /// for session-only commands (API-key management). The server must have OAuth
    /// enabled.
    #[arg(long)]
    pub oauth: bool,
    /// With --oauth, request read-only access (the default asks to read and modify).
    #[arg(long, requires = "oauth")]
    pub read_only: bool,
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

/// Sign in through the browser: open the site's sign-in page (so the password is
/// entered on the website, never in the terminal) and capture the result on a
/// loopback listener. See [`crate::weblogin`] for the loopback + PKCE flow;
/// `--oauth` takes the OAuth 2.1 path instead ([`login_oauth`]).
pub async fn login(ctx: &Ctx, args: LoginArgs) -> Result<()> {
    if args.oauth {
        return login_oauth(ctx, &args).await;
    }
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

/// `tcglense login --oauth`: discover the authorization server, register this CLI
/// as a public client, send the browser to the consent page, and exchange the
/// PKCE-protected code for a scoped, refreshable grant (see [`crate::oauth`]).
async fn login_oauth(ctx: &Ctx, args: &LoginArgs) -> Result<()> {
    use crate::{oauth, weblogin};

    let base = ctx.client.base_url().to_string();
    let http = ctx.client.http();
    let meta = oauth::discover(http, &base).await?;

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
    ctx.client.store_auth(Some(auth)).await?;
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
        ctx.printer.json(&serde_json::json!({
            "credential": format!("OAuth, {access}"),
            "scope": granted,
            "user": user,
        }))?;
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
                 run `tcglense login --oauth` again to grant write access."
            );
        }
        println!(
            "This sign-in is listed under Connected apps on your profile, where it can be \
             revoked. Commands that need a full session (API-key management) still need \
             `tcglense login`."
        );
    }
    Ok(())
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
             Connected apps on your profile page if it is still listed"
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
    if ctx.printer.json {
        let v = serde_json::json!({
            "base_url": ctx.client.base_url(),
            "config_path": ctx.config_path.display().to_string(),
            "authenticated": auth.is_some(),
            "credential": auth.as_ref().map(|a| a.describe()),
        });
        ctx.printer.json(&v)?;
        return Ok(());
    }
    println!("Base URL   : {}", ctx.client.base_url());
    println!("Config     : {}", ctx.config_path.display());
    match auth {
        Some(a) => println!("Credential : {}", a.describe()),
        None => println!("Credential : (none — run `tcglense login`)"),
    }
    Ok(())
}

pub async fn store_key(ctx: &Ctx, args: AuthArgs) -> Result<()> {
    let AuthCommand::Key { key, scope } = args.command;
    if !key.starts_with("tcgl_") {
        bail!("an API key must start with `tcgl_`");
    }
    ctx.client.set_api_key(key, scope).await?;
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
