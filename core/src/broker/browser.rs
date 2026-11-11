//! The broker's own browser (ADR-045 §3).
//!
//! The login happens in a browser context that no session can script: a
//! browser process of the broker's OS user, driven over a CDP connection
//! only the broker holds (Chrome started with `--remote-debugging-pipe`,
//! so there is no TCP debugging port to attach to), with an in-memory
//! browser context (CDP `Target.createBrowserContext`) so cookies are not
//! written to a profile on disk. That implementation is not part of this
//! build; [`super::login`] runs against this trait, and the tests use a
//! fake ([`super::testing::FakeBrowser`]).
//!
//! The trait reports every URL a navigation passed through, so the caller
//! can check each redirect, and the URL of the frame that holds each field,
//! so it can check the frame that would receive the input.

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

/// A field on the current page, and the URL of the frame that holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldHandle {
    pub field: Field,
    pub frame_url: Url,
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

#[async_trait]
pub trait BrowserContext: Send {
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
    /// Submit the form of the field and wait until navigation settles.
    /// Returns every URL the top frame was at after the submit, in order
    /// (empty when the page did not navigate).
    async fn submit(&mut self, handle: &FieldHandle) -> Result<Vec<Url>, BrowserError>;
    /// Cookies and per-origin storage of the whole context.
    async fn storage_state(&mut self) -> Result<StorageState, BrowserError>;
    /// Close the context and discard its state.
    async fn close(self: Box<Self>);
}

/// The browser of this build: not built, so every login fails.
pub struct NotBuiltBrowser;

#[async_trait]
impl LoginBrowser for NotBuiltBrowser {
    async fn new_context(&self) -> Result<Box<dyn BrowserContext>, BrowserError> {
        Err(BrowserError("the broker's browser is not built yet".into()))
    }
}
