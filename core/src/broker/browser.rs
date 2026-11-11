//! The broker's own browser (ADR-045 §3).
//!
//! The login happens in a browser context that no session can script: a
//! browser process of the broker's OS user, driven over a CDP connection
//! only the broker holds (Chrome started with `--remote-debugging-pipe`,
//! so there is no TCP debugging port to attach to), with an in-memory
//! browser context (CDP `Target.createBrowserContext`) so cookies are not
//! written to a profile on disk. That implementation is
//! [`super::chrome::ChromeBrowser`]; [`super::login`] runs against this
//! trait, and the tests use fakes ([`super::testing::FakeBrowser`], and
//! [`super::chrome::fake_cdp`] under the real driver).
//!
//! The trait reports every URL a navigation passed through, so the caller
//! can check each redirect, and the URL of every frame from the top frame to
//! the frame that holds each field, so it can check the frames that would
//! receive the input.
//!
//! The submit destination is checked before the password is typed and
//! again in the same step as the submit ([`BrowserContext::submit_target`],
//! [`BrowserContext::submit`]), and for the whole login every request to an
//! origin outside the reference's origins is failed before it is sent
//! ([`BrowserContext::restrict_requests`]): a 307/308 redirect that would
//! re-send the form body elsewhere, and a page script that reads the filled
//! field and sends it out, reach no other origin.

use super::origin::HttpsOrigin;
use super::secret::Secret;
use super::storage_state::StorageState;
use async_trait::async_trait;
use url::Url;

/// The form fields a login uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Username,
    Password,
    /// A second-step code field (2FA): the login needs the operator.
    OneTimeCode,
}

/// A field on the current page, and the frames that hold it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldHandle {
    pub field: Field,
    /// The URL of every frame from the top frame (first) to the frame that
    /// holds the field (last). A field in the top frame has one entry.
    pub frames: Vec<Url>,
    /// Opaque id for the implementation (a CDP node id).
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("browser error: {0}")]
pub struct BrowserError(pub String);

#[async_trait]
pub trait LoginBrowser: Send + Sync {
    /// A new, empty browser context of the broker's own browser.
    async fn new_context(&self) -> Result<Box<dyn BrowserContext>, BrowserError>;
}

/// What a submit did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Submitted {
    /// The form was sent; every URL the top frame was at after the submit,
    /// in order (empty when the page did not navigate). A navigation the
    /// request restriction blocked is listed with the URL it tried.
    Navigated(Vec<Url>),
    /// The effective destination at the moment of the submit was not the
    /// expected one (a script changed the form); nothing was sent.
    TargetChanged { target: Url },
}

#[async_trait]
pub trait BrowserContext: Send {
    /// From now until the context closes, fail every request (any frame,
    /// any resource type, every redirect hop, which arrives as a new
    /// request) whose origin is not one of `permitted`, before it is sent
    /// (CDP `Fetch.enable` on all requests, `Fetch.failRequest`).
    async fn restrict_requests(&mut self, permitted: &[HttpsOrigin]) -> Result<(), BrowserError>;
    /// The requests blocked so far (URLs, for the audit log).
    async fn blocked_requests(&mut self) -> Result<Vec<Url>, BrowserError>;
    /// Load `url` in the top frame and wait until navigation settles.
    /// Returns every URL the top frame was at, in order: the requested URL,
    /// each redirect (HTTP or script), and the final URL last.
    async fn navigate(&mut self, url: &Url) -> Result<Vec<Url>, BrowserError>;
    /// The top frame's URL now.
    async fn current_url(&mut self) -> Result<Url, BrowserError>;
    /// The field of this kind on the current page (in any frame), if any.
    async fn find(&mut self, field: Field) -> Result<Option<FieldHandle>, BrowserError>;
    /// Type `value` into the field.
    async fn fill(&mut self, handle: &FieldHandle, value: &Secret) -> Result<(), BrowserError>;
    /// Where submitting the field's form would send it: the submitter's
    /// `formaction`, else the form's `action`, else the document URL.
    async fn submit_target(&mut self, handle: &FieldHandle) -> Result<Url, BrowserError>;
    /// Submit the field's form and wait until navigation settles, only when
    /// its effective destination, read in the same step as the submit, is
    /// still `expected`; otherwise send nothing and report
    /// [`Submitted::TargetChanged`].
    async fn submit(&mut self, handle: &FieldHandle, expected: &Url) -> Result<Submitted, BrowserError>;
    /// Cookies and per-origin storage of the whole context.
    async fn storage_state(&mut self) -> Result<StorageState, BrowserError>;
    /// Start the screencast of the login page for the live login view
    /// (ADR-045 §6) and return the handle that reads its frames and sends
    /// the operator's input to that page only. Before the first frame every
    /// password field of every frame, and every field whose value holds
    /// `password` whatever its type, in the document and in every shadow
    /// root, is emptied; a page where one stays filled, or whose text shows
    /// `password`, is refused (review M3, H1: the store's password must
    /// never show in a frame, for example through a "show password" toggle
    /// that switched the field to `type="text"`). Every later frame is sent
    /// only after a new check; a page that shows the password again ends
    /// the live view ([`LiveView::failure`], review H2). A context that
    /// cannot show its page answers an error (the step is then not
    /// offered).
    async fn live_view(&mut self, password: &super::secret::Secret) -> Result<std::sync::Arc<dyn LiveView>, BrowserError> {
        let _ = password;
        Err(BrowserError("this browser has no live view".into()))
    }
    /// Close the context and discard its state.
    async fn close(self: Box<Self>);
}

/// The live view of one login page: its screencast frames and the
/// operator's input to it. It reaches the page through the broker's own
/// connection to its own browser; nothing else can address it.
#[async_trait]
pub trait LiveView: Send + Sync {
    /// The newest frame with a sequence number above `after`, waiting up to
    /// `wait` for one.
    async fn frame(&self, after: u64, wait: std::time::Duration) -> Option<super::protocol::Frame>;
    /// Send checked input events to the login page, in order.
    async fn input(&self, events: &[super::protocol::InputEvent]) -> Result<(), BrowserError>;
    /// Stop the screencast (the step ended).
    async fn stop(&self);
    /// The top frame is still on the page the live view started on (its
    /// URL without query or fragment): input is accepted only then
    /// (review M4).
    fn on_held_page(&self) -> bool {
        true
    }
    /// Why the live view ended early (review H2: the page showed the
    /// password after it started, or could not be checked); the step then
    /// ends with this reason.
    fn failure(&self) -> Option<String> {
        None
    }
}

/// No `[browser]` section in the allowlist: every login fails.
pub struct NotBuiltBrowser;

#[async_trait]
impl LoginBrowser for NotBuiltBrowser {
    async fn new_context(&self) -> Result<Box<dyn BrowserContext>, BrowserError> {
        Err(BrowserError("the broker's browser is not built yet".into()))
    }
}
