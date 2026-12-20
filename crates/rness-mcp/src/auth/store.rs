//! MCP OAuth credentials: `$RNESS_HOME/mcp-credentials.json` (default
//! `~/.rness/mcp-credentials.json`), separate from provider credentials so
//! no binary that only knows one schema can drop the other's data.
//!
//! ```json
//! { "version": 1,
//!   "servers": { "https://mcp.linear.app/mcp": {
//!       "name": "linear", "resource": "https://mcp.linear.app/mcp",
//!       "issuer": "https://mcp.linear.app", "token_endpoint": "…",
//!       "client": { "client_id": "…", "redirect_uri": "http://127.0.0.1:48213/callback", "source": "dcr" },
//!       "tokens": { "access_token": "…", "refresh_token": "…", "expires_at": 1766263583, "scope": "read write" } } } }
//! ```
//!
//! Same discipline as `credentials.json` (via `rness-oauth`): 0600,
//! atomic replace, read-modify-write under a sidecar lock. Unknown fields
//! survive rewrites. Entries are keyed by the server URL, so renaming a
//! plugin keeps its login and two names for one URL share it.

use std::collections::BTreeMap;
use std::path::PathBuf;

use rness_oauth::file::{FileLock, SecretFile};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::AuthError;

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StoredTokens {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Unix seconds; `None` = the server gave no lifetime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl StoredTokens {
    /// Expired, or expiring within `buffer_secs`.
    pub fn expires_within(&self, buffer_secs: u64) -> bool {
        self.expires_at
            .is_some_and(|at| now_secs().saturating_add(buffer_secs) >= at)
    }
}

/// Secrets never appear in `Debug` output.
impl std::fmt::Debug for StoredTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredTokens")
            .field("access_token", &"<redacted>")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "<redacted>"),
            )
            .field("expires_at", &self.expires_at)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StoredClient {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    pub redirect_uri: String,
    /// `dcr` (registered by us, disposable) or `preregistered`.
    pub source: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl std::fmt::Debug for StoredClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredClient")
            .field("client_id", &self.client_id)
            .field(
                "client_secret",
                &self.client_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("redirect_uri", &self.redirect_uri)
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

/// `Debug` shows no secrets: tokens and client are redacted by their own
/// impls, and `extra` (unknown fields) is left out.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerEntry {
    /// Last local name the server was used under (for `rness mcp login <name>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// RFC 8707 resource indicator sent on every authorize/token request.
    pub resource: String,
    pub issuer: String,
    pub token_endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revocation_endpoint: Option<String>,
    pub client: StoredClient,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<StoredTokens>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl std::fmt::Debug for ServerEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerEntry")
            .field("name", &self.name)
            .field("resource", &self.resource)
            .field("issuer", &self.issuer)
            .field("token_endpoint", &self.token_endpoint)
            .field("revocation_endpoint", &self.revocation_endpoint)
            .field("client", &self.client)
            .field("tokens", &self.tokens)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct FileData {
    #[serde(default = "version_one")]
    version: u32,
    #[serde(default)]
    servers: BTreeMap<String, ServerEntry>,
    #[serde(flatten)]
    extra: BTreeMap<String, Value>,
}

impl Default for FileData {
    fn default() -> Self {
        Self {
            version: 1,
            servers: BTreeMap::new(),
            extra: BTreeMap::new(),
        }
    }
}

fn version_one() -> u32 {
    1
}

pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// File-backed MCP credential store.
#[derive(Clone, Debug)]
pub struct McpAuthStore {
    file: SecretFile,
}

impl McpAuthStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            file: SecretFile::new(path),
        }
    }

    /// `$RNESS_HOME/mcp-credentials.json` or `~/.rness/mcp-credentials.json`.
    pub fn default_path() -> PathBuf {
        let home = std::env::var_os("RNESS_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".rness")))
            .or_else(|| std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join(".rness")))
            .unwrap_or_else(|| PathBuf::from(".rness"));
        home.join("mcp-credentials.json")
    }

    pub fn path(&self) -> &std::path::Path {
        self.file.path()
    }

    fn read(&self) -> Result<FileData, AuthError> {
        let Some(raw) = self.file.read().map_err(store_io)? else {
            return Ok(FileData::default());
        };
        let data: FileData = serde_json::from_slice(&raw).map_err(|e| {
            AuthError::Store(format!(
                "{} is corrupt ({e}); fix or delete it, then run `rness mcp login` again",
                self.path().display()
            ))
        })?;
        if data.version != 1 {
            return Err(AuthError::Store(format!(
                "{} has version {} (written by a newer rness?)",
                self.path().display(),
                data.version
            )));
        }
        Ok(data)
    }

    pub fn entry(&self, url: &str) -> Result<Option<ServerEntry>, AuthError> {
        Ok(self.read()?.servers.remove(url))
    }

    /// All entries, sorted by URL.
    pub fn entries(&self) -> Result<Vec<(String, ServerEntry)>, AuthError> {
        Ok(self.read()?.servers.into_iter().collect())
    }

    /// URL of the entry last used under `name`, if exactly one matches.
    pub fn url_for_name(&self, name: &str) -> Result<Option<String>, AuthError> {
        let matches: Vec<String> = self
            .read()?
            .servers
            .into_iter()
            .filter(|(_, e)| e.name.as_deref() == Some(name))
            .map(|(url, _)| url)
            .collect();
        Ok((matches.len() == 1).then(|| matches[0].clone()))
    }

    pub async fn lock_for_refresh(&self) -> Result<FileLock, AuthError> {
        self.file
            .lock_for_refresh(rness_oauth_wait())
            .await
            .map_err(store_io)
    }

    /// Read-modify-write of one entry under the lock. `f` gets `None` when
    /// absent; leaving `None` removes it.
    pub fn update<R>(
        &self,
        url: &str,
        f: impl FnOnce(&mut Option<ServerEntry>) -> R,
    ) -> Result<R, AuthError> {
        let lock = self.file.lock_exclusive().map_err(store_io)?;
        self.update_locked(&lock, url, f)
    }

    /// [`Self::update`] off the async runtime: the lock can be held by
    /// another process across a whole token round trip.
    pub async fn update_async<R: Send + 'static>(
        &self,
        url: &str,
        f: impl FnOnce(&mut Option<ServerEntry>) -> R + Send + 'static,
    ) -> Result<R, AuthError> {
        let (store, url) = (self.clone(), url.to_string());
        tokio::task::spawn_blocking(move || store.update(&url, f))
            .await
            .map_err(|e| AuthError::Store(e.to_string()))?
    }

    /// [`Self::update`] for a caller already holding the lock.
    pub fn update_locked<R>(
        &self,
        _lock: &FileLock,
        url: &str,
        f: impl FnOnce(&mut Option<ServerEntry>) -> R,
    ) -> Result<R, AuthError> {
        let mut data = self.read()?;
        let mut slot = data.servers.remove(url);
        let out = f(&mut slot);
        if let Some(entry) = slot {
            data.servers.insert(url.to_string(), entry);
        }
        let raw = serde_json::to_vec_pretty(&data).map_err(|e| AuthError::Store(e.to_string()))?;
        self.file.write_atomic(&raw).map_err(store_io)?;
        Ok(out)
    }
}

fn rness_oauth_wait() -> std::time::Duration {
    std::time::Duration::from_secs(30)
}

fn store_io(e: std::io::Error) -> AuthError {
    AuthError::Store(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> ServerEntry {
        ServerEntry {
            name: Some(name.into()),
            resource: "https://x/mcp".into(),
            issuer: "https://as".into(),
            token_endpoint: "https://as/token".into(),
            client: StoredClient {
                client_id: "c".into(),
                redirect_uri: "http://127.0.0.1:1/callback".into(),
                source: "dcr".into(),
                ..Default::default()
            },
            tokens: Some(StoredTokens {
                access_token: "at".into(),
                refresh_token: Some("rt".into()),
                expires_at: Some(now_secs() + 3600),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn roundtrip_update_remove_and_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-credentials.json");
        std::fs::write(
            &path,
            r#"{"version":1,"future":true,"servers":{"https://y/mcp":{"resource":"https://y/mcp","issuer":"i","token_endpoint":"t","client":{"client_id":"c","redirect_uri":"r","source":"dcr","kept":1},"tokens":{"access_token":"a","dpop":"z"}}}}"#,
        )
        .unwrap();
        let store = McpAuthStore::new(&path);
        store
            .update("https://x/mcp", |e| *e = Some(entry("linear")))
            .unwrap();
        assert_eq!(
            store.url_for_name("linear").unwrap().as_deref(),
            Some("https://x/mcp")
        );
        let raw: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(raw["future"], true);
        assert_eq!(raw["servers"]["https://y/mcp"]["client"]["kept"], 1);
        assert_eq!(raw["servers"]["https://y/mcp"]["tokens"]["dpop"], "z");
        store.update("https://x/mcp", |e| *e = None).unwrap();
        assert!(store.entry("https://x/mcp").unwrap().is_none());
        assert_eq!(store.entries().unwrap().len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // A file the store creates is private.
            let fresh = dir.path().join("fresh.json");
            McpAuthStore::new(&fresh)
                .update("https://x/mcp", |e| *e = Some(entry("linear")))
                .unwrap();
            assert_eq!(
                std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn corrupt_and_future_files_fail_clearly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m.json");
        std::fs::write(&path, "{").unwrap();
        let err = McpAuthStore::new(&path).entry("x").unwrap_err().to_string();
        assert!(err.contains("corrupt"), "{err}");
        std::fs::write(&path, r#"{"version":2}"#).unwrap();
        let err = McpAuthStore::new(&path).entry("x").unwrap_err().to_string();
        assert!(err.contains("version 2"), "{err}");
    }

    #[test]
    fn expiry_and_redacted_debug() {
        let mut t = entry("a").tokens.unwrap();
        assert!(!t.expires_within(60));
        t.expires_at = Some(now_secs() + 30);
        assert!(t.expires_within(60));
        t.expires_at = None;
        assert!(!t.expires_within(60));
        let mut e = entry("a");
        e.tokens = Some(StoredTokens {
            access_token: "SECRET-AT".into(),
            refresh_token: Some("SECRET-RT".into()),
            ..t
        });
        e.client.client_secret = Some("SECRET-CS".into());
        let shown = format!("{e:?}");
        assert!(!shown.contains("SECRET"), "{shown}");
        assert!(
            shown.contains("<redacted>") && shown.contains("client_id"),
            "{shown}"
        );
    }
}
