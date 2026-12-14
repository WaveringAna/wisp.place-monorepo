//! Native OS credentials. App passwords never fall back to plaintext SQLite.
use std::{
    collections::{BTreeMap, HashMap},
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    sync::{Arc, LazyLock, Mutex},
};

pub const KEYCHAIN_SERVICE: &str = "wispctl";
const PROBE_ACCOUNT: &str = "__wispctl_probe__";
/// The one item macOS keeps every app password and session in. The keychain there asks about
/// each item on its own, and again for every new build of wispctl, whose ad-hoc signature makes
/// it a program the keychain has not seen. With one item a new build asks once, not once per
/// secret.
const VAULT_ACCOUNT: &str = "vault";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeychainProbeResult {
    pub available: bool,
    pub detail: Option<String>,
    pub module_available: bool,
}

trait SecretEntry {
    fn read(&self) -> Result<Option<String>, String>;
    fn write(&self, value: &str) -> Result<(), String>;
    fn remove(&self) -> Result<(), String>;
}

impl SecretEntry for keyring::Entry {
    fn read(&self) -> Result<Option<String>, String> {
        match self.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }
    fn write(&self, value: &str) -> Result<(), String> {
        self.set_password(value).map_err(|e| e.to_string())
    }
    fn remove(&self) -> Result<(), String> {
        self.delete_credential().map_err(|e| e.to_string())
    }
}

type Secrets = BTreeMap<String, String>;

/// Keeps two wispctl processes from rewriting the vault over each other.
trait VaultLock: Send + Sync {
    /// How many times the vault has been rewritten, or None when that cannot be told.
    fn generation(&self) -> Option<u64>;
    /// Holds the lock until the returned value is dropped.
    fn hold(&self) -> Box<dyn HeldVault>;
}

trait HeldVault {
    fn generation(&mut self) -> Option<u64>;
    /// Records one more rewrite and returns the new count.
    fn advance(&mut self) -> Option<u64>;
}

/// A lock file beside the account database, holding the vault's rewrite count.
struct FileVaultLock;

impl FileVaultLock {
    fn open() -> Option<File> {
        let path = super::store::default_db_path()
            .ok()?
            .with_file_name("keychain.lock");
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .ok()
    }
}

fn rewrites(file: &mut File) -> Option<u64> {
    let mut text = String::new();
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_to_string(&mut text).ok()?;
    Some(text.trim().parse().unwrap_or(0))
}

impl VaultLock for FileVaultLock {
    fn generation(&self) -> Option<u64> {
        let mut file = Self::open()?;
        file.lock_shared().ok()?;
        rewrites(&mut file)
    }
    fn hold(&self) -> Box<dyn HeldVault> {
        Box::new(HeldFile(Self::open().filter(|file| file.lock().is_ok())))
    }
}

/// The lock file while locked, or nothing when it could not be: the vault is then read again
/// before every rewrite.
struct HeldFile(Option<File>);

impl HeldVault for HeldFile {
    fn generation(&mut self) -> Option<u64> {
        rewrites(self.0.as_mut()?)
    }
    fn advance(&mut self) -> Option<u64> {
        let file = self.0.as_mut()?;
        let next = rewrites(file)? + 1;
        file.set_len(0).ok()?;
        file.seek(SeekFrom::Start(0)).ok()?;
        file.write_all(next.to_string().as_bytes()).ok()?;
        Some(next)
    }
}

enum Vault {
    Unread,
    Loaded {
        secrets: Secrets,
        /// The rewrite count these secrets were read at.
        generation: Option<u64>,
        /// Cleared when the keychain refuses a write, so it is not asked again in this run.
        writable: bool,
    },
    /// The keychain refused the read. It is not asked again in this run.
    Refused,
}

struct Keychain<E> {
    entries: HashMap<String, E>,
    secrets: HashMap<String, Option<String>>,
    probe: Option<KeychainProbeResult>,
    /// Set where every secret shares the vault item.
    vault_lock: Option<Arc<dyn VaultLock>>,
    vault: Vault,
}

impl<E: SecretEntry> Keychain<E> {
    /// One keychain item per secret.
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            secrets: HashMap::new(),
            probe: None,
            vault_lock: None,
            vault: Vault::Unread,
        }
    }

    /// Every app password and session in the one vault item.
    fn with_vault(lock: Arc<dyn VaultLock>) -> Self {
        Self {
            vault_lock: Some(lock),
            ..Self::new()
        }
    }

    /// A wispctl 1.x session (`<did>`) is only ever checked for and removed, so it stays an item
    /// of its own.
    fn in_vault(&self, account: &str) -> bool {
        self.vault_lock.is_some()
            && (account.starts_with("oauth-v2:") || account.starts_with("app-password:"))
    }

    fn entry(
        &mut self,
        account: &str,
        create: &impl Fn(&str) -> Result<E, String>,
    ) -> Result<&E, String> {
        if !self.entries.contains_key(account) {
            self.entries.insert(account.to_owned(), create(account)?);
        }
        Ok(&self.entries[account])
    }

    fn read(
        &mut self,
        account: &str,
        create: impl Fn(&str) -> Result<E, String>,
    ) -> Option<String> {
        if let Some(value) = self.secrets.get(account) {
            return value.clone();
        }
        let value = if self.in_vault(account) {
            self.read_from_vault(account, &create)
        } else {
            self.entry(account, &create).ok()?.read().ok().flatten()
        };
        self.secrets.insert(account.to_owned(), value.clone());
        value
    }

    /// A secret an earlier wispctl kept in an item of its own moves into the vault when it is
    /// first read.
    fn read_from_vault(
        &mut self,
        account: &str,
        create: &impl Fn(&str) -> Result<E, String>,
    ) -> Option<String> {
        if let Some(value) = self.load_vault(create)?.get(account) {
            return Some(value.clone());
        }
        let own = self.entry(account, create).ok()?.read().ok().flatten()?;
        if self.rewrite_vault(account, Some(&own), create) {
            let _ = self.entries[account].remove();
        }
        Some(own)
    }

    /// The vault's secrets, read from the keychain once per run.
    fn load_vault(&mut self, create: &impl Fn(&str) -> Result<E, String>) -> Option<&Secrets> {
        if matches!(self.vault, Vault::Unread) {
            // The count is taken first: a rewrite that lands in between is then read again
            // before this run rewrites, never missed.
            let generation = self.vault_lock.as_ref()?.generation();
            self.vault = match self.read_vault_item(create) {
                Ok(secrets) => Vault::Loaded {
                    secrets,
                    generation,
                    writable: true,
                },
                Err(_) => Vault::Refused,
            };
        }
        match &self.vault {
            Vault::Loaded { secrets, .. } => Some(secrets),
            _ => None,
        }
    }

    fn read_vault_item(
        &mut self,
        create: &impl Fn(&str) -> Result<E, String>,
    ) -> Result<Secrets, String> {
        let stored = self.entry(VAULT_ACCOUNT, create)?.read()?;
        // A vault that does not parse is replaced by the next write instead of locking every
        // account out.
        Ok(stored
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default())
    }

    /// Sets or clears one secret in the vault. Another wispctl may have rewritten the vault since
    /// this one read it, so the change is applied to what is stored now, under the lock.
    fn rewrite_vault(
        &mut self,
        account: &str,
        value: Option<&str>,
        create: &impl Fn(&str) -> Result<E, String>,
    ) -> bool {
        let Some(lock) = self.vault_lock.clone() else {
            return false;
        };
        self.load_vault(create);
        let Vault::Loaded {
            secrets,
            generation,
            writable: true,
        } = &self.vault
        else {
            return false;
        };
        let (known, read_at) = (secrets.clone(), *generation);
        let mut held = lock.hold();
        let current = held.generation();
        let mut secrets = if current.is_some() && current == read_at {
            known
        } else {
            match self.read_vault_item(create) {
                Ok(stored) => stored,
                Err(_) => return false,
            }
        };
        let changed = match value {
            Some(value) => {
                secrets
                    .insert(account.to_owned(), value.to_owned())
                    .as_deref()
                    != Some(value)
            }
            None => secrets.remove(account).is_some(),
        };
        if !changed {
            self.vault = Vault::Loaded {
                secrets,
                generation: current,
                writable: true,
            };
            return true;
        }
        let written = serde_json::to_string(&secrets)
            .map_err(|error| error.to_string())
            .and_then(|json| self.entry(VAULT_ACCOUNT, create)?.write(&json))
            .is_ok();
        if written {
            self.vault = Vault::Loaded {
                secrets,
                generation: held.advance(),
                writable: true,
            };
        } else if let Vault::Loaded { writable, .. } = &mut self.vault {
            *writable = false;
        }
        written
    }

    fn write(
        &mut self,
        account: &str,
        value: &str,
        create: impl Fn(&str) -> Result<E, String>,
    ) -> bool {
        let written = if self.in_vault(account) {
            self.rewrite_vault(account, Some(value), &create)
        } else {
            self.entry(account, &create)
                .and_then(|entry| entry.write(value))
                .is_ok()
        };
        if written {
            self.secrets
                .insert(account.to_owned(), Some(value.to_owned()));
        }
        written
    }

    fn remove(&mut self, account: &str, create: impl Fn(&str) -> Result<E, String>) {
        if self.in_vault(account)
            && self
                .load_vault(&create)
                .is_some_and(|secrets| secrets.contains_key(account))
        {
            self.rewrite_vault(account, None, &create);
        }
        // Also the item of its own, which is all there is outside the vault.
        if let Ok(entry) = self.entry(account, &create) {
            let _ = entry.remove();
        }
        self.secrets.insert(account.to_owned(), None);
    }

    fn probe(
        &mut self,
        module_available: bool,
        create: impl Fn(&str) -> Result<E, String>,
    ) -> KeychainProbeResult {
        if let Some(result) = &self.probe {
            return result.clone();
        }
        let result = if module_available {
            // A missing sentinel is success; never write a probe credential.
            match self
                .entry(PROBE_ACCOUNT, &create)
                .and_then(SecretEntry::read)
            {
                Ok(_) => KeychainProbeResult {
                    available: true,
                    module_available,
                    detail: None,
                },
                Err(detail) => KeychainProbeResult {
                    available: false,
                    module_available,
                    detail: Some(detail),
                },
            }
        } else {
            KeychainProbeResult {
                available: false,
                module_available,
                detail: None,
            }
        };
        self.probe = Some(result.clone());
        result
    }
}

static KEYCHAIN: LazyLock<Mutex<Keychain<keyring::Entry>>> = LazyLock::new(|| {
    Mutex::new(if cfg!(target_os = "macos") {
        Keychain::with_vault(Arc::new(FileVaultLock))
    } else {
        Keychain::new()
    })
});

fn create_entry(account: &str) -> Result<keyring::Entry, String> {
    keyring::Entry::new(KEYCHAIN_SERVICE, account).map_err(|e| {
        keyring::Entry::store_status()
            .as_ref()
            .err()
            .unwrap_or(&e)
            .to_string()
    })
}

fn with_keychain<T>(operation: impl FnOnce(&mut Keychain<keyring::Entry>) -> T) -> T {
    let mut cache = KEYCHAIN.lock().unwrap_or_else(|e| e.into_inner());
    operation(&mut cache)
}

fn keychain_disabled() -> bool {
    std::env::var_os("WISPCTL_NO_KEYCHAIN").is_some_and(|value| value == "1")
}

pub fn read_secret(account: &str) -> Option<String> {
    if keychain_disabled() {
        return None;
    }
    with_keychain(|cache| cache.read(account, create_entry))
}

pub fn write_secret(account: &str, value: &str) -> bool {
    if keychain_disabled() {
        return false;
    }
    with_keychain(|cache| cache.write(account, value, create_entry))
}

pub fn remove_secret(account: &str) {
    if keychain_disabled() {
        return;
    }
    with_keychain(|cache| cache.remove(account, create_entry));
}

pub fn probe_keychain() -> KeychainProbeResult {
    if keychain_disabled() {
        return KeychainProbeResult {
            available: false,
            module_available: false,
            detail: None,
        };
    }
    let supported = cfg!(all(
        any(unix, windows),
        not(any(target_os = "ios", target_os = "android"))
    ));
    with_keychain(|cache| cache.probe(supported, create_entry))
}

pub fn get_stored_app_password(did: &str) -> Option<String> {
    read_secret(&format!("app-password:{did}"))
}
pub fn set_stored_app_password(did: &str, password: &str) -> bool {
    write_secret(&format!("app-password:{did}"), password)
}
pub fn delete_stored_app_password(did: &str) {
    remove_secret(&format!("app-password:{did}"));
}

/// Legacy TS sessions are only removed, never restored as jacquard sessions.
pub fn delete_stored_oauth_session(did: &str) {
    remove_secret(did);
}

pub fn describe_unavailable_keychain(result: &KeychainProbeResult) -> String {
    describe_for_platform(result, std::env::consts::OS)
}

fn describe_for_platform(result: &KeychainProbeResult, platform: &str) -> String {
    let detail = result.detail.as_deref();
    let lower = detail.unwrap_or_default().to_lowercase();
    match platform {
        "macos" if !result.module_available => {
            "macOS Keychain support is unavailable in this build.".into()
        }
        "macos" if lower.contains("authorization") => {
            "macOS Keychain access could not be authorized.".into()
        }
        "macos" => detail.map_or_else(
            || "macOS Keychain access is unavailable.".into(),
            |d| format!("macOS Keychain access failed: {d}"),
        ),
        "linux" if !result.module_available => {
            "System keychain support is unavailable in this build.".into()
        }
        "linux" if lower.contains("secret service") => {
            "System keychain is unavailable (no Secret Service daemon or equivalent).".into()
        }
        "linux" => detail.map_or_else(
            || "System keychain is unavailable.".into(),
            |d| format!("System keychain access failed: {d}"),
        ),
        "windows" if !result.module_available => {
            "Windows Credential Manager support is unavailable in this build.".into()
        }
        "windows" => detail.map_or_else(
            || "Windows Credential Manager is unavailable.".into(),
            |d| format!("Windows Credential Manager access failed: {d}"),
        ),
        _ if !result.module_available => {
            "Secure OS credential storage is unavailable in this build.".into()
        }
        _ => detail.map_or_else(
            || "Secure OS credential storage is unavailable.".into(),
            |d| format!("Secure OS credential storage failed: {d}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        sync::atomic::{AtomicU64, Ordering},
    };

    #[derive(Default)]
    struct Calls {
        reads: Cell<usize>,
        writes: Cell<usize>,
        removes: Cell<usize>,
        value: RefCell<Option<String>>,
        fail: Cell<bool>,
    }
    struct Fake(Rc<Calls>);
    impl SecretEntry for Fake {
        fn read(&self) -> Result<Option<String>, String> {
            self.0.reads.set(self.0.reads.get() + 1);
            if self.0.fail.get() {
                Err("Secret Service unavailable".into())
            } else {
                Ok(self.0.value.borrow().clone())
            }
        }
        fn write(&self, value: &str) -> Result<(), String> {
            self.0.writes.set(self.0.writes.get() + 1);
            if self.0.fail.get() {
                return Err("denied".into());
            }
            *self.0.value.borrow_mut() = Some(value.into());
            Ok(())
        }
        fn remove(&self) -> Result<(), String> {
            self.0.removes.set(self.0.removes.get() + 1);
            if self.0.fail.get() {
                return Err("denied".into());
            }
            *self.0.value.borrow_mut() = None;
            Ok(())
        }
    }

    #[test]
    fn probe_is_read_only_and_cached() {
        let calls = Rc::new(Calls::default());
        let mut cache = Keychain::new();
        assert!(cache.probe(true, |_| Ok(Fake(calls.clone()))).available);
        assert!(
            cache
                .probe(true, |_| panic!("cached probe should not create an entry"))
                .available
        );
        assert_eq!(calls.reads.get(), 1);
        assert_eq!(calls.writes.get(), 0);
        assert_eq!(calls.removes.get(), 0);
    }

    #[test]
    fn caches_entries_and_both_missing_and_present_secrets() {
        let calls = Rc::new(Calls::default());
        let mut cache = Keychain::new();
        assert_eq!(cache.read("did", |_| Ok(Fake(calls.clone()))), None);
        assert_eq!(cache.read("did", |_| panic!("already cached")), None);
        assert!(cache.write("did", "token", |_| panic!("reuse entry")));
        assert_eq!(
            cache.read("did", |_| panic!("already cached")),
            Some("token".into())
        );
        cache.remove("did", |_| panic!("reuse entry"));
        assert_eq!(cache.read("did", |_| panic!("already cached")), None);
        assert_eq!(calls.reads.get(), 1);
        assert_eq!(calls.writes.get(), 1);
        assert_eq!(calls.removes.get(), 1);
    }

    #[test]
    fn caches_errors_without_plaintext_fallback() {
        let calls = Rc::new(Calls::default());
        calls.fail.set(true);
        let mut cache = Keychain::new();
        assert!(!cache.probe(true, |_| Ok(Fake(calls.clone()))).available);
        assert!(!cache.write("app-password:did", "secret", |_| Ok(Fake(calls.clone()))));
        assert_eq!(
            cache.read("app-password:did", |_| panic!("reuse entry")),
            None
        );
        assert_eq!(
            cache.read("app-password:did", |_| panic!("cached read")),
            None
        );
        assert_eq!(calls.reads.get(), 2);
        assert!(cache.secrets.values().all(Option::is_none));
    }

    #[test]
    fn write_failure_preserves_cache_and_delete_failure_invalidates_it() {
        let calls = Rc::new(Calls::default());
        let mut cache = Keychain::new();
        assert!(cache.write("did", "original", |_| Ok(Fake(calls.clone()))));
        calls.fail.set(true);
        assert!(!cache.write("did", "replacement", |_| panic!("reuse entry")));
        assert_eq!(
            cache.read("did", |_| panic!("cached")),
            Some("original".into())
        );
        cache.remove("did", |_| panic!("reuse entry"));
        assert_eq!(cache.read("did", |_| panic!("cached")), None);
        assert_eq!(calls.value.borrow().as_deref(), Some("original"));
    }

    #[test]
    fn missing_backend_probe_and_initialization_failure_are_cached() {
        let mut cache: Keychain<Fake> = Keychain::new();
        assert!(
            !cache
                .probe(false, |_| panic!("unsupported backend"))
                .module_available
        );
        assert!(!cache.probe(true, |_| panic!("cached probe")).available);
        let mut cache: Keychain<Fake> = Keychain::new();
        let result = cache.probe(true, |_| Err("initialization failed".into()));
        assert!(result.module_available);
        assert!(!result.available);
        assert_eq!(result.detail.as_deref(), Some("initialization failed"));
        assert_eq!(cache.probe(true, |_| panic!("cached failure")), result);
    }

    #[derive(Default)]
    struct Items(RefCell<HashMap<String, Rc<Calls>>>);
    impl Items {
        fn item(&self, account: &str) -> Rc<Calls> {
            self.0
                .borrow_mut()
                .entry(account.to_owned())
                .or_default()
                .clone()
        }
        fn open(&self) -> impl Fn(&str) -> Result<Fake, String> + '_ {
            |account| Ok(Fake(self.item(account)))
        }
        fn put(&self, account: &str, value: &str) {
            *self.item(account).value.borrow_mut() = Some(value.into());
        }
        fn vault(&self) -> Secrets {
            let stored = self.item(VAULT_ACCOUNT).value.borrow().clone();
            stored.map_or_else(Secrets::new, |json| serde_json::from_str(&json).unwrap())
        }
    }

    #[derive(Clone, Default)]
    struct Rewrites(Arc<AtomicU64>);
    impl VaultLock for Rewrites {
        fn generation(&self) -> Option<u64> {
            Some(self.0.load(Ordering::Relaxed))
        }
        fn hold(&self) -> Box<dyn HeldVault> {
            Box::new(self.clone())
        }
    }
    impl HeldVault for Rewrites {
        fn generation(&mut self) -> Option<u64> {
            Some(self.0.load(Ordering::Relaxed))
        }
        fn advance(&mut self) -> Option<u64> {
            Some(self.0.fetch_add(1, Ordering::Relaxed) + 1)
        }
    }

    fn vaulted() -> (Keychain<Fake>, Items, Rewrites) {
        let rewrites = Rewrites::default();
        (
            Keychain::with_vault(Arc::new(rewrites.clone())),
            Items::default(),
            rewrites,
        )
    }

    #[test]
    fn the_vault_is_read_once_however_many_secrets_are_asked_for() {
        let (mut cache, items, _) = vaulted();
        items.put(
            VAULT_ACCOUNT,
            r#"{"app-password:did:a":"pw","oauth-v2:session":"tokens"}"#,
        );
        assert_eq!(
            cache.read("app-password:did:a", items.open()),
            Some("pw".into())
        );
        assert_eq!(
            cache.read("oauth-v2:session", items.open()),
            Some("tokens".into())
        );
        assert_eq!(cache.read("oauth-v2:unknown", items.open()), None);
        assert_eq!(items.item(VAULT_ACCOUNT).reads.get(), 1);
        assert_eq!(items.item("app-password:did:a").reads.get(), 0);
    }

    #[test]
    fn a_secret_in_an_item_of_its_own_moves_into_the_vault() {
        let (mut cache, items, _) = vaulted();
        items.put("app-password:did:a", "pw");
        assert_eq!(
            cache.read("app-password:did:a", items.open()),
            Some("pw".into())
        );
        assert_eq!(items.vault().get("app-password:did:a").unwrap(), "pw");
        assert_eq!(*items.item("app-password:did:a").value.borrow(), None);
    }

    #[test]
    fn a_wispctl_1_session_stays_an_item_of_its_own() {
        let (mut cache, items, _) = vaulted();
        items.put("did:plc:a", "old session");
        assert_eq!(
            cache.read("did:plc:a", items.open()),
            Some("old session".into())
        );
        assert_eq!(items.item(VAULT_ACCOUNT).reads.get(), 0);
        assert_eq!(items.item(VAULT_ACCOUNT).writes.get(), 0);
    }

    #[test]
    fn a_refused_vault_is_asked_once() {
        let (mut cache, items, _) = vaulted();
        items.item(VAULT_ACCOUNT).fail.set(true);
        assert_eq!(cache.read("oauth-v2:one", items.open()), None);
        assert_eq!(cache.read("oauth-v2:two", items.open()), None);
        assert!(!cache.write("oauth-v2:one", "tokens", items.open()));
        cache.remove("oauth-v2:two", items.open());
        assert_eq!(items.item(VAULT_ACCOUNT).reads.get(), 1);
        assert_eq!(items.item(VAULT_ACCOUNT).writes.get(), 0);
    }

    #[test]
    fn a_refused_write_is_not_tried_again() {
        let (mut cache, items, _) = vaulted();
        assert_eq!(cache.read("oauth-v2:one", items.open()), None);
        items.item(VAULT_ACCOUNT).fail.set(true);
        assert!(!cache.write("oauth-v2:one", "tokens", items.open()));
        assert!(!cache.write("oauth-v2:one", "tokens", items.open()));
        assert_eq!(items.item(VAULT_ACCOUNT).writes.get(), 1);
    }

    #[test]
    fn an_unchanged_vault_is_rewritten_without_reading_it_again() {
        let (mut cache, items, rewrites) = vaulted();
        assert_eq!(cache.read("oauth-v2:one", items.open()), None);
        assert!(cache.write("oauth-v2:one", "tokens", items.open()));
        assert!(cache.write("oauth-v2:one", "newer tokens", items.open()));
        assert!(cache.write("oauth-v2:one", "newer tokens", items.open()));
        assert_eq!(items.item(VAULT_ACCOUNT).reads.get(), 1);
        assert_eq!(items.item(VAULT_ACCOUNT).writes.get(), 2);
        assert_eq!(rewrites.generation(), Some(2));
        assert_eq!(items.vault().get("oauth-v2:one").unwrap(), "newer tokens");
    }

    #[test]
    fn a_rewrite_keeps_what_another_wispctl_stored_meanwhile() {
        let (mut cache, items, mut rewrites) = vaulted();
        assert_eq!(cache.read("oauth-v2:mine", items.open()), None);
        items.put(VAULT_ACCOUNT, r#"{"oauth-v2:theirs":"their tokens"}"#);
        rewrites.advance();
        assert!(cache.write("oauth-v2:mine", "my tokens", items.open()));
        let stored = items.vault();
        assert_eq!(stored.get("oauth-v2:theirs").unwrap(), "their tokens");
        assert_eq!(stored.get("oauth-v2:mine").unwrap(), "my tokens");
        assert_eq!(items.item(VAULT_ACCOUNT).reads.get(), 2);
    }

    #[test]
    fn removing_clears_the_vault_and_an_item_of_its_own() {
        let (mut cache, items, _) = vaulted();
        items.put(
            VAULT_ACCOUNT,
            r#"{"app-password:did:a":"pw","oauth-v2:kept":"tokens"}"#,
        );
        items.put("app-password:did:a", "older pw");
        cache.remove("app-password:did:a", items.open());
        assert_eq!(cache.read("app-password:did:a", items.open()), None);
        assert_eq!(items.vault().keys().collect::<Vec<_>>(), ["oauth-v2:kept"]);
        assert_eq!(*items.item("app-password:did:a").value.borrow(), None);
    }

    #[test]
    fn platform_error_wording() {
        let unavailable = KeychainProbeResult {
            available: false,
            module_available: false,
            detail: None,
        };
        assert_eq!(
            describe_for_platform(&unavailable, "macos"),
            "macOS Keychain support is unavailable in this build."
        );
        let failed = KeychainProbeResult {
            available: false,
            module_available: true,
            detail: Some("Authorization refused".into()),
        };
        assert_eq!(
            describe_for_platform(&failed, "macos"),
            "macOS Keychain access could not be authorized."
        );
        let failed = KeychainProbeResult {
            detail: Some("No Secret Service".into()),
            ..failed
        };
        assert_eq!(
            describe_for_platform(&failed, "linux"),
            "System keychain is unavailable (no Secret Service daemon or equivalent)."
        );
    }
}
