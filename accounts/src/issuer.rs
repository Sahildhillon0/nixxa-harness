//! Renewing and revoking sign-in tokens (D-089).
//!
//! A provider whose sign-in issues expiring tokens supplies a [`TokenIssuer`]; the harness hands
//! the ones it builds to [`KeychainCredentials`](crate::KeychainCredentials) in its config.
//! `get` renews a token before it expires, once for every caller waiting on it, and never falls
//! back to another account when renewing fails.

use async_trait::async_trait;

use nixxa_contracts::{ProviderId, Secret, Timestamp};

/// A renewed token.
#[derive(Debug)]
pub struct Renewed {
    /// The new access token.
    pub token: Secret,
    /// When it expires, if the provider says.
    pub expires_at: Option<Timestamp>,
    /// A new refresh token, when the provider rotates them; `None` keeps the old one.
    pub refresh: Option<Secret>,
}

/// Renews and revokes one provider's sign-in tokens.
#[async_trait]
pub trait TokenIssuer: Send + Sync {
    /// The provider whose tokens these are.
    fn provider(&self) -> ProviderId;

    /// A new access token from a refresh token. The error is in words, for the user, and never
    /// contains a token.
    async fn renew(&self, refresh: &Secret) -> Result<Renewed, String>;

    /// Revokes a token at the provider. `Err` says why, in words, never containing it.
    async fn revoke(&self, token: &Secret) -> Result<(), String>;
}
