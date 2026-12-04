//! [`KeychainCredentials`]: accounts kept in the OS keychain (or, when there is none and the
//! user agrees, an encrypted file), plus read-only accounts from environment variables.
//!
//! Layout (no plain-text file is ever written):
//! * `nixxa/<provider>/<account>` holds one account's secret, and
//!   `nixxa/<provider>/<account>/refresh` its refresh token, if it has one;
//! * `nixxa/_registry` and `nixxa/_registry/<provider>` hold the non-secret account list and
//!   settings ([`registry`], D-022, D-088).

mod encrypted;
mod lock;
mod registry;
mod store;

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;

use nixxa_contracts::{
    AccountInfo, AccountRef, AuthMethod, CloudSession, Credential, Credentials, CredentialsError, ProviderId,
    Revocation, Secret, SecretFingerprints, Timestamp,
};

use crate::cloud::{CloudSource, check_profile};
use crate::issuer::{TokenIssuer, TokenKind};
use encrypted::{EncryptedFile, OpenError};
use registry::{Registry, Stored};
use store::{MemoryStore, OsKeychain, Reach, SecretStore, StoreError};

#[cfg(test)]
use registry::INDEX as REGISTRY;

/// Hears the fingerprints of every secret held whenever a new one is (a cloud session fetched,
/// a sign-in token renewed), before that secret is handed out (D-114).
pub type SecretsListener = Arc<dyn Fn(SecretFingerprints) + Send + Sync>;

/// The label every environment-variable account gets: `<provider>:env`.
pub const ENV_ACCOUNT: &str = "env";
/// A token is renewed when it has less than this left (milliseconds).
const RENEW_MARGIN_MS: u64 = 60_000;
/// A cloud session is asked for again when it has less than this left (milliseconds).
const CLOUD_MARGIN_MS: u64 = 120_000;
/// How long a cloud session whose expiry isn't known is used before the tool is asked again
/// (gcloud prints none; its tokens last an hour by default; long-term AWS keys have none).
const CLOUD_REUSE_MS: u64 = 10 * 60_000;

/// An API key the harness read from an environment variable (e.g. `ANTHROPIC_API_KEY`).
/// The accounts module never reads the environment itself (D-007).
pub struct EnvKey {
    /// The provider the key is for.
    pub provider: ProviderId,
    /// The key.
    pub secret: Secret,
}

impl fmt::Debug for EnvKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnvKey").field("provider", &self.provider).field("secret", &self.secret).finish()
    }
}

/// Settings for [`KeychainCredentials`].
#[derive(Default)]
pub struct KeychainConfig {
    /// Keys from environment variables, exposed as read-only `<provider>:env` accounts. They
    /// are never written to the keychain.
    pub env_keys: Vec<EnvKey>,
    /// The file every change to the accounts is locked on, so two Nixxa instances can't lose
    /// each other's changes (D-088). `None`: only this process is serialised.
    pub lock_file: Option<PathBuf>,
    /// What renews and revokes each provider's sign-in tokens (D-089).
    pub issuers: Vec<Arc<dyn TokenIssuer>>,
    /// Where each cloud provider's sessions come from (D-114).
    pub cloud: Vec<Arc<dyn CloudSource>>,
}

impl fmt::Debug for KeychainConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let issuers: Vec<ProviderId> = self.issuers.iter().map(|issuer| issuer.provider()).collect();
        let cloud: Vec<ProviderId> = self.cloud.iter().map(|source| source.provider()).collect();
        f.debug_struct("KeychainConfig")
            .field("env_keys", &self.env_keys)
            .field("lock_file", &self.lock_file)
            .field("issuers", &issuers)
            .field("cloud", &cloud)
            .finish()
    }
}

/// Where the accounts are kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageStatus {
    /// The keychain (or the encrypted file in use) and the registry can be read.
    Ready,
    /// There is no OS keychain service: why. The encrypted file is the fallback (D-090).
    NoKeychain(String),
    /// The keychain is there but locked, or refused access: why. The user unlocks or allows it;
    /// a new store is never offered next to a keychain that may hold the accounts (D-090).
    Locked(String),
    /// The keychain works but the account registry can't be read: why. Nothing is offered in
    /// its place; it is never overwritten.
    Unreadable(String),
}

/// Accounts in the OS keychain (or an encrypted file), plus read-only environment accounts.
///
/// * An environment account is its provider's default whenever no stored account is.
/// * A keychain that cannot be reached gives [`CredentialsError::Storage`]; environment accounts
///   keep working, and [`KeychainCredentials::use_encrypted_file`] switches to the fallback.
/// * Blocking storage calls run on tokio's blocking pool, so this must be used from inside a
///   tokio runtime.
pub struct KeychainCredentials {
    inner: Arc<Inner>,
}

struct Inner {
    store: RwLock<Arc<dyn SecretStore>>,
    /// Whether `store` is the encrypted file.
    encrypted: RwLock<Option<PathBuf>>,
    env: Vec<(AccountRef, Secret)>,
    /// Serialises read-modify-write within the process.
    lock: Mutex<()>,
    /// Serialises it across processes.
    lock_file: Option<PathBuf>,
    issuers: Vec<Arc<dyn TokenIssuer>>,
    /// One renewal at a time per account: later callers wait and use its result.
    renewing: Mutex<HashMap<AccountRef, Arc<tokio::sync::Mutex<()>>>>,
    cloud: Vec<Arc<dyn CloudSource>>,
    /// Cloud sessions in use. Memory only.
    sessions: Mutex<Sessions>,
    /// Told about new secrets before they are handed out (the session's scrubber).
    listener: RwLock<Option<SecretsListener>>,
}

impl fmt::Debug for KeychainCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let env: Vec<String> = self.inner.env.iter().map(|(account, _)| account.to_string()).collect();
        f.debug_struct("KeychainCredentials").field("env_accounts", &env).finish_non_exhaustive()
    }
}

/// The accounts locks, held by a thread of the blocking pool until this is dropped.
struct Hold {
    _release: std::sync::mpsc::Sender<()>,
}

/// A stored credential with what `get` never hands out.
struct Held {
    credential: Credential,
    refresh: Option<Secret>,
}

impl KeychainCredentials {
    /// Accounts in the OS keychain.
    pub fn new(config: KeychainConfig) -> Self {
        Self::with_store(Arc::new(OsKeychain), config)
    }

    /// Accounts kept in memory only, for tests and offline demos: behaves like the keychain
    /// but nothing outlives the process and the OS keychain is never touched.
    pub fn in_memory(config: KeychainConfig) -> Self {
        Self::with_store(Arc::new(MemoryStore::default()), config)
    }

    fn with_store(store: Arc<dyn SecretStore>, config: KeychainConfig) -> Self {
        let mut env: Vec<(AccountRef, Secret)> = Vec::new();
        for key in config.env_keys {
            let account = AccountRef::new(key.provider, ENV_ACCOUNT);
            if !env.iter().any(|(existing, _)| existing == &account) {
                env.push((account, key.secret));
            }
        }
        Self {
            inner: Arc::new(Inner {
                store: RwLock::new(store),
                encrypted: RwLock::new(None),
                env,
                lock: Mutex::new(()),
                lock_file: config.lock_file,
                issuers: config.issuers,
                renewing: Mutex::new(HashMap::new()),
                cloud: config.cloud,
                sessions: Mutex::new(Sessions::default()),
                listener: RwLock::new(None),
            }),
        }
    }

    /// A non-secret setting kept with the accounts, e.g. `active_account`, or an account's
    /// `model.<provider>:<label>` (kept with that account, so it follows a rename and goes with
    /// a removal).
    pub async fn setting(&self, key: &str) -> Result<Option<String>, CredentialsError> {
        check_setting_key(key)?;
        let key = key.to_string();
        self.blocking(move |inner| Ok(inner.load()?.setting(&key))).await
    }

    /// Sets (or, with `None`, clears) a non-secret setting kept with the accounts. Never put a
    /// secret here: settings are stored next to the account list, in plain JSON.
    pub async fn set_setting(&self, key: &str, value: Option<&str>) -> Result<(), CredentialsError> {
        check_setting_key(key)?;
        if let Some(value) = value {
            if value.len() > 1024 || value.chars().any(char::is_control) {
                return Err(CredentialsError::Invalid(format!(
                    "the value of setting `{key}` is too long or not one line"
                )));
            }
        }
        let (key, value) = (key.to_string(), value.map(str::to_string));
        self.blocking(move |inner| {
            let mut registry = inner.load()?;
            registry.set_setting(&key, value);
            inner.save(&registry)
        })
        .await
    }

    /// Checks that the keychain and the account registry can be read. `list` falls back to
    /// environment accounts when they can't, so the harness calls this to tell the user why the
    /// stored accounts are missing.
    pub async fn check_storage(&self) -> Result<(), CredentialsError> {
        self.blocking(|inner| inner.load().map(|_| ())).await
    }

    /// Whether the accounts can be kept, and if not, whether the keychain service is missing (so
    /// the encrypted file may be offered), locked or refused, or the registry can't be read.
    pub async fn storage_status(&self) -> StorageStatus {
        self.blocking(|inner| {
            Ok(match inner.store().get(registry::INDEX) {
                Err(StoreError(why, Reach::Missing)) => StorageStatus::NoKeychain(why),
                Err(StoreError(why, _)) => StorageStatus::Locked(why),
                Ok(_) => match inner.load() {
                    Ok(_) => StorageStatus::Ready,
                    Err(err) => StorageStatus::Unreadable(err.to_string()),
                },
            })
        })
        .await
        .unwrap_or_else(|err| StorageStatus::NoKeychain(err.to_string()))
    }

    /// The encrypted file in use, if the accounts are kept in one.
    pub fn encrypted_file(&self) -> Option<PathBuf> {
        self.inner.encrypted.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    /// Keeps the accounts in the encrypted file at `path` from now on (D-090): opens it with
    /// `passphrase`, or creates it when `create` (never over an existing file). Only for when the
    /// OS keychain is unavailable and the user agreed. Nothing is switched, written or
    /// overwritten when the file doesn't open.
    pub async fn use_encrypted_file(
        &self,
        path: &Path,
        passphrase: Secret,
        create: bool,
    ) -> Result<(), CredentialsError> {
        let path = path.to_path_buf();
        self.blocking(move |inner| {
            let file = if create {
                EncryptedFile::create(&path, &passphrase)
            } else {
                EncryptedFile::open(&path, &passphrase)
            };
            let file = file.map_err(open_error)?;
            *inner.store.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(file);
            *inner.encrypted.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(path);
            Ok(())
        })
        .await
    }

    /// Moves the accounts of the encrypted file at `path` into the keychain, for when the keychain
    /// works again (D-090), then deletes the file. An account the keychain already has keeps the
    /// keychain's credential and the file's isn't moved (both are listed in [`Imported`]); a
    /// setting the keychain has keeps its value. A wrong passphrase or a damaged file changes
    /// nothing, and the file is deleted only once everything is in the keychain.
    pub async fn import_encrypted_file(&self, path: &Path, passphrase: Secret) -> Result<Imported, CredentialsError> {
        if self.encrypted_file().is_some() {
            return Err(CredentialsError::Unsupported(
                "the accounts are in an encrypted file, not the keychain".into(),
            ));
        }
        let path = path.to_path_buf();
        self.blocking(move |inner| {
            let file = EncryptedFile::open(&path, &passphrase).map_err(open_error)?;
            let from = Registry::load(&file)?;
            let mut into = inner.load()?;
            let store = inner.store();
            let mut report = Imported::default();
            for (provider, accounts) in &from.providers {
                for stored in accounts {
                    let account = AccountRef::new(provider.clone(), stored.label.clone());
                    if into.find(&account).is_some() {
                        report.kept.push(account);
                        continue;
                    }
                    // The secrets first: a registry entry must never point at a missing secret.
                    for name in [entry_name(&account), refresh_name(&account)] {
                        if let Some(value) = file.get(&name).map_err(storage)? {
                            store.set(&name, &value).map_err(storage)?;
                        }
                    }
                    let list = into.providers.entry(provider.clone()).or_default();
                    let mut moved = stored.clone();
                    moved.is_default = list.is_empty() || (stored.is_default && !list.iter().any(|a| a.is_default));
                    list.push(moved);
                    report.moved.push(account);
                }
            }
            for (key, value) in &from.settings {
                into.settings.entry(key.clone()).or_insert_with(|| value.clone());
            }
            into.save(&*store)?;
            std::fs::remove_file(&path).map_err(|err| {
                CredentialsError::Storage(format!(
                    "the accounts were moved into the keychain, but {} couldn't be deleted: {err}",
                    path.display()
                ))
            })?;
            Ok(report)
        })
        .await
    }

    /// Runs `f` on the blocking pool with the registry locked, in this process and, with a lock
    /// file, across processes.
    async fn blocking<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Inner) -> Result<T, CredentialsError> + Send + 'static,
    ) -> Result<T, CredentialsError> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = inner.lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match inner.lock_file.clone() {
                Some(path) => lock::exclusive(&path, || f(&inner)),
                None => f(&inner),
            }
        })
        .await
        .map_err(|_| CredentialsError::Storage("the keychain task stopped unexpectedly".into()))?
    }

    /// Runs `f` on the blocking pool without taking the locks, for code that holds them through
    /// a [`Hold`].
    async fn unlocked<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Inner) -> Result<T, CredentialsError> + Send + 'static,
    ) -> Result<T, CredentialsError> {
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || f(&inner))
            .await
            .map_err(|_| CredentialsError::Storage("the keychain task stopped unexpectedly".into()))?
    }

    /// Takes the same locks as [`Self::blocking`] (this process's, then the lock file's) and keeps
    /// them until the [`Hold`] is dropped, across awaits: a thread of the blocking pool holds
    /// them, so the order is the same as everywhere else and nothing can deadlock on it.
    async fn hold(&self) -> Result<Hold, CredentialsError> {
        let inner = self.inner.clone();
        let (ready, acquired) = tokio::sync::oneshot::channel::<Result<(), CredentialsError>>();
        let (release, released) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || {
            let ready = Mutex::new(Some(ready));
            let tell = |result: Result<(), CredentialsError>| {
                if let Some(ready) = ready.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
                    let _ = ready.send(result);
                }
            };
            let _guard = inner.lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let wait = || {
                tell(Ok(()));
                // Until the `Hold` is dropped, which drops the sender.
                let _ = released.recv();
                Ok(())
            };
            let result = match inner.lock_file.clone() {
                Some(path) => lock::exclusive(&path, wait),
                None => wait(),
            };
            if let Err(err) = result {
                tell(Err(err));
            }
        });
        acquired.await.map_err(|_| CredentialsError::Storage("the keychain task stopped unexpectedly".into()))??;
        Ok(Hold { _release: release })
    }

    /// Renews `account`'s token if it is about to expire; one renewal for every caller, in this
    /// process and in every other Nixxa sharing the lock file (D-089).
    async fn renewed(&self, account: &AccountRef) -> Result<Credential, CredentialsError> {
        let held = self.held(account).await?;
        if let Credential::CloudProfile { .. } = &held.credential {
            return self.cloud_session(account).await.map(Credential::CloudSession);
        }
        if !needs_renewal(&held.credential) {
            return Ok(held.credential);
        }
        // Callers in this process queue here, so only one of them waits for the lock file.
        let gate = {
            let mut renewing = self.inner.renewing.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            renewing.entry(account.clone()).or_default().clone()
        };
        let _turn = gate.lock().await;
        // The check, the renewal and the write all happen under the accounts lock: another
        // instance that renewed while this one waited has stored its token, and it is used as it
        // is; a refresh token is never used twice (a reuse revokes the family at some providers).
        let _hold = self.hold().await?;
        let target = account.clone();
        let held = self.unlocked(move |inner| inner.held(&target)).await?;
        if !needs_renewal(&held.credential) {
            return Ok(held.credential);
        }
        let Some(refresh) = held.refresh else { return Err(CredentialsError::Expired(account.clone())) };
        let issuer =
            self.inner.issuers.iter().find(|issuer| issuer.provider() == account.provider).cloned().ok_or_else(
                || CredentialsError::RefreshFailed {
                    account: account.clone(),
                    why: format!("Nixxa can't renew {} sign-ins", account.provider),
                },
            )?;
        let renewed = issuer
            .renew(&refresh)
            .await
            .map_err(|why| CredentialsError::RefreshFailed { account: account.clone(), why })?;
        let (token, expires_at) = (renewed.token, renewed.expires_at);
        let refresh = renewed.refresh.unwrap_or(refresh);
        let fresh = Credential::BearerToken { token: token.clone(), expires_at, refresh: None };
        let stored = Credential::BearerToken { token, expires_at, refresh: Some(refresh) };
        let target = account.clone();
        self.unlocked(move |inner| inner.replace_token(&target, &stored)).await?;
        // Told with the accounts lock released: the fingerprints are read under it.
        drop(_hold);
        self.tell_listener(account).await?;
        Ok(fresh)
    }

    /// Hands `listener` the fingerprints of every secret held, each time a new one is, before it
    /// is handed out; replaces any listener before.
    pub fn on_new_secrets(&self, listener: SecretsListener) {
        *self.inner.listener.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(listener);
    }

    /// Tells the listener, if there is one, what is held now. A secret it can't be told about
    /// isn't handed out: text holding it couldn't be scrubbed.
    async fn tell_listener(&self, account: &AccountRef) -> Result<(), CredentialsError> {
        let listener = self.inner.listener.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        let Some(listener) = listener else { return Ok(()) };
        let prints = self.fingerprints().await.map_err(|err| CredentialsError::RefreshFailed {
            account: account.clone(),
            why: format!("the new credentials couldn't be made known to the scrubber ({err})"),
        })?;
        listener(prints);
        Ok(())
    }

    async fn held(&self, account: &AccountRef) -> Result<Held, CredentialsError> {
        let account = account.clone();
        self.blocking(move |inner| inner.held(&account)).await
    }

    /// A cloud account's session: the one in use while it is good, else a new one from its
    /// cloud's tool, asked once however many callers wait (D-114). Never stored. The scrubber is
    /// told before it is handed out; a session fetched for a profile the account no longer has
    /// (it was pointed elsewhere, or renamed, meanwhile) is never kept.
    async fn cloud_session(&self, account: &AccountRef) -> Result<CloudSession, CredentialsError> {
        let cached = |inner: &Inner| {
            let sessions = inner.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            sessions.held.get(account).filter(|(_, due)| *due > now_ms()).map(|(session, _)| session.clone())
        };
        if let Some(session) = cached(&self.inner) {
            return Ok(session);
        }
        let gate = {
            let mut renewing = self.inner.renewing.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            renewing.entry(account.clone()).or_default().clone()
        };
        let _turn = gate.lock().await;
        if let Some(session) = cached(&self.inner) {
            return Ok(session);
        }
        let failed = |why: String| CredentialsError::RefreshFailed { account: account.clone(), why };
        let source = self
            .inner
            .cloud
            .iter()
            .find(|source| source.provider() == account.provider)
            .cloned()
            .ok_or_else(|| failed(format!("Nixxa has no way to reach {} accounts", account.provider)))?;
        loop {
            // The generation first, then the profile: a change after this is seen below.
            let generation =
                self.inner.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner).generation(account);
            let Credential::CloudProfile { profile } = self.held(account).await?.credential else {
                return Err(failed("it isn't a cloud account any more".into()));
            };
            let session = source.session(&profile).await.map_err(failed)?;
            let now = now_ms();
            let due = match session.expires_at() {
                Some(at) if at.0 <= now.saturating_add(CLOUD_MARGIN_MS) => {
                    return Err(failed("the credentials it gave have expired, or are about to".into()));
                }
                Some(at) => at.0 - CLOUD_MARGIN_MS,
                None => now.saturating_add(CLOUD_REUSE_MS),
            };
            {
                let mut sessions = self.inner.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if sessions.generation(account) != generation {
                    // Pointed at another profile while this one was asked: ask again.
                    continue;
                }
                sessions.held.insert(account.clone(), (session.clone(), due));
            }
            if let Err(err) = self.tell_listener(account).await {
                self.forget_session(account);
                return Err(err);
            }
            return Ok(session);
        }
    }

    /// Forgets a cloud account's session (it was renamed, replaced or removed), and any being
    /// fetched for it.
    fn forget_session(&self, account: &AccountRef) {
        let mut sessions = self.inner.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        sessions.held.remove(account);
        *sessions.generations.entry(account.clone()).or_default() += 1;
    }
}

/// Cloud sessions in use, in memory only, and a count per account of the times its session was
/// forgotten, so one fetched before that is never kept.
#[derive(Default)]
struct Sessions {
    /// Each session, with when it is due again (ms since the epoch).
    held: HashMap<AccountRef, (CloudSession, u64)>,
    generations: HashMap<AccountRef, u64>,
}

impl Sessions {
    fn generation(&self, account: &AccountRef) -> u64 {
        self.generations.get(account).copied().unwrap_or_default()
    }
}

/// Milliseconds since the epoch, now.
fn now_ms() -> u64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

fn needs_renewal(credential: &Credential) -> bool {
    matches!(credential, Credential::BearerToken { expires_at: Some(at), .. } if at.0 <= now_ms().saturating_add(RENEW_MARGIN_MS))
}

impl Inner {
    fn store(&self) -> Arc<dyn SecretStore> {
        self.store.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    fn env_secret(&self, account: &AccountRef) -> Option<&Secret> {
        self.env.iter().find(|(env, _)| env == account).map(|(_, secret)| secret)
    }

    fn is_env(&self, account: &AccountRef) -> bool {
        account.account == ENV_ACCOUNT && self.env_secret(account).is_some()
    }

    fn load(&self) -> Result<Registry, CredentialsError> {
        Registry::load(&*self.store())
    }

    fn save(&self, registry: &Registry) -> Result<(), CredentialsError> {
        registry.save(&*self.store())
    }

    /// Stored accounts plus environment accounts; an environment account is its provider's
    /// default when no stored account is.
    fn all(&self) -> Result<Vec<AccountInfo>, CredentialsError> {
        let mut accounts = self.load()?.infos();
        for (account, secret) in &self.env {
            let has_default = accounts.iter().any(|a| a.account.provider == account.provider && a.is_default);
            accounts.push(env_info(account, secret, !has_default));
        }
        Ok(accounts)
    }

    /// Everything except environment accounts can only be read from the keychain if the
    /// registry is reachable; environment accounts work without it.
    fn all_or_env(&self) -> Result<Vec<AccountInfo>, CredentialsError> {
        match self.all() {
            Ok(accounts) => Ok(accounts),
            Err(err) if self.env.is_empty() => Err(err),
            Err(_) => Ok(self.env.iter().map(|(account, secret)| env_info(account, secret, true)).collect()),
        }
    }

    /// The stored credential, refresh token included.
    fn held(&self, account: &AccountRef) -> Result<Held, CredentialsError> {
        if let Some(secret) = self.env_secret(account) {
            return Ok(Held { credential: Credential::ApiKey(secret.clone()), refresh: None });
        }
        let registry = self.load()?;
        let stored = registry.find(account).ok_or_else(|| CredentialsError::NotFound(account.clone()))?;
        if stored.method == AuthMethod::Local {
            // A local server has no secret: its base URL is the registry hint.
            let base_url = stored.hint.clone().ok_or_else(|| {
                CredentialsError::Storage(format!("the base URL of `{account}` is missing from the registry"))
            })?;
            return Ok(Held { credential: Credential::Local { base_url }, refresh: None });
        }
        if stored.method == AuthMethod::Cloud {
            // A cloud account has no secret here: its profile's name is the registry hint.
            let profile = stored.hint.clone().ok_or_else(|| {
                CredentialsError::Storage(format!("the profile of `{account}` is missing from the registry"))
            })?;
            return Ok(Held { credential: Credential::CloudProfile { profile }, refresh: None });
        }
        let store = self.store();
        let value = store
            .get(&entry_name(account))
            .map_err(storage)?
            .ok_or_else(|| CredentialsError::Storage(format!("the keychain entry for `{account}` is missing")))?;
        if stored.method != AuthMethod::SignIn {
            return Ok(Held { credential: Credential::ApiKey(Secret::new(value)), refresh: None });
        }
        let refresh = if stored.refresh {
            let refresh = store.get(&refresh_name(account)).map_err(storage)?.ok_or_else(|| {
                CredentialsError::Storage(format!("the refresh token of `{account}` is missing from the keychain"))
            })?;
            Some(Secret::new(refresh))
        } else {
            None
        };
        let expires_at = stored.expires_at.map(Timestamp);
        Ok(Held {
            credential: Credential::BearerToken { token: Secret::new(value), expires_at, refresh: None },
            refresh,
        })
    }

    fn add(&self, account: AccountRef, credential: Credential) -> Result<AccountInfo, CredentialsError> {
        if account.account == ENV_ACCOUNT {
            return Err(CredentialsError::Unsupported(format!(
                "`{account}` is reserved for the {} environment variable and is read-only",
                account.provider
            )));
        }
        check_names(&account)?;
        let (secret, refresh, expires_at) = match &credential {
            Credential::ApiKey(secret) => {
                check_key(secret)?;
                (Some(secret), None, None)
            }
            Credential::Local { base_url } => {
                check_base_url(base_url)?;
                (None, None, None)
            }
            Credential::BearerToken { token, expires_at, refresh } => {
                check_key(token)?;
                if let Some(refresh) = refresh {
                    check_key(refresh)?;
                }
                (Some(token), refresh.as_ref(), expires_at.map(|at| at.0))
            }
            Credential::CloudProfile { profile } => {
                check_profile(profile).map_err(CredentialsError::Invalid)?;
                (None, None, None)
            }
            Credential::CloudSession(_) => {
                return Err(CredentialsError::Invalid(
                    "a cloud session is short-lived and never stored: add the profile it comes from".into(),
                ));
            }
        };

        let mut registry = self.load()?;
        let accounts = registry.providers.entry(account.provider.clone()).or_default();
        let existing = accounts.iter().position(|a| a.label == account.account);
        let previous = existing.map(|n| accounts.remove(n));
        let stored = Stored {
            label: account.account.clone(),
            method: credential.method(),
            is_default: previous.as_ref().map_or(accounts.is_empty(), |p| p.is_default),
            hint: credential.display_hint(),
            expires_at,
            refresh: refresh.is_some(),
            // Settings stay with the account when its key is replaced.
            settings: previous.as_ref().map(|p| p.settings.clone()).unwrap_or_default(),
        };
        accounts.push(stored.clone());
        let info = stored.info(&account.provider);
        let store = self.store();
        // Secrets first: a registry entry must never point at a missing secret.
        if let Some(secret) = secret {
            store.set(&entry_name(&account), secret.expose()).map_err(storage)?;
        }
        if let Some(refresh) = refresh {
            store.set(&refresh_name(&account), refresh.expose()).map_err(storage)?;
        }
        self.save(&registry)?;
        // What the new credential doesn't have: an API key replaced by a local server leaves no
        // secret behind, a token without a refresh token leaves no old one.
        if secret.is_none() {
            store.delete(&entry_name(&account)).map_err(storage)?;
        }
        if refresh.is_none() {
            store.delete(&refresh_name(&account)).map_err(storage)?;
        }
        Ok(info)
    }

    /// Stores a renewed token in place, keeping everything else about the account.
    fn replace_token(&self, account: &AccountRef, credential: &Credential) -> Result<(), CredentialsError> {
        let Credential::BearerToken { token, expires_at, refresh } = credential else {
            return Err(CredentialsError::Invalid("only a token can be renewed".into()));
        };
        let mut registry = self.load()?;
        let stored = registry.find_mut(account).ok_or_else(|| CredentialsError::NotFound(account.clone()))?;
        stored.expires_at = expires_at.map(|at| at.0);
        stored.hint = Some(token.hint()).filter(|hint| !hint.is_empty());
        stored.refresh = refresh.is_some();
        let store = self.store();
        store.set(&entry_name(account), token.expose()).map_err(storage)?;
        if let Some(refresh) = refresh {
            store.set(&refresh_name(account), refresh.expose()).map_err(storage)?;
        }
        self.save(&registry)
    }

    /// The account's method and token, for revoking it before it's removed.
    fn for_removal(&self, account: &AccountRef) -> Result<(AuthMethod, Option<Held>), CredentialsError> {
        if self.is_env(account) {
            return Err(CredentialsError::Unsupported(format!(
                "`{account}` comes from an environment variable and cannot be removed"
            )));
        }
        let registry = self.load()?;
        let stored = registry.find(account).ok_or_else(|| CredentialsError::NotFound(account.clone()))?;
        let method = stored.method;
        let held = match method {
            AuthMethod::SignIn => Some(self.held(account)?),
            _ => None,
        };
        Ok((method, held))
    }

    fn remove(&self, account: &AccountRef) -> Result<(), CredentialsError> {
        let mut registry = self.load()?;
        let accounts =
            registry.providers.get_mut(&account.provider).ok_or_else(|| CredentialsError::NotFound(account.clone()))?;
        let n = accounts
            .iter()
            .position(|a| a.label == account.account)
            .ok_or_else(|| CredentialsError::NotFound(account.clone()))?;
        let removed = accounts.remove(n);
        // Keep a default for the provider if any stored account is left.
        if removed.is_default {
            if let Some(next) = accounts.first_mut() {
                next.is_default = true;
            }
        }
        if registry.settings.get("active_account").is_some_and(|active| active == &account.to_string()) {
            registry.settings.remove("active_account");
        }
        // The registry first: an orphaned secret is harmless, a dangling registry entry is not.
        self.save(&registry)?;
        let store = self.store();
        store.delete(&entry_name(account)).map_err(storage)?;
        store.delete(&refresh_name(account)).map_err(storage)
    }

    fn rename(&self, account: &AccountRef, label: &str) -> Result<AccountInfo, CredentialsError> {
        if self.is_env(account) {
            return Err(CredentialsError::Unsupported(format!(
                "`{account}` comes from an environment variable and can't be renamed"
            )));
        }
        let renamed = AccountRef::new(account.provider.clone(), label);
        if renamed.account == ENV_ACCOUNT {
            return Err(CredentialsError::Invalid(format!("`{renamed}` is reserved for the environment variable")));
        }
        check_names(&renamed)?;
        let mut registry = self.load()?;
        if registry.find(account).is_none() {
            return Err(CredentialsError::NotFound(account.clone()));
        }
        if registry.find(&renamed).is_some() {
            return Err(CredentialsError::Invalid(format!("`{renamed}` already exists")));
        }
        let stored = registry.find_mut(account).ok_or_else(|| CredentialsError::NotFound(account.clone()))?;
        stored.label = renamed.account.clone();
        let (method, refresh) = (stored.method, stored.refresh);
        let info = stored.info(&renamed.provider);
        if registry.settings.get("active_account").is_some_and(|active| active == &account.to_string()) {
            registry.settings.insert("active_account".into(), renamed.to_string());
        }
        let store = self.store();
        // The secrets under the new name first, then the registry, then the old names go.
        let mut moved = Vec::new();
        if !matches!(method, AuthMethod::Local | AuthMethod::Cloud) {
            moved.push((entry_name(account), entry_name(&renamed)));
        }
        if refresh {
            moved.push((refresh_name(account), refresh_name(&renamed)));
        }
        for (from, to) in &moved {
            let value = store
                .get(from)
                .map_err(storage)?
                .ok_or_else(|| CredentialsError::Storage(format!("the keychain entry for `{account}` is missing")))?;
            store.set(to, &value).map_err(storage)?;
        }
        self.save(&registry)?;
        for (from, _) in &moved {
            store.delete(from).map_err(storage)?;
        }
        Ok(info)
    }

    fn set_default(&self, account: &AccountRef) -> Result<(), CredentialsError> {
        let mut registry = self.load()?;
        let env = self.is_env(account);
        if !env && registry.find(account).is_none() {
            return Err(CredentialsError::NotFound(account.clone()));
        }
        // Choosing the environment account clears every stored default for the provider.
        if let Some(accounts) = registry.providers.get_mut(&account.provider) {
            for stored in accounts {
                stored.is_default = stored.label == account.account && !env;
            }
        }
        self.save(&registry)
    }
}

fn env_info(account: &AccountRef, secret: &Secret, is_default: bool) -> AccountInfo {
    AccountInfo {
        account: account.clone(),
        method: AuthMethod::Env,
        is_default,
        hint: Some(secret.hint()).filter(|hint| !hint.is_empty()),
    }
}

#[async_trait]
impl Credentials for KeychainCredentials {
    async fn list(&self, provider: Option<&ProviderId>) -> Result<Vec<AccountInfo>, CredentialsError> {
        let provider = provider.cloned();
        let accounts = self.blocking(Inner::all_or_env).await?;
        Ok(accounts.into_iter().filter(|a| provider.as_ref().is_none_or(|p| &a.account.provider == p)).collect())
    }

    async fn get(&self, account: &AccountRef) -> Result<Credential, CredentialsError> {
        self.renewed(account).await
    }

    async fn default_account(&self, provider: &ProviderId) -> Result<Option<AccountRef>, CredentialsError> {
        let accounts = self.list(Some(provider)).await?;
        Ok(accounts.into_iter().find(|a| a.is_default).map(|a| a.account))
    }

    async fn add(&self, account: AccountRef, credential: Credential) -> Result<AccountInfo, CredentialsError> {
        let target = account.clone();
        let info = self.blocking(move |inner| inner.add(account, credential)).await?;
        self.forget_session(&target);
        Ok(info)
    }

    async fn remove(&self, account: &AccountRef) -> Result<Revocation, CredentialsError> {
        let target = account.clone();
        let (method, held) = self.blocking(move |inner| inner.for_removal(&target)).await?;
        // Revoke while the tokens are still held; the account goes either way.
        let revocation = match (method, held) {
            (AuthMethod::SignIn, Some(held)) => self.revoke(account, &held).await,
            _ => Revocation::NotApplicable,
        };
        let target = account.clone();
        self.blocking(move |inner| inner.remove(&target)).await?;
        self.inner.renewing.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(account);
        self.forget_session(account);
        Ok(revocation)
    }

    async fn rename(&self, account: &AccountRef, label: &str) -> Result<AccountInfo, CredentialsError> {
        self.forget_session(account);
        let (account, label) = (account.clone(), label.to_string());
        self.blocking(move |inner| inner.rename(&account, &label)).await
    }

    async fn set_default(&self, account: &AccountRef) -> Result<(), CredentialsError> {
        let account = account.clone();
        self.blocking(move |inner| inner.set_default(&account)).await
    }

    async fn fingerprints(&self) -> Result<SecretFingerprints, CredentialsError> {
        let salt = crate::fingerprint::salt()?;
        self.blocking(move |inner| {
            let mut prints = SecretFingerprints::new(salt);
            for info in inner.all_or_env()? {
                let held = inner.held(&info.account)?;
                crate::fingerprint::add(&mut prints, &info.account, &held.credential);
                if let Some(refresh) = &held.refresh {
                    crate::fingerprint::add_refresh(&mut prints, &info.account, refresh);
                }
            }
            // Cloud sessions in use are secrets held too, in memory.
            let sessions = inner.sessions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            for (account, (session, _)) in &sessions.held {
                crate::fingerprint::add(&mut prints, account, &Credential::CloudSession(session.clone()));
            }
            Ok(prints)
        })
        .await
    }

    async fn validate(&self, account: &AccountRef) -> Result<(), CredentialsError> {
        match self.get(account).await? {
            Credential::ApiKey(secret) | Credential::BearerToken { token: secret, .. } => check_key(&secret),
            Credential::Local { base_url } => check_base_url(&base_url),
            _ => Ok(()),
        }
    }
}

impl KeychainCredentials {
    /// Revokes a sign-in token through its provider's issuer, or says what to do instead.
    /// Revokes a sign-in's refresh token (which ends the access tokens issued from it, RFC 7009)
    /// and then its access token, through its provider's issuer; or says what to do instead.
    async fn revoke(&self, account: &AccountRef, held: &Held) -> Revocation {
        let issuer = self.inner.issuers.iter().find(|issuer| issuer.provider() == account.provider).cloned();
        let Some(issuer) = issuer else {
            return if account.provider.as_str() == crate::methods::openrouter::PROVIDER {
                Revocation::Unsupported {
                    what_to_do: format!(
                        "OpenRouter keys can only be revoked with a management key: delete it at {}",
                        crate::methods::openrouter::KEYS_PAGE
                    ),
                }
            } else {
                Revocation::Unsupported {
                    what_to_do: format!(
                        "Nixxa can't revoke {} sign-ins: revoke it in its account settings",
                        account.provider
                    ),
                }
            };
        };
        let mut tokens = Vec::new();
        if let Some(refresh) = &held.refresh {
            tokens.push((refresh, TokenKind::Refresh));
        }
        if let Credential::BearerToken { token, .. } = &held.credential {
            tokens.push((token, TokenKind::Access));
        }
        let mut failed = Vec::new();
        for (token, kind) in tokens {
            if let Err(why) = issuer.revoke(token, kind).await {
                let which = if kind == TokenKind::Refresh { "refresh token" } else { "access token" };
                failed.push(format!("the {which}: {why}"));
            }
        }
        if failed.is_empty() {
            Revocation::Revoked
        } else {
            Revocation::Failed {
                why: format!(
                    "couldn't revoke {}; it may still work, so revoke it in {}'s settings",
                    failed.join("; "),
                    account.provider
                ),
            }
        }
    }
}

/// The keychain entry holding an account's secret.
fn entry_name(account: &AccountRef) -> String {
    format!("nixxa/{}/{}", account.provider, account.account)
}

/// The keychain entry holding an account's refresh token.
fn refresh_name(account: &AccountRef) -> String {
    format!("nixxa/{}/{}/refresh", account.provider, account.account)
}

/// Provider and label become part of a keychain entry name, so keep them plain. Lower-case
/// only: Windows Credential Manager matches names case-insensitively, so `anthropic:Work` and
/// `anthropic:work` would share one secret.
fn check_names(account: &AccountRef) -> Result<(), CredentialsError> {
    let ok = |s: &str| {
        !s.is_empty()
            && s.len() <= 64
            && !s.starts_with('_')
            && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
    };
    if ok(account.provider.as_str()) && ok(&account.account) {
        Ok(())
    } else {
        Err(CredentialsError::Invalid(format!(
            "`{account}`: provider and label must be 1–64 lower-case letters, digits, `-`, `_` or `.`, \
             not starting with `_`"
        )))
    }
}

/// A local shape check on an API key. The message never contains the key.
fn check_key(secret: &Secret) -> Result<(), CredentialsError> {
    let key = secret.expose();
    if key.is_empty() {
        return Err(CredentialsError::Invalid("the API key is empty".into()));
    }
    if key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(CredentialsError::Invalid("the API key contains spaces or control characters".into()));
    }
    Ok(())
}

/// Setting names are plain: letters, digits, `.`, `_`, `-`, `:`, up to 128 characters.
fn check_setting_key(key: &str) -> Result<(), CredentialsError> {
    let ok = !key.is_empty()
        && key.len() <= 128
        && key.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ':'));
    if ok {
        Ok(())
    } else {
        Err(CredentialsError::Invalid(format!("`{}` is not a valid setting name", key.escape_debug())))
    }
}

/// A local server's base URL: `http://` or `https://`, no credentials in it, no spaces or
/// control characters, at most 512 characters (it is kept in the registry, which must fit one
/// keychain entry per provider). Not a secret, so it may appear in messages.
fn check_base_url(url: &str) -> Result<(), CredentialsError> {
    let invalid = |why: &str| CredentialsError::Invalid(format!("base URL `{}`: {why}", url.escape_debug()));
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .ok_or_else(|| invalid("must start with http:// or https://"))?;
    if url.len() > 512 || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(invalid("must be one line without spaces, at most 512 characters"));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return Err(invalid("has no host"));
    }
    if authority.contains('@') {
        return Err(invalid("must not contain a user name or password; store a key separately"));
    }
    Ok(())
}

fn open_error(err: OpenError) -> CredentialsError {
    match err {
        OpenError::WrongPassphrase => CredentialsError::Invalid(err.to_string()),
        other => CredentialsError::Storage(other.to_string()),
    }
}

fn storage(err: StoreError) -> CredentialsError {
    CredentialsError::Storage(err.0)
}

/// What an import of the encrypted file into the keychain did (D-090).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Imported {
    /// Accounts moved into the keychain.
    pub moved: Vec<AccountRef>,
    /// Accounts the keychain already had under the same name: the keychain's are kept, and the
    /// file's are not moved.
    pub kept: Vec<AccountRef>,
}

#[cfg(test)]
mod cloud_tests;
#[cfg(test)]
mod stage9_tests;
#[cfg(test)]
mod tests;
