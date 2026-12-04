//! Stage 9 tests: many accounts, the sharded registry and its migration, two instances at once,
//! renaming, renewing and revoking tokens, and the encrypted file. All on in-memory or temporary
//! stores; nothing touches the real keychain or the network.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use nixxa_contracts::{
    AccountRef, AuthMethod, Credential, Credentials, CredentialsError, ProviderId, Revocation, Secret, Timestamp,
};

use super::registry::{ENTRY_LIMIT, units};
use super::store::Reach;
use super::store::{MemoryStore, SecretStore, StoreError};
use super::{Imported, KeychainConfig, KeychainCredentials, REGISTRY, StorageStatus, now_ms};
use crate::issuer::{Renewed, TokenIssuer, TokenKind};

fn acct(provider: &str, label: &str) -> AccountRef {
    AccountRef::new(provider, label)
}

fn key(text: &str) -> Credential {
    Credential::ApiKey(Secret::new(text))
}

fn over(store: &Arc<dyn SecretStore>, config: KeychainConfig) -> KeychainCredentials {
    KeychainCredentials::with_store(store.clone(), config)
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nixxa-accounts-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A keychain that takes its time reading, so two instances interleave between a read and a
/// write the way two real processes can.
struct Slow(Arc<MemoryStore>);

impl SecretStore for Slow {
    fn get(&self, name: &str) -> Result<Option<String>, StoreError> {
        std::thread::sleep(Duration::from_millis(3));
        self.0.get(name)
    }
    fn set(&self, name: &str, value: &str) -> Result<(), StoreError> {
        self.0.set(name, value)
    }
    fn delete(&self, name: &str) -> Result<(), StoreError> {
        self.0.delete(name)
    }
}

#[tokio::test]
async fn two_instances_adding_at_once_lose_nothing() {
    let memory = Arc::new(MemoryStore::default());
    let store: Arc<dyn SecretStore> = Arc::new(Slow(memory.clone()));
    let lock = scratch("concurrent").join("accounts.lock");
    let config = || KeychainConfig { lock_file: Some(lock.clone()), ..KeychainConfig::default() };
    // Two instances: separate in-process locks, one keychain, one lock file.
    let (one, two) = (Arc::new(over(&store, config())), Arc::new(over(&store, config())));
    let mut tasks = Vec::new();
    for n in 0..8 {
        for (who, credentials) in [("one", one.clone()), ("two", two.clone())] {
            tasks.push(tokio::spawn(async move {
                let provider = if n % 2 == 0 { "gemini" } else { "openai" };
                credentials.add(acct(provider, &format!("{who}-{n}")), key(&format!("sk-{who}-{n}-0000"))).await
            }));
        }
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }
    let listed = one.list(None).await.unwrap();
    assert_eq!(
        listed.len(),
        16,
        "every add survived: {:?}",
        listed.iter().map(|a| a.account.to_string()).collect::<Vec<_>>()
    );
    for provider in ["gemini", "openai"] {
        let defaults = listed.iter().filter(|a| a.account.provider.as_str() == provider && a.is_default).count();
        assert_eq!(defaults, 1, "one default for {provider}");
    }
}

#[tokio::test]
async fn a_provider_holds_as_many_accounts_as_fit_one_windows_entry_and_no_more() {
    let memory = Arc::new(MemoryStore::default());
    let store: Arc<dyn SecretStore> = memory.clone();
    let credentials = over(&store, KeychainConfig::default());
    let mut added = 0;
    let err = loop {
        let label = format!("account-number-{added:02}");
        match credentials.add(acct("gemini", &label), key(&format!("AIza-key-{added:04}-abcd"))).await {
            Ok(_) => added += 1,
            Err(err) => break err,
        }
        assert!(added < 200, "the limit never hit");
    };
    assert!(added >= 12, "a dozen accounts with long labels fit: {added}");
    let CredentialsError::Invalid(message) = err else { panic!("{err:?}") };
    assert!(message.contains("gemini has too many accounts") && message.contains("Windows"), "{message}");
    assert_eq!(credentials.list(None).await.unwrap().len(), added, "the refused add changed nothing");
    for name in memory.names().iter().filter(|name| name.starts_with(REGISTRY)) {
        assert!(units(&memory.raw(name).unwrap()) <= ENTRY_LIMIT, "{name} fits");
    }
    // Another provider has its own entry, so it isn't affected.
    credentials.add(acct("openai", "work"), key("sk-openai-work-0000")).await.unwrap();
}

#[tokio::test]
async fn a_stage_3_registry_opens_and_is_rewritten_sharded_on_the_first_change() {
    let memory = Arc::new(MemoryStore::default());
    let store: Arc<dyn SecretStore> = memory.clone();
    // Exactly what Stage 3 wrote: one entry with every account and setting.
    store
        .set(
            REGISTRY,
            r#"{"version":1,"accounts":[{"account":{"provider":"anthropic","account":"default"},"method":"api_key","is_default":true,"hint":"7f3a"},{"account":{"provider":"local","account":"default"},"method":"local","is_default":true,"hint":"http://localhost:1234/v1"}],"settings":{"active_account":"local:default","model.local:default":"qwen3-8b"}}"#,
        )
        .unwrap();
    store.set("nixxa/anthropic/default", "sk-ant-stage3-key-7f3a").unwrap();
    let credentials = over(&store, KeychainConfig::default());

    assert_eq!(credentials.list(None).await.unwrap().len(), 2, "the old registry opens");
    assert_eq!(credentials.get(&acct("anthropic", "default")).await.unwrap(), key("sk-ant-stage3-key-7f3a"));
    assert_eq!(credentials.setting("model.local:default").await.unwrap().as_deref(), Some("qwen3-8b"));
    assert!(memory.raw(REGISTRY).unwrap().contains("\"version\":1"), "reading writes nothing");

    credentials.add(acct("gemini", "work"), key("AIza-gemini-work-0001")).await.unwrap();
    let index = memory.raw(REGISTRY).unwrap();
    assert_eq!(
        index,
        r#"{"version":2,"providers":["anthropic","gemini","local"],"settings":{"active_account":"local:default"}}"#
    );
    assert!(
        memory.raw("nixxa/_registry/local").unwrap().contains(r#""s":{"model":"qwen3-8b"}"#),
        "the model moved to its account"
    );
    let relaunched = over(&store, KeychainConfig::default());
    assert_eq!(relaunched.list(None).await.unwrap().len(), 3);
    assert_eq!(relaunched.setting("model.local:default").await.unwrap().as_deref(), Some("qwen3-8b"));
    assert_eq!(relaunched.setting("active_account").await.unwrap().as_deref(), Some("local:default"));
}

#[tokio::test]
async fn renaming_moves_the_secrets_the_settings_and_the_active_account() {
    let memory = Arc::new(MemoryStore::default());
    let store: Arc<dyn SecretStore> = memory.clone();
    let credentials = over(&store, KeychainConfig::default());
    let token = Credential::BearerToken {
        token: Secret::new("tok-signed-in-0001"),
        expires_at: Some(Timestamp(now_ms() + 3_600_000)),
        refresh: Some(Secret::new("ref-signed-in-0002")),
    };
    credentials.add(acct("openai", "default"), token).await.unwrap();
    credentials.set_setting("model.openai:default", Some("gpt-5")).await.unwrap();
    credentials.set_setting("active_account", Some("openai:default")).await.unwrap();

    let info = credentials.rename(&acct("openai", "default"), "work").await.unwrap();
    assert_eq!((info.account, info.method, info.is_default), (acct("openai", "work"), AuthMethod::SignIn, true));
    assert_eq!(credentials.setting("model.openai:work").await.unwrap().as_deref(), Some("gpt-5"));
    assert_eq!(credentials.setting("active_account").await.unwrap().as_deref(), Some("openai:work"));
    assert_eq!(
        memory.names(),
        ["nixxa/_registry", "nixxa/_registry/openai", "nixxa/openai/work", "nixxa/openai/work/refresh"],
        "nothing is left under the old name"
    );
    for bad in ["Work", "env", "has space", ""] {
        assert!(credentials.rename(&acct("openai", "work"), bad).await.is_err(), "{bad:?}");
    }
}

#[tokio::test]
async fn removing_takes_the_accounts_settings_and_the_active_account_with_it() {
    let memory = Arc::new(MemoryStore::default());
    let store: Arc<dyn SecretStore> = memory.clone();
    let credentials = over(&store, KeychainConfig::default());
    credentials.add(acct("gemini", "work"), key("AIza-gemini-work-0001")).await.unwrap();
    credentials.set_setting("model.gemini:work", Some("gemini-2.5-pro")).await.unwrap();
    credentials.set_setting("active_account", Some("gemini:work")).await.unwrap();
    assert_eq!(credentials.remove(&acct("gemini", "work")).await.unwrap(), Revocation::NotApplicable);
    assert_eq!(credentials.setting("active_account").await.unwrap(), None, "no session starts with a removed account");
    assert_eq!(memory.names(), ["nixxa/_registry"], "its shard and secret are gone");
    credentials.add(acct("gemini", "work"), key("AIza-gemini-work-0002")).await.unwrap();
    assert_eq!(credentials.setting("model.gemini:work").await.unwrap(), None, "a new account starts clean");
}

/// Renews tokens for `test`, slowly, counting; fails when told to; records what it revokes.
struct Issuer {
    renewals: AtomicUsize,
    revocations: AtomicUsize,
    revoked: std::sync::Mutex<Vec<(String, TokenKind)>>,
    fail: Option<&'static str>,
}

impl Issuer {
    fn new(fail: Option<&'static str>) -> Arc<Self> {
        Arc::new(Self {
            renewals: AtomicUsize::new(0),
            revocations: AtomicUsize::new(0),
            revoked: std::sync::Mutex::new(Vec::new()),
            fail,
        })
    }
}

#[async_trait]
impl TokenIssuer for Issuer {
    fn provider(&self) -> ProviderId {
        ProviderId::new("test")
    }
    async fn renew(&self, refresh: &Secret) -> Result<Renewed, String> {
        let n = self.renewals.fetch_add(1, Ordering::SeqCst) + 1;
        tokio::time::sleep(Duration::from_millis(30)).await;
        if let Some(why) = self.fail {
            return Err(why.to_string());
        }
        assert_eq!(refresh.expose(), "ref-test-0001", "renewed with the stored refresh token");
        Ok(Renewed {
            token: Secret::new(format!("tok-renewed-{n}-abcd")),
            expires_at: Some(Timestamp(now_ms() + 3_600_000)),
            refresh: Some(Secret::new("ref-test-0001")),
        })
    }
    async fn revoke(&self, token: &Secret, kind: TokenKind) -> Result<(), String> {
        self.revocations.fetch_add(1, Ordering::SeqCst);
        self.revoked.lock().unwrap().push((token.expose().to_string(), kind));
        match self.fail {
            Some(why) => Err(why.to_string()),
            None => Ok(()),
        }
    }
}

fn expiring(seconds_left: i64) -> Credential {
    Credential::BearerToken {
        token: Secret::new("tok-old-0000-abcd"),
        expires_at: Some(Timestamp(now_ms().saturating_add_signed(seconds_left * 1000))),
        refresh: Some(Secret::new("ref-test-0001")),
    }
}

#[tokio::test]
async fn callers_needing_a_renewal_at_once_share_one() {
    let issuer = Issuer::new(None);
    let store: Arc<dyn SecretStore> = Arc::new(MemoryStore::default());
    let credentials =
        Arc::new(over(&store, KeychainConfig { issuers: vec![issuer.clone()], ..KeychainConfig::default() }));
    credentials.add(acct("test", "me"), expiring(30)).await.unwrap();
    let calls: Vec<_> = (0..6)
        .map(|_| {
            let credentials = credentials.clone();
            tokio::spawn(async move { credentials.get(&acct("test", "me")).await })
        })
        .collect();
    let mut tokens = Vec::new();
    for call in calls {
        match call.await.unwrap().unwrap() {
            Credential::BearerToken { token, refresh, .. } => {
                assert!(refresh.is_none());
                tokens.push(token.expose().to_string());
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(issuer.renewals.load(Ordering::SeqCst), 1, "one renewal for six callers");
    assert!(tokens.iter().all(|t| t == "tok-renewed-1-abcd"), "{tokens:?}");
    // Stored: a restart uses it without renewing.
    let relaunched = over(&store, KeychainConfig { issuers: vec![issuer.clone()], ..KeychainConfig::default() });
    let Credential::BearerToken { token, .. } = relaunched.get(&acct("test", "me")).await.unwrap() else { panic!() };
    assert_eq!(token.expose(), "tok-renewed-1-abcd");
    assert_eq!(issuer.renewals.load(Ordering::SeqCst), 1);
}

/// The scrubber hears a renewed token before it is handed out (D-114): text holding it can be
/// scrubbed from the first moment it is in use.
#[tokio::test]
async fn a_renewed_token_is_told_to_the_listener_before_it_is_handed_out() {
    let issuer = Issuer::new(None);
    let store: Arc<dyn SecretStore> = Arc::new(MemoryStore::default());
    let credentials = over(&store, KeychainConfig { issuers: vec![issuer.clone()], ..KeychainConfig::default() });
    credentials.add(acct("test", "me"), expiring(30)).await.unwrap();
    let heard = Arc::new(std::sync::Mutex::new(None));
    let slot = heard.clone();
    credentials.on_new_secrets(Arc::new(move |prints| *slot.lock().unwrap() = Some(prints)));
    let Credential::BearerToken { token, .. } = credentials.get(&acct("test", "me")).await.unwrap() else { panic!() };
    let prints = heard.lock().unwrap().take().expect("told");
    assert_eq!(prints.find(token.expose()).len(), 1, "the renewed token is known");
}

#[tokio::test]
async fn a_token_with_time_left_is_not_renewed() {
    let issuer = Issuer::new(None);
    let credentials =
        KeychainCredentials::in_memory(KeychainConfig { issuers: vec![issuer.clone()], ..KeychainConfig::default() });
    credentials.add(acct("test", "me"), expiring(600)).await.unwrap();
    credentials.get(&acct("test", "me")).await.unwrap();
    assert_eq!(issuer.renewals.load(Ordering::SeqCst), 0, "ten minutes left: used as it is");
}

#[tokio::test]
async fn a_failed_renewal_names_the_account_and_never_falls_back_to_another() {
    let issuer = Issuer::new(Some("the provider said invalid_grant"));
    let credentials =
        KeychainCredentials::in_memory(KeychainConfig { issuers: vec![issuer.clone()], ..KeychainConfig::default() });
    credentials.add(acct("test", "other"), key("sk-other-account-0000")).await.unwrap();
    credentials.add(acct("test", "me"), expiring(-10)).await.unwrap();
    let err = credentials.get(&acct("test", "me")).await.unwrap_err();
    let CredentialsError::RefreshFailed { account, why } = &err else { panic!("{err:?}") };
    assert_eq!(account, &acct("test", "me"));
    assert!(why.contains("invalid_grant"));
    let shown = err.to_string();
    assert!(shown.contains("test:me") && shown.contains("sign in again"), "{shown}");
    assert!(!shown.contains("ref-test") && !shown.contains("tok-old"), "{shown}");

    // No issuer for the provider, or no refresh token: also named, never another account.
    let bare = KeychainCredentials::in_memory(KeychainConfig::default());
    bare.add(acct("test", "me"), expiring(-10)).await.unwrap();
    assert!(matches!(bare.get(&acct("test", "me")).await, Err(CredentialsError::RefreshFailed { .. })));
    let dead = Credential::BearerToken {
        token: Secret::new("tok-dead-0000-abcd"),
        expires_at: Some(Timestamp(1)),
        refresh: None,
    };
    bare.add(acct("test", "dead"), dead).await.unwrap();
    assert_eq!(bare.get(&acct("test", "dead")).await.unwrap_err(), CredentialsError::Expired(acct("test", "dead")));
}

#[tokio::test]
async fn removing_a_signed_in_account_revokes_its_token_or_says_what_to_do() {
    let issuer = Issuer::new(None);
    let credentials =
        KeychainCredentials::in_memory(KeychainConfig { issuers: vec![issuer.clone()], ..KeychainConfig::default() });
    credentials.add(acct("test", "me"), expiring(600)).await.unwrap();
    assert_eq!(credentials.remove(&acct("test", "me")).await.unwrap(), Revocation::Revoked);
    assert_eq!(
        *issuer.revoked.lock().unwrap(),
        [("ref-test-0001".to_string(), TokenKind::Refresh), ("tok-old-0000-abcd".to_string(), TokenKind::Access)],
        "the long-lived refresh token is revoked, first; then the access token"
    );

    let failing = Issuer::new(Some("the provider is down"));
    let credentials =
        KeychainCredentials::in_memory(KeychainConfig { issuers: vec![failing.clone()], ..KeychainConfig::default() });
    credentials.add(acct("test", "me"), expiring(600)).await.unwrap();
    let Revocation::Failed { why } = credentials.remove(&acct("test", "me")).await.unwrap() else { panic!() };
    assert!(why.contains("the provider is down") && why.contains("revoke it"), "{why}");
    assert!(credentials.list(None).await.unwrap().is_empty(), "removed anyway");

    let openrouter =
        Credential::BearerToken { token: Secret::new("sk-or-v1-signed-0000"), expires_at: None, refresh: None };
    credentials.add(acct("openrouter", "default"), openrouter).await.unwrap();
    let Revocation::Unsupported { what_to_do } = credentials.remove(&acct("openrouter", "default")).await.unwrap()
    else {
        panic!()
    };
    assert!(what_to_do.contains("openrouter.ai/settings/keys"), "{what_to_do}");
}

#[tokio::test]
async fn without_a_keychain_the_encrypted_file_keeps_the_accounts_once_unlocked() {
    let dir = scratch("encrypted");
    let file = dir.join("accounts.enc");
    let broken = Arc::new(MemoryStore::default());
    broken.break_with("the OS keychain is not available (no Secret Service)");
    let store: Arc<dyn SecretStore> = broken.clone();
    let credentials = over(&store, KeychainConfig::default());
    let StorageStatus::NoKeychain(why) = credentials.storage_status().await else { panic!() };
    assert!(why.contains("no Secret Service"));
    assert!(
        credentials.add(acct("gemini", "work"), key("AIza-gemini-0001-wxyz")).await.is_err(),
        "nowhere to keep it yet"
    );

    credentials.use_encrypted_file(&file, Secret::new("a long passphrase"), true).await.unwrap();
    assert_eq!(credentials.storage_status().await, StorageStatus::Ready);
    assert_eq!(credentials.encrypted_file(), Some(file.clone()));
    credentials.add(acct("gemini", "work"), key("AIza-gemini-0001-wxyz")).await.unwrap();
    credentials.add(acct("gemini", "home"), key("AIza-gemini-0002-wxyz")).await.unwrap();
    let raw = std::fs::read(&file).unwrap();
    assert!(!raw.windows(5).any(|w| w == b"AIza-" || w == b"gemin"), "no key or name in plain text");

    // The next session: the keychain is still missing; the file opens with the passphrase only.
    let next = over(&store, KeychainConfig::default());
    let err = next.use_encrypted_file(&file, Secret::new("wrong"), false).await.unwrap_err();
    assert!(matches!(&err, CredentialsError::Invalid(m) if m.contains("passphrase is wrong")), "{err:?}");
    assert!(next.list(None).await.is_err(), "still nothing switched");
    let err = next.use_encrypted_file(&file, Secret::new("other"), true).await.unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");
    assert_eq!(std::fs::read(&file).unwrap(), raw, "never replaced");
    next.use_encrypted_file(&file, Secret::new("a long passphrase"), false).await.unwrap();
    assert_eq!(next.list(None).await.unwrap().len(), 2);
    assert_eq!(next.get(&acct("gemini", "home")).await.unwrap(), key("AIza-gemini-0002-wxyz"));
}

/// Renews by rotating the refresh token, as many providers do: each refresh token works once.
struct Rotating {
    used: std::sync::Mutex<Vec<String>>,
}

#[async_trait]
impl TokenIssuer for Rotating {
    fn provider(&self) -> ProviderId {
        ProviderId::new("test")
    }
    async fn renew(&self, refresh: &Secret) -> Result<Renewed, String> {
        let n = {
            let mut used = self.used.lock().unwrap();
            used.push(refresh.expose().to_string());
            used.len()
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        Ok(Renewed {
            token: Secret::new(format!("tok-rotated-{n}-abcd")),
            expires_at: Some(Timestamp(now_ms() + 3_600_000)),
            refresh: Some(Secret::new(format!("ref-rotated-{n}-abcd"))),
        })
    }
    async fn revoke(&self, _token: &Secret, _kind: TokenKind) -> Result<(), String> {
        Ok(())
    }
}

#[tokio::test]
async fn two_instances_needing_a_renewal_at_once_use_the_refresh_token_once() {
    let store: Arc<dyn SecretStore> = Arc::new(MemoryStore::default());
    let lock = scratch("renew-two").join("accounts.lock");
    let issuer = Arc::new(Rotating { used: std::sync::Mutex::new(Vec::new()) });
    let config = || KeychainConfig {
        lock_file: Some(lock.clone()),
        issuers: vec![issuer.clone() as Arc<dyn TokenIssuer>],
        ..KeychainConfig::default()
    };
    let (one, two) = (Arc::new(over(&store, config())), Arc::new(over(&store, config())));
    let first = Credential::BearerToken {
        token: Secret::new("tok-first-0000-abcd"),
        expires_at: Some(Timestamp(now_ms() + 5_000)),
        refresh: Some(Secret::new("ref-first-0001")),
    };
    one.add(acct("test", "me"), first).await.unwrap();
    let calls: Vec<_> = [one.clone(), two.clone(), one.clone(), two.clone()]
        .into_iter()
        .map(|credentials| tokio::spawn(async move { credentials.get(&acct("test", "me")).await }))
        .collect();
    let mut tokens = Vec::new();
    for call in calls {
        let Credential::BearerToken { token, .. } = call.await.unwrap().unwrap() else { panic!() };
        tokens.push(token.expose().to_string());
    }
    assert_eq!(*issuer.used.lock().unwrap(), ["ref-first-0001"], "one renewal across both instances");
    assert!(tokens.iter().all(|t| t == "tok-rotated-1-abcd"), "{tokens:?}");
    let next = over(&store, config());
    let Credential::BearerToken { token, .. } = next.get(&acct("test", "me")).await.unwrap() else { panic!() };
    assert_eq!(token.expose(), "tok-rotated-1-abcd", "the rotated tokens are what's stored");
}

#[tokio::test]
async fn a_locked_or_refused_keychain_is_not_offered_the_encrypted_file() {
    let memory = Arc::new(MemoryStore::default());
    memory.break_as("the OS keychain can't be accessed (the collection is locked)", Reach::Refused);
    let store: Arc<dyn SecretStore> = memory.clone();
    let StorageStatus::Locked(why) = over(&store, KeychainConfig::default()).storage_status().await else { panic!() };
    assert!(why.contains("locked"), "{why}");
    memory.break_as("the OS keychain failed (no secret service provider or dbus session found)", Reach::Missing);
    assert!(matches!(over(&store, KeychainConfig::default()).storage_status().await, StorageStatus::NoKeychain(_)));
}

#[tokio::test]
async fn the_encrypted_files_accounts_move_into_a_keychain_that_came_back() {
    let dir = scratch("import");
    let file = dir.join("accounts.enc");
    // A day without a keychain: two accounts in the file.
    let missing = Arc::new(MemoryStore::default());
    missing.break_with("no Secret Service");
    let missing: Arc<dyn SecretStore> = missing;
    let then = over(&missing, KeychainConfig::default());
    then.use_encrypted_file(&file, Secret::new("a long passphrase"), true).await.unwrap();
    then.add(acct("gemini", "work"), key("AIza-from-file-0001")).await.unwrap();
    then.add(acct("gemini", "home"), key("AIza-from-file-0002")).await.unwrap();
    then.set_setting("model.gemini:work", Some("gemini-2.5-pro")).await.unwrap();
    then.set_setting("active_account", Some("gemini:work")).await.unwrap();

    // The keychain is back, and already holds `gemini:home`.
    let memory = Arc::new(MemoryStore::default());
    let keychain: Arc<dyn SecretStore> = memory.clone();
    let now = over(&keychain, KeychainConfig::default());
    now.add(acct("gemini", "home"), key("AIza-in-keychain-0003")).await.unwrap();
    let raw = std::fs::read(&file).unwrap();
    let err = now.import_encrypted_file(&file, Secret::new("wrong")).await.unwrap_err();
    assert!(err.to_string().contains("passphrase is wrong"), "{err}");
    assert_eq!(std::fs::read(&file).unwrap(), raw, "a failed import leaves the file");
    assert_eq!(now.list(None).await.unwrap().len(), 1, "and changes nothing");

    let report = now.import_encrypted_file(&file, Secret::new("a long passphrase")).await.unwrap();
    assert_eq!(report, Imported { moved: vec![acct("gemini", "work")], kept: vec![acct("gemini", "home")] });
    assert!(!file.exists(), "moved, so the file goes");
    assert_eq!(now.get(&acct("gemini", "work")).await.unwrap(), key("AIza-from-file-0001"));
    assert_eq!(now.get(&acct("gemini", "home")).await.unwrap(), key("AIza-in-keychain-0003"), "the keychain's is kept");
    assert_eq!(now.setting("model.gemini:work").await.unwrap().as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(now.setting("active_account").await.unwrap().as_deref(), Some("gemini:work"));
    let defaults = now.list(None).await.unwrap().into_iter().filter(|a| a.is_default).count();
    assert_eq!(defaults, 1, "still one default for the provider");
}

#[test]
fn a_write_the_keychain_doesnt_keep_is_tried_again_and_never_lost_silently() {
    use std::cell::{Cell, RefCell};

    use crate::keychain::store::{StoreError, write_verified};
    // Every third write stores nothing, as gnome-keyring did (D-113).
    let stored = RefCell::new(String::new());
    let writes = Cell::new(0);
    let write = || {
        writes.set(writes.get() + 1);
        *stored.borrow_mut() = if writes.get() % 3 == 1 { String::new() } else { "value".into() };
        Ok(())
    };
    assert_eq!(write_verified(write, || Ok(Some(stored.borrow().clone())), "value"), Ok(()));
    assert_eq!(*stored.borrow(), "value");
    assert_eq!(writes.get(), 2, "the lost write was done again");

    // A keychain that never keeps it: an error, after a few tries.
    let tries = Cell::new(0);
    let never = write_verified(
        || {
            tries.set(tries.get() + 1);
            Ok(())
        },
        || Ok(Some(String::new())),
        "value",
    );
    assert!(matches!(&never, Err(StoreError(why, _)) if why.contains("didn't keep")), "{never:?}");
    assert_eq!(tries.get(), 8);
}

/// Against the real keychain, by hand: many writes in a row, each one kept (D-113).
#[test]
#[ignore = "touches the real OS keychain; run by hand"]
fn the_real_keychain_keeps_every_write() {
    use crate::keychain::store::{OsKeychain, SecretStore};
    let (store, name) = (OsKeychain, "nixxa-test/write-check");
    let mut lost = 0;
    for i in 0..40 {
        let value = format!(r#"{{"n":{i},"a":"{{\"b\":1}}"}}"#);
        store.set(name, &value).unwrap();
        if store.get(name).unwrap().as_deref() != Some(value.as_str()) {
            lost += 1;
        }
    }
    store.delete(name).unwrap();
    assert_eq!(lost, 0, "of 40 writes");
}
