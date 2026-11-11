//! The login procedure with the destination binding of ADR-045 §3.
//!
//! Before anything else, the context fails every request to an origin
//! outside the reference's origins before it is sent. The broker navigates
//! to the reference's own login URL. Before every fill it checks that the
//! top frame's URL, every frame from the top frame to the field's frame, and
//! the form's submit destination are on one of the reference's permitted
//! HTTPS origins; the submit happens only if the destination is still the
//! one checked; every URL each navigation and each submit passed through is
//! checked. Any other origin ends the login as [`LoginFailure::Destination`];
//! nothing more is typed, nothing is submitted, and no storage state is
//! returned. A storage state that holds the password in any common encoding
//! is not returned either ([`LoginFailure::SecretInState`]).

use super::allowlist::LoginRef;
use super::browser::{BrowserContext, BrowserError, Field, FieldHandle, LoginBrowser, Submitted};
use super::origin::permitted;
use super::storage_state::StorageState;
use super::store::LoginItem;
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LoginFailure {
    /// A page, redirect or frame outside the reference's origins.
    #[error("the login reached a destination outside the reference's origins")]
    Destination,
    /// The page has no password field where one was expected.
    #[error("the login page has no password field")]
    NoForm,
    /// The page still asks for the password after the submit.
    #[error("the site did not accept the login")]
    Rejected,
    /// A second step (code, CAPTCHA, approval) needs the operator.
    #[error("the login needs the operator (second step)")]
    NeedsOperator,
    /// The context's cookies or storage hold the password (a page copied
    /// the typed value into a cookie or `localStorage`): nothing is handed
    /// over (review M1).
    #[error("the site stored the password in its cookies or storage")]
    SecretInState,
    /// The broker's browser failed. The detail can quote a URL with a
    /// token: it goes only to the broker's log, redacted (review L4).
    #[error("the broker's browser failed (see the broker log)")]
    Browser(String),
}

impl From<BrowserError> for LoginFailure {
    fn from(e: BrowserError) -> Self {
        LoginFailure::Browser(e.0)
    }
}

impl LoginFailure {
    /// Stable code for the protocol.
    pub fn code(&self) -> &'static str {
        match self {
            LoginFailure::Destination => "destination_refused",
            LoginFailure::NoForm => "no_login_form",
            LoginFailure::Rejected => "login_rejected",
            LoginFailure::NeedsOperator => "needs_operator",
            LoginFailure::SecretInState => "secret_in_state",
            LoginFailure::Browser(_) => "browser_error",
        }
    }
}

fn check_all(urls: &[Url], r: &LoginRef) -> Result<(), LoginFailure> {
    if urls.iter().all(|u| permitted(u, &r.origins)) {
        Ok(())
    } else {
        Err(LoginFailure::Destination)
    }
}

/// The page, every frame from the top frame to the field's frame, and the
/// destination of the field's form are on a permitted origin. Returns that
/// destination, which the submit must still have.
async fn check_target(ctx: &mut dyn BrowserContext, h: &FieldHandle, r: &LoginRef) -> Result<Url, LoginFailure> {
    let page = ctx.current_url().await?;
    if !permitted(&page, &r.origins) || h.frames.is_empty() || !h.frames.iter().all(|f| permitted(f, &r.origins)) {
        return Err(LoginFailure::Destination);
    }
    let target = ctx.submit_target(h).await?;
    if !permitted(&target, &r.origins) {
        return Err(LoginFailure::Destination);
    }
    Ok(target)
}

/// Submit only to `target` (checked), then check where the page went.
async fn submit(ctx: &mut dyn BrowserContext, h: &FieldHandle, target: &Url, r: &LoginRef) -> Result<(), LoginFailure> {
    match ctx.submit(h, target).await? {
        Submitted::Navigated(urls) => check_all(&urls, r),
        Submitted::TargetChanged { .. } => Err(LoginFailure::Destination),
    }
}

/// Log in with `item` for reference `r` in a new context of `browser`.
/// Returns the context's storage state limited to the reference's origins.
/// The context is closed on every path; `item` is dropped (and zeroed) by
/// the caller.
pub async fn login(browser: &dyn LoginBrowser, r: &LoginRef, item: &LoginItem) -> Result<StorageState, LoginFailure> {
    let mut ctx = browser.new_context().await?;
    let out = run(ctx.as_mut(), r, item).await;
    ctx.close().await;
    out
}

async fn run(ctx: &mut dyn BrowserContext, r: &LoginRef, item: &LoginItem) -> Result<StorageState, LoginFailure> {
    ctx.restrict_requests(&r.origins).await?;
    check_all(&ctx.navigate(&r.login_url).await?, r)?;

    // A username field may come first, alone on its page ("Next").
    let mut password = ctx.find(Field::Password).await?;
    if let Some(user) = ctx.find(Field::Username).await? {
        let target = check_target(ctx, &user, r).await?;
        ctx.fill(&user, &item.username).await?;
        if password.is_none() {
            submit(ctx, &user, &target, r).await?;
            password = ctx.find(Field::Password).await?;
        }
    }
    let Some(password) = password else {
        return Err(LoginFailure::NoForm);
    };
    let target = check_target(ctx, &password, r).await?;
    ctx.fill(&password, &item.password).await?;
    submit(ctx, &password, &target, r).await?;
    let blocked = ctx.blocked_requests().await?;
    if !blocked.is_empty() {
        tracing::info!(target: "nucleus::broker::audit", reference = %r.reference, blocked = blocked.len(), "requests outside the reference's origins were blocked during the login");
    }
    if !permitted(&ctx.current_url().await?, &r.origins) {
        return Err(LoginFailure::Destination);
    }
    if ctx.find(Field::OneTimeCode).await?.is_some() {
        return Err(LoginFailure::NeedsOperator);
    }
    if ctx.find(Field::Password).await?.is_some() {
        return Err(LoginFailure::Rejected);
    }
    // The whole context is checked, not only what is handed over: a page
    // that copies the password anywhere is not trusted with the session.
    let state = ctx.storage_state().await?;
    if state.holds(item.password.expose()) {
        tracing::warn!(target: "nucleus::broker::audit", reference = %r.reference, "the site stored the password in its cookies or storage; nothing was handed over");
        return Err(LoginFailure::SecretInState);
    }
    Ok(state.limited_to(&r.origins))
}
