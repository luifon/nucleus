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

/// How a login that may stop at the operator's step ended.
pub enum Outcome {
    /// Logged in: the storage state, limited to the reference's origins.
    Done(StorageState),
    /// Stopped at a second step (a one-time code, a CAPTCHA, an approval)
    /// with the page still open: the context, for the live login view
    /// (ADR-045 §6). The caller closes it.
    Held(Box<dyn BrowserContext>),
}

/// Log in with `item` for reference `r` in a new context of `browser`.
/// Returns the context's storage state limited to the reference's origins.
/// The context is closed on every path; `item` is dropped (and zeroed) by
/// the caller.
pub async fn login(browser: &dyn LoginBrowser, r: &LoginRef, item: &LoginItem) -> Result<StorageState, LoginFailure> {
    match login_or_hold(browser, r, item, false).await? {
        Outcome::Done(state) => Ok(state),
        Outcome::Held(ctx) => {
            ctx.close().await;
            Err(LoginFailure::NeedsOperator)
        }
    }
}

/// [`login`], except that with `hold` a login that stops at the operator's
/// step keeps its context open and returns it ([`Outcome::Held`]). Every
/// other path closes the context.
pub async fn login_or_hold(browser: &dyn LoginBrowser, r: &LoginRef, item: &LoginItem, hold: bool) -> Result<Outcome, LoginFailure> {
    let mut ctx = browser.new_context().await?;
    match run(ctx.as_mut(), r, item).await {
        Err(LoginFailure::NeedsOperator) if hold => Ok(Outcome::Held(ctx)),
        out => {
            ctx.close().await;
            out.map(Outcome::Done)
        }
    }
}

/// Where an operator step stands (ADR-045 §6), read from its held page.
#[derive(Debug)]
pub enum StepCheck {
    /// The page still asks for the second step, or for the password again
    /// (the operator may retry there): keep waiting.
    Waiting,
    /// The page moved past the login: the whole context's storage state
    /// (not yet checked for the password, not yet limited).
    Done(StorageState),
}

/// Check a held page once. A top frame outside the reference's origins ends
/// the step as [`LoginFailure::Destination`]. The page has moved past the
/// login only when its top frame left `held`, the page the step was held on
/// (its URL without the fragment), and shows no code or password field:
/// a page that merely lost its fields (a script, a closed dialog) keeps
/// waiting (review L2).
pub async fn step_check(ctx: &mut dyn BrowserContext, r: &LoginRef, held: &Url) -> Result<StepCheck, LoginFailure> {
    let now = ctx.current_url().await?;
    if !permitted(&now, &r.origins) {
        return Err(LoginFailure::Destination);
    }
    if same_page(&now, held) {
        return Ok(StepCheck::Waiting);
    }
    if ctx.find(Field::OneTimeCode).await?.is_some() || ctx.find(Field::Password).await?.is_some() {
        return Ok(StepCheck::Waiting);
    }
    Ok(StepCheck::Done(ctx.storage_state().await?))
}

/// `a` and `b` are the same document address (the fragment ignored).
pub fn same_page(a: &Url, b: &Url) -> bool {
    let (mut a, mut b) = (a.clone(), b.clone());
    a.set_fragment(None);
    b.set_fragment(None);
    a == b
}

/// The state to hand over: refused when it holds the password anywhere
/// (review M1), else limited to the reference's origins.
pub fn hand_over(state: StorageState, r: &LoginRef, password: &super::secret::Secret) -> Result<StorageState, LoginFailure> {
    if state.holds(password.expose()) {
        tracing::warn!(target: "nucleus::broker::audit", reference = %r.reference, "the site stored the password in its cookies or storage; nothing was handed over");
        return Err(LoginFailure::SecretInState);
    }
    Ok(state.limited_to(&r.origins))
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
    hand_over(state, r, &item.password)
}
