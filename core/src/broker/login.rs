//! The login procedure with the destination binding of ADR-045 §3.
//!
//! The broker navigates to the reference's own login URL. Before every fill
//! it checks that the top frame's URL and the URL of the frame that holds
//! the field are on one of the reference's permitted HTTPS origins, and it
//! checks every URL each navigation and each submit passed through. Any
//! other origin ends the login as [`LoginFailure::Destination`]; nothing
//! more is typed and no storage state is returned.

use super::allowlist::LoginRef;
use super::browser::{BrowserContext, BrowserError, Field, FieldHandle, LoginBrowser};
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
    #[error("{0}")]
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

/// The page and the field's frame are both on a permitted origin.
async fn check_target(ctx: &mut dyn BrowserContext, h: &FieldHandle, r: &LoginRef) -> Result<(), LoginFailure> {
    let page = ctx.current_url().await?;
    if !permitted(&page, &r.origins) || !permitted(&h.frame_url, &r.origins) {
        return Err(LoginFailure::Destination);
    }
    Ok(())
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
    check_all(&ctx.navigate(&r.login_url).await?, r)?;

    // A username field may come first, alone on its page ("Next").
    let mut password = ctx.find(Field::Password).await?;
    if let Some(user) = ctx.find(Field::Username).await? {
        check_target(ctx, &user, r).await?;
        ctx.fill(&user, &item.username).await?;
        if password.is_none() {
            check_all(&ctx.submit(&user).await?, r)?;
            password = ctx.find(Field::Password).await?;
        }
    }
    let Some(password) = password else {
        return Err(LoginFailure::NoForm);
    };
    check_target(ctx, &password, r).await?;
    ctx.fill(&password, &item.password).await?;
    check_all(&ctx.submit(&password).await?, r)?;
    if !permitted(&ctx.current_url().await?, &r.origins) {
        return Err(LoginFailure::Destination);
    }
    if ctx.find(Field::OneTimeCode).await?.is_some() {
        return Err(LoginFailure::NeedsOperator);
    }
    if ctx.find(Field::Password).await?.is_some() {
        return Err(LoginFailure::Rejected);
    }
    Ok(ctx.storage_state().await?.limited_to(&r.origins))
}
