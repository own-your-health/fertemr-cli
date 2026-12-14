//! Where a profile's portal session is kept: the one seam that knows.
//!
//! A [`Session`] is the portal's two ids (`duuid`, the device id fertemr
//! made for the profile, and `suuid`, the session the sign-in answered), the
//! API base they belong to, the portal user and patient ids the sign-in
//! answered, and when it was made. It is one JSON entry per profile; the
//! portal password is never kept.
//!
//! The entries are the vault's (`pk_cli_auth::vault`, cli-common DESIGN.md
//! §2.5): `<storage name>/<org>/<patient>` ([`Key`]), each in its own
//! encrypted owner-only file under `~/.config/fertemr/vault/`, all under one
//! key, the keychain item `vault-key` in `piekstra.fertemr`. A run with
//! nothing stored reads no keychain item at all. Every write and removal goes
//! through [`SessionStore::lock`].
//!
//! [`KEYCHAIN_SERVICE_ENV`] names another keychain service for the key, for
//! the tests and the smoke run, and moves the vault under
//! `$XDG_CONFIG_HOME/fertemr/vault`, which must then be set: a test's vault
//! is never the owner's. While it is set ([`hermetic`]) nothing touches the
//! real browser profiles either.

use std::path::PathBuf;

use pk_cli_auth::profile::{remove_vault_leftover, vault_leftovers};
use pk_cli_auth::refresh_lock::RefreshLock;
use pk_cli_auth::vault::{self, Vault, KEY_UNUSABLE};
use pk_cli_config::profile::leftovers::{Leftover, Leftovers, LeftoversArgs};
use pk_cli_config::profile::{ProfileName, StorageName, StoredProfile};
use pk_cli_core::{CliError, Reason};
use pk_cli_secrets::{CredentialStore, Secret};
use serde::{Deserialize, Serialize};

use crate::cli::BIN;
use crate::portal::Device;

/// Names the keychain service holding the vault's key instead of
/// `piekstra.fertemr`, and moves the vault under `$XDG_CONFIG_HOME`. For the
/// tests and the smoke run only.
pub const KEYCHAIN_SERVICE_ENV: &str = "FERTEMR_KEYCHAIN_SERVICE";

/// The stored session. `suuid` is the secret; the rest is what `auth
/// status` reports and what a read sends beside it.
pub struct Session {
    /// The portal's web address (`https://portal-<clinic>.fertemr.com`).
    pub portal: String,
    /// The API base the sign-in went to, from the portal's config.json.
    pub api_base: String,
    pub device_id: String,
    pub session_id: Secret,
    /// The portal's ids for the signed-in user and their patient record.
    pub user_id: Option<i64>,
    pub patient_id: Option<i64>,
    /// The name the portal shows, for the stream's Patient.
    pub full_name: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    /// RFC 3339, UTC.
    pub signed_in_at: String,
}

/// A session's vault entry: `<storage name>/<org>/<patient>`, the
/// organization being the portal's short name and the patient the user's
/// label. Both are in the profile's settings, so the entry is found without
/// listing the vault, which would need its key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub profile: StoredProfile,
    pub org: String,
    pub patient: String,
}

impl Key {
    /// What follows the storage name.
    fn entry(&self) -> String {
        format!("{}/{}", self.org, self.patient)
    }
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.profile.storage().entry(&self.entry()))
    }
}

#[derive(Serialize, Deserialize)]
struct Entry {
    portal: String,
    api_base: String,
    device_id: String,
    session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    patient_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    full_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_name: Option<String>,
    signed_in_at: String,
}

impl Session {
    /// What a read sends.
    pub fn device(&self) -> Device {
        Device {
            duuid: self.device_id.clone(),
            suuid: Secret::new(self.session_id.expose()),
        }
    }

    fn entry(&self) -> Entry {
        Entry {
            portal: self.portal.clone(),
            api_base: self.api_base.clone(),
            device_id: self.device_id.clone(),
            session_id: self.session_id.expose().to_string(),
            user_id: self.user_id,
            patient_id: self.patient_id,
            full_name: self.full_name.clone(),
            first_name: self.first_name.clone(),
            last_name: self.last_name.clone(),
            signed_in_at: self.signed_in_at.clone(),
        }
    }

    /// The session an entry holds; `None` for one with an empty id.
    fn from_entry(e: Entry) -> Option<Session> {
        (!e.session_id.is_empty() && !e.device_id.is_empty() && !e.api_base.is_empty()).then(|| Session {
            portal: e.portal,
            api_base: e.api_base,
            device_id: e.device_id,
            session_id: Secret::new(e.session_id),
            user_id: e.user_id,
            patient_id: e.patient_id,
            full_name: e.full_name,
            first_name: e.first_name,
            last_name: e.last_name,
            signed_in_at: e.signed_in_at,
        })
    }
}

/// What the vault has under a [`Key`].
pub enum Held {
    Nothing,
    Session(Box<Session>),
    /// An entry that can never be read: the vault's key is lost or no key
    /// ([`KEY_UNUSABLE`]), or the entry itself is damaged. It can only be
    /// removed.
    Lost(CliError),
}

/// The sessions, one per profile.
pub struct SessionStore {
    vault: Vault,
    /// Held around every write and removal of a session.
    pub lock: RefreshLock,
}

impl SessionStore {
    /// The store every command uses: the vault of `piekstra.fertemr`, or with
    /// [`KEYCHAIN_SERVICE_ENV`] a test's ([`hermetic`]).
    pub fn open() -> Result<SessionStore, CliError> {
        let vault = match service_override(service_env().as_deref()) {
            None => Vault::for_binary(BIN)?,
            Some(service) => Vault::new(CredentialStore::new(service), test_vault_dir()?),
        };
        let lock = match hermetic() {
            false => RefreshLock::for_binary(BIN)?,
            true => lock_beside(&vault),
        };
        Ok(SessionStore { vault, lock })
    }

    /// A store over `vault`: the tests' in-memory one.
    pub fn with_vault(vault: Vault) -> SessionStore {
        let lock = lock_beside(&vault);
        SessionStore { vault, lock }
    }

    /// The vault: `auth key` reads its key.
    pub fn vault(&self) -> &Vault {
        &self.vault
    }

    /// Read the vault's key, if the vault has any entry, whoever's: nothing can
    /// be stored without it. So a keychain that refuses or does not answer, or a
    /// lost key, stops a sign-in before it starts. With nothing stored it reads
    /// nothing.
    pub fn check_key(&self) -> Result<(), CliError> {
        self.vault.names().map(drop).map_err(lost_key)
    }

    /// What is stored under `key`. An entry that can never be read is
    /// [`Held::Lost`], which names the command that removes it and quotes
    /// nothing of it. A keychain that refused, did not answer or is out of
    /// reach is an error: the entry is fine, and the same command works later.
    pub fn held(&self, key: &Key) -> Result<Held, CliError> {
        let profile = key.profile.name();
        let raw = match self.vault.get(&key.to_string()) {
            Ok(Some(raw)) => raw,
            Ok(None) => return Ok(Held::Nothing),
            // Told apart by these two, never by `CredentialUnreadable`: a
            // dialog that nobody answered has that reason too.
            Err(e) if e.remedy() == Some(vault::REMEDY_DELETE_ENTRY) || e.reason() == Some(KEY_UNUSABLE) => {
                return Ok(Held::Lost(remedied(e, profile)))
            }
            Err(e) => return Err(e),
        };
        let read = serde_json::from_str::<Entry>(raw.expose()).ok();
        Ok(match read.and_then(Session::from_entry) {
            Some(session) => Held::Session(Box::new(session)),
            None => Held::Lost(unreadable(profile)),
        })
    }

    /// [`held`](Self::held), with a lost entry as an error.
    pub fn get(&self, key: &Key) -> Result<Option<Session>, CliError> {
        match self.held(key)? {
            Held::Nothing => Ok(None),
            Held::Session(session) => Ok(Some(*session)),
            Held::Lost(e) => Err(e),
        }
    }

    /// The session, for a command that reads the portal: none stored is
    /// exit 3, with the sign-in that stores one.
    pub fn load(&self, key: &Key) -> Result<Session, CliError> {
        self.get(key)?.ok_or_else(|| not_signed_in(key.profile.name()))
    }

    pub fn put(&self, key: &Key, session: &Session) -> Result<(), CliError> {
        self.vault
            .put_json(&key.to_string(), &session.entry())
            .map_err(|e| remedied(e, key.profile.name()))
    }

    /// Whether a session is stored under `key`. Reads no keychain item.
    pub fn contains(&self, key: &Key) -> Result<bool, CliError> {
        self.vault.contains(&key.to_string())
    }

    /// Exit 5 when the keychain is out of reach, which [`delete`](Self::delete)
    /// would meet only after the browser profile is gone. It reads nothing and
    /// raises no dialog.
    pub fn reachable(&self) -> Result<(), CliError> {
        self.vault.reachable()
    }

    /// Whether there was a session to remove. By name, not by listing the
    /// vault (`Vault::remove_owned`), so it needs no key: `auth logout` and
    /// `profiles remove` work with the key lost.
    pub fn delete(&self, key: &Key) -> Result<bool, CliError> {
        Ok(self.vault.remove_entries(key.profile.storage(), &[&key.entry()])? > 0)
    }

    /// The vault's part of `profiles leftovers`.
    pub fn leftovers(&self, args: &LeftoversArgs, found: &mut Leftovers) -> Result<(), CliError> {
        vault_leftovers(&self.vault, args, &[], found).map_err(lost_key)
    }

    /// The sessions under a storage name that no profile has, to end at their
    /// portal; `None` for one that can never be read. A keychain that refuses
    /// or does not answer is an error.
    pub fn left_under(&self, storage: &StorageName) -> Result<Vec<Option<Session>>, CliError> {
        let names = self.vault.names().map_err(lost_key)?;
        let prefix = storage.entry("");
        let read = |name: &String| match self.vault.get(name) {
            Ok(raw) => Ok(raw.and_then(|raw| Session::from_entry(serde_json::from_str(raw.expose()).ok()?))),
            Err(e) if e.remedy() == Some(vault::REMEDY_DELETE_ENTRY) => Ok(None),
            Err(e) => Err(e),
        };
        names.iter().filter(|n| n.starts_with(&prefix)).map(read).collect()
    }

    /// Delete the entries counted in `left`, which no profile has.
    pub fn remove_leftover(&self, left: &Leftover) -> Result<(), CliError> {
        self.lock.forget(|| remove_vault_leftover(&self.vault, left))?;
        Ok(())
    }

    /// Remove every session and the vault's key, for every `--config`
    /// (`auth reset`), and say how many entries went. Through the lock, as every removal is,
    /// so a sign-in that is finishing cannot put its session back.
    pub fn clear(&self) -> Result<usize, CliError> {
        self.lock.forget(|| self.vault.clear())
    }
}

/// A profile with no session: exit 3, naming the sign-in.
pub fn not_signed_in(profile: &ProfileName) -> CliError {
    CliError::Auth(format!("no portal session is stored for profile `{profile}`"))
        .because(Reason::NoCredential)
        .with_remedy(format!(
            "{BIN} auth login --profile {profile} --portal <PORTAL> --stdin (or --op-item, or --browser)"
        ))
}

/// The vault's errors with fertemr's own commands as their remedies.
fn remedied(e: CliError, profile: &ProfileName) -> CliError {
    match e.remedy() {
        Some(vault::REMEDY_DELETE_ENTRY) => e
            .with_remedy(format!("{BIN} auth logout --profile {profile}, then sign in again"))
            .because(Reason::CredentialUnreadable),
        _ => lost_key(e),
    }
}

/// The error of a lost key, naming fertemr's own way out.
pub fn lost_key(e: CliError) -> CliError {
    match e.remedy() {
        Some(vault::REMEDY_CLEAR) => e.with_remedy(format!(
            "{BIN} auth reset removes every session and the key, for every --config; then sign in again"
        )),
        _ => e,
    }
}

fn unreadable(profile: &ProfileName) -> CliError {
    CliError::Keychain(format!(
        "the session stored for profile `{profile}` is not the shape this fertemr writes"
    ))
    .because(Reason::CredentialUnreadable)
    .with_remedy(format!("{BIN} auth logout --profile {profile}, then sign in again"))
}

/// Whether [`KEYCHAIN_SERVICE_ENV`] points the store elsewhere: a test or
/// the smoke run, under which nothing reads or removes the owner's kept
/// browser profiles.
pub fn hermetic() -> bool {
    service_override(service_env().as_deref()).is_some()
}

/// A test's vault: under `$XDG_CONFIG_HOME/fertemr`, which must be set, so a
/// test never opens the owner's `~/.config/fertemr/vault`.
fn test_vault_dir() -> Result<PathBuf, CliError> {
    match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(base) => Ok(PathBuf::from(base).join(BIN).join("vault")),
        None => Err(CliError::Usage(format!(
            "{KEYCHAIN_SERVICE_ENV} is for tests and goes with XDG_CONFIG_HOME, so a test's vault is never the \
             owner's"
        ))),
    }
}

/// The variable's value. One that is not UTF-8 still counts as set, so it
/// never falls back to the real service.
fn service_env() -> Option<String> {
    std::env::var_os(KEYCHAIN_SERVICE_ENV).map(|v| v.to_string_lossy().into_owned())
}

/// A blank value names no service.
fn service_override(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

/// A test's lock, beside its vault.
fn lock_beside(vault: &Vault) -> RefreshLock {
    RefreshLock::at(vault.dir().join("../token-refresh.lock"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pk_cli_auth::vault::MemoryKeys;
    use std::sync::Arc;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fertemr-session-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("vault")
    }

    fn key(profile: &str) -> Key {
        let profiles: pk_cli_config::profile::Profiles =
            serde_json::from_str(&format!(r#"{{"{profile}":{{}}}}"#)).unwrap();
        Key {
            profile: profiles.stored(&ProfileName::parse(profile).unwrap()).unwrap(),
            org: "someclinic".into(),
            patient: profile.into(),
        }
    }

    fn dummy() -> Session {
        Session {
            portal: "https://portal-someclinic.fertemr.com".into(),
            api_base: "https://portal-someclinic-api.fertemr.com".into(),
            device_id: "00000000-0000-4000-8000-000000000001".into(),
            session_id: Secret::new("dummy-session-0001"),
            user_id: Some(1),
            patient_id: Some(2),
            full_name: Some("Jane Example".into()),
            first_name: Some("Jane".into()),
            last_name: Some("Example".into()),
            signed_in_at: "2026-01-02T03:04:05Z".into(),
        }
    }

    #[test]
    fn a_blank_service_names_none() {
        assert_eq!(service_override(None), None);
        assert_eq!(service_override(Some("  ")), None);
        assert_eq!(
            service_override(Some("piekstra.fertemr.hermetic-tests")),
            Some("piekstra.fertemr.hermetic-tests")
        );
    }

    #[test]
    fn each_profile_has_its_own_entry() {
        let dir = temp_dir("entries");
        let keys = Arc::new(MemoryKeys::new());
        let store = SessionStore::with_vault(Vault::new(keys.clone(), &dir));
        assert!(store.get(&key("adult1")).unwrap().is_none());
        assert_eq!(keys.reads(), 0, "nothing stored, nothing read");
        assert_eq!(key("adult1").to_string(), "adult1/someclinic/adult1");

        store.put(&key("adult1"), &dummy()).unwrap();
        let read = store.get(&key("adult1")).unwrap().unwrap();
        assert_eq!(read.session_id.expose(), "dummy-session-0001");
        assert_eq!(read.device_id, "00000000-0000-4000-8000-000000000001");
        assert_eq!(read.patient_id, Some(2));
        assert_eq!(read.signed_in_at, "2026-01-02T03:04:05Z");
        assert_eq!(read.full_name.as_deref(), Some("Jane Example"));
        assert!(store.get(&key("adult2")).unwrap().is_none());

        for file in std::fs::read_dir(&dir).unwrap() {
            let bytes = std::fs::read(file.unwrap().path()).unwrap();
            assert!(!String::from_utf8_lossy(&bytes).contains("dummy-session"));
        }
        assert!(store.delete(&key("adult1")).unwrap());
        assert!(!store.delete(&key("adult1")).unwrap());
        assert!(store.load(&key("adult1")).err().unwrap().is_auth());
        assert_eq!(store.clear().unwrap(), 0);
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn an_unreadable_entry_is_named_not_quoted() {
        let dir = temp_dir("unreadable");
        let vault = Vault::new(MemoryKeys::new(), &dir);
        vault
            .put("adult1/someclinic/adult1", &Secret::new(r#"{"token":"dummy_secret"}"#))
            .unwrap();
        vault
            .put(
                "adult2/someclinic/adult2",
                &Secret::new(r#"{"portal":"x","api_base":"x","device_id":"x","session_id":"","signed_in_at":"x"}"#),
            )
            .unwrap();
        let store = SessionStore::with_vault(vault);
        for name in ["adult1", "adult2"] {
            let e = store.get(&key(name)).err().unwrap();
            assert_eq!(e.reason(), Some(Reason::CredentialUnreadable), "{name}");
            assert!(!e.to_string().contains("dummy"), "{e}");
            assert!(
                e.remedy().unwrap().contains(&format!("auth logout --profile {name}")),
                "{e}"
            );
        }
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_lost_key_names_auth_reset() {
        let dir = temp_dir("lost");
        let keys = Arc::new(MemoryKeys::new());
        let store = SessionStore::with_vault(Vault::new(keys.clone(), &dir));
        store.put(&key("adult1"), &dummy()).unwrap();
        keys.forget();
        let fresh = SessionStore::with_vault(Vault::new(keys, &dir));
        let e = fresh.get(&key("adult1")).err().unwrap();
        assert!(e.remedy().unwrap().contains("auth reset"), "{e}");
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    /// A sign-in stores its session while `auth reset` runs: the reset waits
    /// for it and removes that one too.
    #[test]
    fn a_reset_during_a_sign_in_leaves_no_session() {
        let dir = temp_dir("reset");
        let keys = Arc::new(MemoryKeys::new());
        let open = || SessionStore::with_vault(Vault::new(keys.clone(), &dir));
        let signing_in = open();
        signing_in.put(&key("adult1"), &dummy()).unwrap();
        std::thread::scope(|s| {
            let reset = signing_in
                .lock
                .hold(|| {
                    let reset = s.spawn(|| open().clear());
                    // The reset's first removal, which does not wait.
                    let started = std::time::Instant::now();
                    while signing_in.contains(&key("adult1"))? {
                        assert!(started.elapsed().as_secs() < 10, "the reset removed nothing");
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    signing_in.put(&key("adult1"), &dummy())?;
                    Ok(reset)
                })
                .unwrap();
            reset.join().unwrap().unwrap();
        });
        assert!(!signing_in.contains(&key("adult1")).unwrap());
        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }
}
