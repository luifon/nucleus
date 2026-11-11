//! The secret store the broker unlocks (ADR-045 §1–§3).
//!
//! [`SecretStore::unlock`] takes the operational account's master password
//! and returns an [`UnlockedStore`], which holds the account key in memory.
//! Dropping it is the lock. Every fetch goes to the server; an
//! implementation must not cache items or write anything to disk.
//!
//! An account sees only its machine's collection (§2): a fetch of an item
//! not shared to it fails with [`StoreError::NotFound`].

use super::secret::Secret;
use async_trait::async_trait;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    /// The server did not answer. The broker refuses the request.
    #[error("the secret store is unreachable")]
    Unreachable,
    /// The master password was refused.
    #[error("the secret store refused the unlock")]
    BadUnlock,
    /// No such item or field visible to this machine's account.
    #[error("the item is not available to this machine's account")]
    NotFound,
    #[error("secret store error: {0}")]
    Other(String),
}

/// A login item: username and password.
pub struct LoginItem {
    pub username: Secret,
    pub password: Secret,
}

#[async_trait]
pub trait SecretStore: Send + Sync {
    /// Is the server reachable now?
    async fn ping(&self) -> Result<(), StoreError>;
    /// Unlock the machine's operational account.
    async fn unlock(&self, master: &Secret) -> Result<Box<dyn UnlockedStore>, StoreError>;
}

#[async_trait]
pub trait UnlockedStore: Send + Sync {
    /// Fetch a login item from the server.
    async fn login(&self, item: &str) -> Result<LoginItem, StoreError>;
    /// Fetch one field of an item from the server.
    async fn field(&self, item: &str, field: &str) -> Result<Secret, StoreError>;
}

/// The store of this build: no Vaultwarden adapter is built yet, so it is
/// always unreachable and the broker refuses every secret verb.
pub struct NotBuiltStore;

#[async_trait]
impl SecretStore for NotBuiltStore {
    async fn ping(&self) -> Result<(), StoreError> {
        Err(StoreError::Unreachable)
    }
    async fn unlock(&self, _: &Secret) -> Result<Box<dyn UnlockedStore>, StoreError> {
        Err(StoreError::Unreachable)
    }
}
