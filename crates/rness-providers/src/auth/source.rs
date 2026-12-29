//! OAuth tokens for requests: read from the store, refreshed near expiry
//! and once after a 401.

use std::sync::Arc;

use super::flow::LoginFlow;
use super::{refresh_shared, AuthError, CredentialStore, Tokens, REFRESH_BUFFER_SECS};

/// Per-request source of one sign-in's tokens. The store is read every
/// time, so a login or logout takes effect on the next request; refreshes
/// are deduplicated across concurrent steps and across processes.
pub struct OAuthSource {
    store: CredentialStore,
    key: String,
    flow: Arc<dyn LoginFlow>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl OAuthSource {
    /// Tokens of `flow`'s default account.
    pub fn new(store: CredentialStore, flow: Arc<dyn LoginFlow>) -> Self {
        Self {
            store,
            key: flow.id().to_string(),
            flow,
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Read another store entry (named accounts).
    pub fn with_key(mut self, key: impl Into<String>) -> Self {
        self.key = key.into();
        self
    }

    pub(crate) fn with_flow(mut self, flow: Arc<dyn LoginFlow>) -> Self {
        self.flow = flow;
        self
    }

    pub fn store(&self) -> &CredentialStore {
        &self.store
    }

    /// Tokens to send now.
    pub async fn resolve(&self) -> Result<Tokens, AuthError> {
        let tokens = self
            .store
            .tokens(&self.key)?
            .filter(|t| !t.access_token.is_empty())
            .ok_or(AuthError::NoCredentials)?;
        if tokens.is_expired(REFRESH_BUFFER_SECS) && !tokens.refresh_token.is_empty() {
            return self.refresh(tokens).await;
        }
        Ok(tokens)
    }

    /// Tokens to retry with after a 401.
    pub async fn handle_unauthorized(&self) -> Result<Tokens, AuthError> {
        let tokens = self
            .store
            .tokens(&self.key)?
            .filter(|t| !t.refresh_token.is_empty())
            .ok_or(AuthError::NoCredentials)?;
        self.refresh(tokens).await
    }

    /// `error` for the person, naming the sign-in that fixes it.
    pub fn explain(&self, error: AuthError) -> String {
        let label = self.flow.label();
        let login = format!("run `rness auth login --provider {}`", self.flow.id());
        match error {
            AuthError::NoCredentials => format!("no {label} credentials: {login}"),
            AuthError::InvalidGrant(detail) => {
                format!("{label} refresh token revoked or already used: {login} ({detail})")
            }
            other => format!("auth: {other}"),
        }
    }

    async fn refresh(&self, old: Tokens) -> Result<Tokens, AuthError> {
        // Lock order: in-process mutex, then the cross-process lease.
        let _guard = self.refresh_lock.lock().await;
        refresh_shared(&self.store, &self.key, old, |old| async move {
            let mut new = self.flow.refresh(&old).await?;
            // Keep what the refresh response does not return. In particular,
            // a server may not rotate the refresh token on every grant.
            if new.refresh_token.is_empty() {
                new.refresh_token = old.refresh_token;
            }
            if new.subscription_type.is_empty() {
                new.subscription_type = old.subscription_type;
            }
            if new.rate_limit_tier.is_empty() {
                new.rate_limit_tier = old.rate_limit_tier;
            }
            if new.scopes.is_empty() {
                new.scopes = old.scopes;
            }
            for (k, v) in old.extra {
                new.extra.entry(k).or_insert(v);
            }
            Ok(new)
        })
        .await
    }
}
