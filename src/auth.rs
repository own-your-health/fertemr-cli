//! `auth login`, `auth status`, `auth logout`, `auth reset`, and what
//! `profiles remove` removes: a portal session per profile, kept through
//! [`SessionStore`].
//!
//! The sign-in sends the user id and password once, to the API the portal's
//! public config.json names, and keeps only the session the portal answers.
//! The password is never stored: when the portal ends the session, the
//! owner signs in again.
//!
//! A `--browser` sign-in runs Chrome in the profile's own kept browser
//! profile, so one account's window never opens signed in as another, and
//! reads the session the portal's page keeps in its local storage. In a
//! hermetic run ([`Env::hermetic`]: `FERTEMR_KEYCHAIN_SERVICE` set, or a
//! test), nothing touches the real browser profiles.

use pk_cli_auth::profile::{browser_signin, remove_with_browser, store_signin};
use pk_cli_auth::vault::KEY_UNUSABLE;
use pk_cli_auth::{AuthLogin, AuthMethod, AuthStatus};
use pk_cli_browser::{BrowserError, Capture, HostRule, Launch};
use pk_cli_config::profile::command::DropEntry;
use pk_cli_config::profile::leftovers::{Leftover, Leftovers, LeftoversArgs};
use pk_cli_config::profile::{Profiles, StorageName, StoredProfile};
use pk_cli_config::ConfigStore;
use pk_cli_core::{output, CliError};
use pk_cli_secrets::{OnePassword, OpRef, Secret};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};

use crate::app::{configured, Config, Env};
use crate::cli::{LoginCmd, BIN};
use crate::model::LoginAnswer;
use crate::portal::{self, Api, Device, PortalAddress, PortalInfo};
use crate::session::{Held, Key, Session, SessionStore, KEYCHAIN_SERVICE_ENV};

/// What a profile's config says about its login.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct LoginSettings {
    /// The portal's web address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portal: Option<String>,
    /// The clinic's name, from the portal's config.json.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clinic: Option<String>,
    /// The user's own label for the patient.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl LoginSettings {
    /// The vault entry of the profile's session, once it has signed in.
    /// A sign-in saves its label; settings without one are read as an entry
    /// under the name the profile was added with, which a rename keeps.
    pub fn key(&self, profile: &StoredProfile) -> Option<Key> {
        let portal = PortalAddress::parse(self.portal.as_deref()?).ok()?;
        Some(Key {
            profile: profile.clone(),
            org: portal.slug,
            patient: self.label.clone().unwrap_or_else(|| profile.storage().to_string()),
        })
    }
}

/// A label names a person in the user's own words (`adult1`), never read from a
/// record: short, printable, no spaces.
pub fn check_label(label: &str) -> Result<(), CliError> {
    let ok =
        !label.is_empty() && label.len() <= 40 && label.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if ok {
        Ok(())
    } else {
        Err(CliError::Usage(
            "a label is up to 40 letters, digits, `-`, `_` or `.` (`adult1`, `child1`)".into(),
        ))
    }
}

/// Where the user id and password come from.
enum Source<'a> {
    Piped,
    OpItem(&'a str),
    Browser,
}

/// What the portal answered a sign-in, not stored yet.
struct SignedIn {
    device: Device,
    answer: LoginAnswer,
}

/// `auth login`: sign in, then store the session and the profile's settings
/// together under the refresh lock, unless the profile was removed
/// meanwhile. The settings go first: they name the session's entry, so
/// whatever is stored can be found and removed without the vault's key.
pub fn login(
    cmd: &LoginCmd,
    signed_in: &StoredProfile,
    stored: &LoginSettings,
    config: &ConfigStore,
    env: &Env,
    json: bool,
    quiet: bool,
) -> Result<(), CliError> {
    let profile = signed_in.name();
    // Flags first: a refused combination reaches neither the keychain, nor
    // 1Password, nor the portal.
    let piped = cmd.source.stdin || cmd.source.from_env.is_some();
    let source = match (piped, cmd.op_item.as_deref(), cmd.browser.browser) {
        (true, None, false) => Source::Piped,
        (false, Some(item), false) => Source::OpItem(item),
        (false, None, true) => Source::Browser,
        (false, None, false) => {
            return Err(CliError::Usage(format!(
                "pass where the sign-in comes from: --stdin (the user id, then the password, one per line), \
                 --from-env <VAR> (the same two lines), --op-item op://VAULT/ITEM (1Password), or --browser \
                 (the portal's own page); `{BIN} auth login --help`"
            )))
        }
        _ => {
            return Err(CliError::Usage(
                "pass one of --stdin, --from-env, --op-item and --browser".into(),
            ))
        }
    };
    if cmd.source.stdin && cmd.source.from_env.is_some() {
        return Err(CliError::Usage("pass one of --stdin and --from-env".into()));
    }
    let op_refs = match source {
        Source::OpItem(item) => Some(op_refs(item)?),
        _ => None,
    };
    if let Some(label) = &cmd.label {
        check_label(label)?;
    }
    let address = match (cmd.portal.as_deref(), stored.portal.as_deref()) {
        (Some(given), Some(kept)) => {
            let given = PortalAddress::parse(given)?;
            let kept = PortalAddress::parse(kept)?;
            if given != kept {
                return Err(CliError::Usage(format!(
                    "profile `{profile}` signs in to {}; a login at another portal is another profile \
                     (`{BIN} profiles add <NAME>`)",
                    kept.origin
                )));
            }
            given
        }
        (Some(given), None) => PortalAddress::parse(given)?,
        (None, Some(kept)) => PortalAddress::parse(kept)?,
        (None, None) => {
            return Err(CliError::Usage(format!(
                "profile `{profile}` has not signed in yet: pass --portal <PORTAL> (its host, \
                 portal-<clinic>.fertemr.com, or <clinic>)"
            )))
        }
    };
    let label = cmd
        .label
        .clone()
        .or_else(|| stored.label.clone())
        .unwrap_or_else(|| profile.to_string());
    check_label(&label)?;
    let key = Key {
        profile: signed_in.clone(),
        org: address.slug.clone(),
        patient: label.clone(),
    };
    let store = (env.sessions)()?;
    one_entry(&store, stored, signed_in, &key)?;
    // Without the key nothing can be stored, for a profile that has no session
    // yet either.
    store.check_key()?;
    // Before anything is read or sent, so no sign-in is spent on a session
    // that would not be stored.
    let previous = match store.held(&key)? {
        Held::Nothing => None,
        Held::Session(session) => Some(session),
        Held::Lost(_) => None,
    };
    if previous.is_some() && !cmd.overwrite {
        return Err(CliError::Usage(format!(
            "a portal session is already stored for profile `{profile}`; pass --overwrite to sign in again \
             (`{BIN} auth status --check --profile {profile}` says whether the portal still accepts it)"
        )));
    }
    // Piped lines are read and checked before the portal is asked; a
    // 1Password read, which may raise an approval, waits until the portal
    // has answered.
    let piped_pair = match source {
        Source::Piped => Some(two_lines(&cmd.source.read(None)?)?),
        _ => None,
    };
    let info = portal::discover(&address)?;
    let api = Api::new(&info.api_base)?;
    // The device id stays the profile's across sign-ins, as the portal's
    // app keeps its own.
    let device_id = previous
        .as_ref()
        .map(|p| p.device_id.clone())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let load = || configured(config);
    let keep = |SignedIn { device, answer }: SignedIn| -> Result<LoginAnswer, CliError> {
        config.update(|cfg: &mut Config| {
            let name = cfg.profiles.holder(signed_in)?;
            one_entry(&store, &cfg.profiles.settings(&name)?, signed_in, &key)?;
            cfg.profiles.set_settings(
                &name,
                &LoginSettings {
                    portal: Some(info.address.origin.clone()),
                    clinic: Some(info.name.clone()),
                    label: Some(label.clone()),
                },
            )
        })?;
        let session = Session {
            portal: info.address.origin.clone(),
            api_base: info.api_base.clone(),
            device_id: device.duuid,
            session_id: device.suuid,
            user_id: answer.pp_user_id,
            patient_id: answer.pt_id,
            full_name: answer.full_name.clone(),
            first_name: answer.first_name.clone(),
            last_name: answer.last_name.clone(),
            signed_in_at: crate::app::now_rfc3339(),
        };
        store.put(&key, &session)?;
        Ok(answer)
    };
    // The password is sent only once the lock is known to work, so no
    // sign-in is spent on a session that would not be stored.
    let with_password = |user: &Secret, password: &Secret| {
        store.lock.before_signin()?;
        let answer = api.sign_in(&device_id, user, password)?;
        let device = session_device(&device_id, &answer)?;
        store_signin(&store.lock, load, signed_in, |_| keep(SignedIn { device, answer }))
    };
    let answer = match source {
        Source::Piped => {
            let (user, password) = piped_pair.expect("read above");
            with_password(&user, &password)?
        }
        Source::OpItem(_) => {
            let (user_ref, password_ref) = op_refs.expect("parsed above");
            let op = OnePassword::new();
            let user = op.read(&user_ref)?;
            let password = op.read(&password_ref)?;
            with_password(&user, &password)?
        }
        Source::Browser => browser_signin(
            &store.lock,
            load,
            signed_in,
            || {
                let device = browser_device(signed_in, &info, cmd.browser.fresh_profile, env.hermetic, quiet)?;
                let answer = with_patient(api.current_user(&device)?)?;
                Ok(SignedIn { device, answer })
            },
            |_, session| keep(session),
            |storage| forget_browser(env, storage),
        )?,
    };
    if !quiet {
        eprintln!(
            "portal session stored for profile `{profile}` ({})",
            info.address.origin
        );
        if answer.accepted_latest_tos == Some(false) {
            eprintln!(
                "note: the portal asks this account to accept its latest terms in its own app; fertemr reads \
                 without accepting anything"
            );
        }
    }
    if json {
        output::json(&AuthLogin::stored(true).to_json());
    }
    Ok(())
}

/// Refuses a sign-in stored as `key` when `now`, the profile's settings, name
/// another portal, or another label that has a session: that entry would stay
/// in the vault with nothing naming it.
fn one_entry(store: &SessionStore, now: &LoginSettings, profile: &StoredProfile, key: &Key) -> Result<(), CliError> {
    let Some(kept) = now.key(profile).filter(|kept| kept != key) else {
        return Ok(());
    };
    let name = profile.name();
    if kept.org != key.org {
        return Err(CliError::Usage(format!(
            "profile `{name}` signs in to {}; a login at another portal is another profile (`{BIN} profiles add \
             <NAME>`)",
            now.portal.as_deref().unwrap_or_default()
        )));
    }
    if store.contains(&kept)? {
        return Err(CliError::Usage(format!(
            "profile `{name}` keeps its sign-in as `{}`; `{BIN} auth logout --profile {name}` first to change the \
             label",
            kept.patient
        )));
    }
    Ok(())
}

/// The two 1Password references an item names: its `username` and
/// `password` fields. The input is not echoed in an error: it may be a
/// secret pasted where its reference belongs.
fn op_refs(item: &str) -> Result<(OpRef, OpRef), CliError> {
    let item = item.trim_end_matches('/');
    let segments = item.strip_prefix("op://").map(|r| r.split('/').count());
    if segments != Some(2) {
        return Err(CliError::Usage(
            "--op-item is a 1Password item, op://VAULT/ITEM (the value given is not shown)".into(),
        ));
    }
    let field = |name: &str| {
        format!("{item}/{name}").parse::<OpRef>().map_err(|_| {
            CliError::Usage("--op-item is a 1Password item, op://VAULT/ITEM (the value given is not shown)".into())
        })
    };
    Ok((field("username")?, field("password")?))
}

/// The user id and the password, one per line. The error never quotes
/// either.
fn two_lines(raw: &Secret) -> Result<(Secret, Secret), CliError> {
    let text = raw.expose();
    let mut lines = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l));
    let user = lines.next().unwrap_or_default().trim();
    let password = lines.next().unwrap_or_default();
    let rest_blank = lines.all(|l| l.trim().is_empty());
    if user.is_empty() || password.is_empty() || !rest_blank {
        return Err(CliError::Usage(
            "the sign-in reads two lines: the portal user id, then the password (what was read is not shown)".into(),
        ));
    }
    Ok((Secret::new(user), Secret::new(password)))
}

/// The session a sign-in answered, with the device it was made for.
fn session_device(device_id: &str, answer: &LoginAnswer) -> Result<Device, CliError> {
    let suuid = answer
        .session_id
        .clone()
        .ok_or_else(|| CliError::Upstream("the sign-in succeeded but answered no session".into()))?;
    Ok(Device {
        duuid: device_id.to_string(),
        suuid: Secret::new(suuid),
    })
}

/// The portal's web app keeps its device id and session in local storage,
/// as Flutter does: each value a JSON string under `flutter.<name>`.
const STORAGE_EXPRESSION: &str = "(() => { const d = localStorage.getItem('flutter.appUUID'); \
     const s = localStorage.getItem('flutter.sessUUID'); \
     if (!d || !s || s === '\"\"' || s === 'null') return null; \
     return JSON.stringify({ d: d, s: s }); })()";

/// A session from a Chrome window: the owner signs in on the portal's own
/// page, and the capture reads the session once the page has stored one.
fn browser_device(
    signed_in: &StoredProfile,
    info: &PortalInfo,
    fresh: bool,
    hermetic: bool,
    quiet: bool,
) -> Result<Device, CliError> {
    let profile = signed_in.name();
    let scratch = fresh || hermetic;
    if scratch && !fresh && !quiet {
        eprintln!(
            "{KEYCHAIN_SERVICE_ENV} is set, so this sign-in uses a fresh browser profile and leaves the kept one alone"
        );
    }
    let host = info
        .address
        .origin
        .split_once("://")
        .map(|(_, h)| h.split(':').next().unwrap_or(h).to_string())
        .unwrap_or_default();
    let rule = HostRule::exact(&host).map_err(CliError::from)?;
    let capture = Capture::new("portal session", rule)
        .expression(STORAGE_EXPRESSION)
        .hint("sign in on the portal's page; the window closes once the portal shows your home page");
    let launch = Launch::new(BIN)
        .url(format!("{}/", info.address.origin))
        .profile_name(signed_in.storage())
        .fresh_profile(scratch)
        .login_hint(format!("{BIN} auth login --browser --profile {profile}"))
        .quiet(quiet);
    let captured = pk_cli_browser::capture(launch, &capture, pk_cli_browser::DEFAULT_TIMEOUT).map_err(|e| match e {
        e @ BrowserError::ChromeNotFound(_) => CliError::from(e).with_remedy(format!(
            "without Chrome, sign in with the password: `{BIN} auth login --stdin --profile {profile}`"
        )),
        e => e.into(),
    })?;
    let raw = captured
        .into_value()
        .ok_or_else(|| CliError::Other("the sign-in window handed over no session".into()))?;
    let pair: Value = serde_json::from_str(raw.expose()).map_err(|_| {
        CliError::Upstream("the portal's page keeps its session in a shape fertemr does not read".into())
    })?;
    let unwrap = |v: &Value| -> Option<String> {
        let s = v.as_str()?;
        // Flutter keeps each value JSON-encoded.
        let s = serde_json::from_str::<String>(s).unwrap_or_else(|_| s.to_string());
        (!s.is_empty()).then_some(s)
    };
    match (unwrap(&pair["d"]), unwrap(&pair["s"])) {
        (Some(d), Some(s)) => Ok(Device {
            duuid: d,
            suuid: Secret::new(s),
        }),
        _ => Err(CliError::Upstream(
            "the portal's page keeps its session in a shape fertemr does not read".into(),
        )),
    }
}

// ---------------------------------------------------------------- status

/// `auth status`: local facts, and with `check` one read of the portal.
pub fn status(
    stored_profile: &StoredProfile,
    settings: &LoginSettings,
    check: bool,
    env: &Env,
    json: bool,
    quiet: bool,
) -> Result<(), CliError> {
    let profile = stored_profile.name();
    let (stored, session) = match settings.key(stored_profile) {
        None => (false, None),
        Some(key) => match (env.sessions)()?.held(&key)? {
            Held::Nothing => (false, None),
            Held::Session(session) => (true, Some(*session)),
            Held::Lost(e) if e.reason() == Some(KEY_UNUSABLE) => return Err(e),
            Held::Lost(e) => {
                eprintln!("warning: {}", e.message());
                (true, None)
            }
        },
    };
    let valid = match (&session, check) {
        (Some(s), true) => match Api::new(&s.api_base)?.current_user(&s.device()) {
            Ok(_) => Some(true),
            Err(e) if e.is_auth() => Some(false),
            Err(e) => return Err(e),
        },
        _ => None,
    };
    let mut status = AuthStatus::new(true, session.is_some() && valid != Some(false), AuthMethod::Password);
    status.account = Some(profile.as_str().to_string());
    status.credential_in_keychain = Some(stored);
    status.session_valid = valid;
    if env.hermetic {
        if !quiet {
            eprintln!("{KEYCHAIN_SERVICE_ENV} is set, so the kept browser profile is not reported");
        }
    } else {
        match pk_cli_browser::named_profile_exists(BIN, stored_profile.storage()) {
            Ok(kept) => status.browser_profile = Some(kept),
            Err(e) => eprintln!("warning: {e}"),
        }
    }
    if json {
        let mut v = status.to_json();
        if let Some(s) = &session {
            v["portal"] = json!(s.portal);
            v["signed_in_at"] = json!(s.signed_in_at);
        }
        output::json(&v);
    } else {
        status.render();
        if let Some(s) = &session {
            println!("Portal:        {}", s.portal);
            println!("Signed in:     {}", s.signed_in_at);
        }
        if valid == Some(false) && !quiet {
            eprintln!("the portal no longer accepts the session: `{BIN} auth login --overwrite --profile {profile}`");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- logout

/// What `auth logout` did (`auth-logout/v1`).
#[derive(Debug, PartialEq, Eq)]
pub struct LoggedOut {
    pub session_removed: bool,
    /// Whether the portal was told; `None` with no session to end.
    pub signed_out_at_portal: Option<bool>,
    /// `None` when the browser profile was left alone ([`KEYCHAIN_SERVICE_ENV`]).
    pub browser_profile_removed: Option<bool>,
}

impl LoggedOut {
    pub fn to_json(&self) -> Value {
        let mut v = json!({ "schema": "auth-logout/v1", "session_removed": self.session_removed });
        if let Some(told) = self.signed_out_at_portal {
            v["signed_out_at_portal"] = told.into();
        }
        if let Some(removed) = self.browser_profile_removed {
            v["browser_profile_removed"] = removed.into();
        }
        v
    }

    pub fn line(&self) -> String {
        let session = match (self.session_removed, self.signed_out_at_portal) {
            (true, Some(true)) => "signed out at the portal and removed the session from the vault",
            (true, Some(false)) => "removed the session from the vault; the portal did not confirm the sign-out",
            (true, None) => "removed the session from the vault",
            (false, _) => "no session was stored",
        };
        let profile = match self.browser_profile_removed {
            Some(true) => "the browser profile was removed".to_string(),
            Some(false) => "no browser profile was kept".to_string(),
            None => format!("{KEYCHAIN_SERVICE_ENV} is set, so the kept browser profile was left alone"),
        };
        format!("logged out: {session}; {profile}")
    }
}

pub fn logout(
    profile: &StoredProfile,
    settings: &LoginSettings,
    config: &ConfigStore,
    env: &Env,
    json: bool,
    quiet: bool,
) -> Result<(), CliError> {
    let done = forget_login(profile, settings, config, env)?;
    if json {
        output::json(&done.to_json());
    } else if !quiet {
        eprintln!("{}", done.line());
    }
    Ok(())
}

/// A removal of a profile's session, signed out at the portal with nothing left
/// live.
///
/// The one read first is signed out while it is still stored, so a removal that
/// is interrupted can be run again ([`end_first`](Self::end_first)). What the
/// vault has once the refresh lock is held is taken ([`take`](Self::take)):
/// another sign-in may have finished since. That one is signed out once the
/// lock is released ([`end_taken`](Self::end_taken)).
#[derive(Default)]
struct Removal {
    taken: RefCell<Vec<Session>>,
    /// The session ids signed out: each goes once.
    ended: RefCell<Vec<Secret>>,
    /// Whether the portal was told of all; `None` with none to end.
    told: Cell<Option<bool>>,
    /// An entry went that can never be read.
    lost: Cell<bool>,
    any: Cell<bool>,
    /// A delete went through, whether or not there was anything.
    deleted: Cell<bool>,
}

impl Removal {
    fn end(&self, s: &Session) {
        let mut ended = self.ended.borrow_mut();
        if ended.iter().any(|id| id.expose() == s.session_id.expose()) {
            return;
        }
        ended.push(Secret::new(s.session_id.expose()));
        let ok = end_at_portal(s);
        self.told.set(Some(self.told.get().unwrap_or(true) && ok));
    }

    fn end_first(&self, held: &Held) {
        if let Held::Session(s) = held {
            self.end(s);
        }
    }

    /// Delete the profile's session, with the lock held. Runs twice when
    /// another process held the lock, and then takes what that one stored too.
    fn take(&self, store: &SessionStore, profile: &StoredProfile, config: &ConfigStore) -> Result<bool, CliError> {
        let profiles = configured(config)?;
        let settings = match profiles.holder(profile) {
            Ok(name) => profiles.settings::<LoginSettings>(&name)?,
            // Another removal took the profile, and its session with it.
            Err(_) => LoginSettings::default(),
        };
        let Some(key) = settings.key(profile) else {
            self.deleted.set(true);
            return Ok(false);
        };
        let held = store.held(&key)?;
        let gone = store.delete(&key)?;
        match held {
            Held::Nothing => {}
            Held::Session(session) => self.taken.borrow_mut().push(*session),
            Held::Lost(e) => {
                eprintln!("warning: the portal was not told: {}", e.message());
                self.lost.set(true);
            }
        }
        self.deleted.set(true);
        self.any.set(self.any.get() || gone);
        Ok(gone)
    }

    /// Whether the portal was told of every session that went.
    fn end_taken(&self) -> Option<bool> {
        for s in self.taken.take().iter().rev() {
            self.end(s);
        }
        match self.lost.get() {
            true => Some(false),
            false => self.told.get(),
        }
    }
}

/// Sign `s` out at the portal. A failure is a warning: the portal ends the
/// session by itself when it has been idle.
fn end_at_portal(s: &Session) -> bool {
    let ended = Api::new(&s.api_base).and_then(|api| api.sign_out(&s.device()));
    if let Err(e) = &ended {
        eprintln!("warning: the portal was not told: {}", e.message());
    }
    ended.is_ok()
}

/// What a login keeps, removed: the session, signed out at the portal (a
/// failure to reach it, or to read the session, does not stop the removal),
/// then the browser profile, which a hermetic run ([`Env::hermetic`]) leaves
/// alone.
fn forget_login(
    profile: &StoredProfile,
    settings: &LoginSettings,
    config: &ConfigStore,
    env: &Env,
) -> Result<LoggedOut, CliError> {
    let store = (env.sessions)()?;
    let removal = Removal::default();
    if let Some(key) = settings.key(profile) {
        removal.end_first(&store.held(&key)?);
    }
    let gone = store.lock.forget(|| removal.take(&store, profile, config));
    // Whatever was taken is signed out, also when the removal then failed. It
    // can have gone with only the lock not had: then the browser profile goes
    // too, before the error says to run the command again.
    let told = removal.end_taken();
    if !removal.deleted.get() {
        gone?;
        return Err(CliError::Other("the stored session was not deleted".into()));
    }
    let browser = match env.hermetic {
        true => Ok(None),
        false => forget_browser(env, profile.storage()).map(Some),
    };
    let browser = settled(gone, browser)?;
    Ok(LoggedOut {
        session_removed: removal.any.get(),
        signed_out_at_portal: told,
        browser_profile_removed: browser,
    })
}

/// How a sign-out went whose session is deleted: the removal's error comes
/// first, since it says that the command must be run again, and the browser
/// profile's is then a warning.
fn settled<T>(gone: Result<bool, CliError>, browser: Result<T, BrowserError>) -> Result<T, CliError> {
    if let (Err(_), Err(e)) = (&gone, &browser) {
        eprintln!("warning: {e}");
    }
    gone?;
    Ok(browser?)
}

/// The kept browser profile, which a hermetic run leaves alone.
fn forget_browser(env: &Env, storage: &StorageName) -> Result<bool, BrowserError> {
    if env.hermetic {
        return Ok(false);
    }
    pk_cli_browser::forget_named_profile(BIN, storage)
}

// -------------------------------------------------------------- profiles

/// `profiles remove`: the browser profile, the session, signed out at the portal
/// as `auth logout` does, and the config entry, in that order. The session is
/// read before anything goes, so a keychain that refuses or does not answer
/// leaves the profile whole, and so does a Chrome open on the browser profile.
/// A profile with no session has nothing read: `SessionStore::reachable` then
/// stops it, with the keychain out of reach, before the browser profile goes.
/// With the key lost the session goes without the portal being told.
pub fn remove_login(
    gone: &StoredProfile,
    config: &ConfigStore,
    env: &Env,
    drop_entry: DropEntry<'_>,
) -> Result<(), CliError> {
    let store = (env.sessions)()?;
    let profiles = configured(config)?;
    let settings: LoginSettings = profiles.settings(&profiles.holder(gone)?)?;
    let held = settings.key(gone).map(|key| store.held(&key)).transpose()?;
    // A profile with no session has had nothing read: the keychain is asked
    // whether it can be reached before the browser profile goes.
    store.reachable()?;
    forget_browser(env, gone.storage())?;
    let removal = Removal::default();
    if let Some(held) = &held {
        removal.end_first(held);
    }
    let take = || removal.take(&store, gone, config);
    // The check is the one above, made before the browser profile went.
    let removed = remove_with_browser(
        &store.lock,
        gone,
        || Ok(()),
        |s| forget_browser(env, s),
        take,
        drop_entry,
    );
    removal.end_taken();
    removed.map(drop)
}

/// What `profiles leftovers` looks at: the vault, and the browser profiles
/// unless the run is hermetic.
pub fn leftovers(env: &Env, args: &LeftoversArgs, found: &mut Leftovers) -> Result<(), CliError> {
    (env.sessions)()?.leftovers(args, found)?;
    if !env.hermetic {
        for storage in pk_cli_browser::named_profiles(BIN)? {
            found.browser_profile(storage);
        }
    }
    Ok(())
}

/// The steps that can refuse come first, with everything then left in place:
/// the keychain, then the browser profile (a Chrome still open on it). Then
/// each session is signed out at the portal, and deleted. No profile has
/// them, so no sign-in stores one there meanwhile.
pub fn remove_leftover(env: &Env, left: &Leftover) -> Result<(), CliError> {
    let store = (env.sessions)()?;
    let sessions = match left.entries {
        0 => Vec::new(),
        _ => store.left_under(&left.storage_name)?,
    };
    forget_browser(env, &left.storage_name)?;
    for session in sessions {
        match session {
            Some(s) => drop(end_at_portal(&s)),
            None => eprintln!(
                "warning: an entry under `{}` does not read, so the portal was not told",
                left.storage_name
            ),
        }
    }
    store.remove_leftover(left)
}

// ----------------------------------------------------------------- reset

/// What `auth reset` asks. One vault serves every `--config`, so it names
/// how many sessions no profile of this one has, when the vault can be
/// listed without a keychain dialog; its key is often why one resets it.
fn reset_question(store: &SessionStore, load: impl FnOnce() -> Result<Profiles, CliError>) -> String {
    let quietly = LeftoversArgs {
        no_dialog: true,
        ..Default::default()
    };
    let others = load().and_then(|profiles| {
        let mut found = Leftovers::new(BIN, &profiles)?;
        store.leftovers(&quietly, &mut found)?;
        Ok(found.list().leftovers.iter().map(|l| l.entries).sum::<usize>())
    });
    let others = match others {
        Ok(0) | Err(_) => String::new(),
        Ok(1) => ", 1 of them of no profile in this config".into(),
        Ok(n) => format!(", {n} of them of no profile in this config"),
    };
    format!(
        "Remove every portal session in {BIN}'s vault{others}, and the vault's key, without telling the portal? \
         Every --config shares the vault. Each profile signs in again after"
    )
}

/// `auth reset`: every session in the vault and its key, whichever `--config`
/// they are of, for a key that is lost or damaged. Asks on a terminal and
/// needs `--force` otherwise (exit 6), decided before the vault is opened.
pub fn reset(
    force: bool,
    interactive: bool,
    config: &ConfigStore,
    env: &Env,
    json: bool,
    quiet: bool,
) -> Result<(), CliError> {
    let what = "remove every --config's portal sessions and the vault's key";
    pk_cli_core::confirm::require_confirmable(force, interactive, what)?;
    let store = (env.sessions)()?;
    if !force {
        pk_cli_core::confirm::confirm(force, &reset_question(&store, || configured(config)))?;
    }
    let v = reset_done(&store)?;
    if json {
        output::json(&v);
    } else if !quiet {
        eprintln!("{}", reset_text(&v));
    }
    Ok(())
}

/// The reset itself, once asked, and its `auth-reset/v1` document: the
/// family's (cli-common DESIGN §2.5), `entries_removed` and
/// `ended_at_provider`. `sessions_removed` is v0.3's name for the count,
/// deprecated, and goes at the next minor.
pub fn reset_done(store: &SessionStore) -> Result<Value, CliError> {
    let removed = store.clear()?;
    Ok(json!({
        "schema": "auth-reset/v1",
        "entries_removed": removed,
        "sessions_removed": removed,
        "ended_at_provider": false,
        "remedy": format!("sign in again: `{BIN} auth login --browser --profile <NAME>`"),
    }))
}

/// What `auth reset` says on stderr without `--json`.
pub fn reset_text(v: &Value) -> String {
    format!(
        "reset: {} stored session(s) and the vault's key removed; no portal was told, so each \
         session stays live there until it ends by itself; {}",
        v["entries_removed"],
        v["remedy"].as_str().unwrap_or_default()
    )
}

/// A `--browser` sign-in's user, which must name the patient the session
/// reads.
fn with_patient(answer: LoginAnswer) -> Result<LoginAnswer, CliError> {
    if answer.pt_id.is_some() {
        return Ok(answer);
    }
    Err(
        CliError::Upstream("the portal's signed-in user names no patient".into()).with_remedy(format!(
            "sign in with the password instead: `{BIN} auth login --profile <NAME> --op-item op://VAULT/ITEM` (or --stdin)"
        )),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_browser_sign_in_needs_the_patient() {
        let e = with_patient(LoginAnswer::default()).unwrap_err();
        assert_eq!(e.exit_code(), 5);
        assert!(e.remedy().is_some_and(|r| r.contains("--op-item")), "{e:?}");
        let named = LoginAnswer {
            pt_id: Some(303),
            ..LoginAnswer::default()
        };
        assert_eq!(with_patient(named).unwrap().pt_id, Some(303));
    }

    /// Both can fail: the refresh lock was not had in time, and a Chrome is
    /// open on the browser profile. The error is the lock's.
    #[test]
    fn a_browser_error_does_not_replace_the_removals() {
        let lock = || Err(CliError::Upstream("the lock was not had".into()));
        let in_use = || Err::<bool, _>(BrowserError::ProfileInUse("a Chrome has it".into()));
        for browser in [in_use(), Ok(true)] {
            let e = settled(lock(), browser).unwrap_err();
            assert_eq!((e.exit_code(), e.message()), (5, "the lock was not had"));
        }
        let e = settled(Ok(true), in_use()).unwrap_err();
        assert!(e.message().contains("a Chrome has it"), "{e}");
        assert!(settled(Ok(false), Ok(true)).unwrap());
    }

    #[test]
    fn the_sign_in_reads_two_lines_and_never_quotes_them() {
        let (u, p) = two_lines(&Secret::new("someone\nhunter2\n")).unwrap();
        assert_eq!((u.expose(), p.expose()), ("someone", "hunter2"));
        let (u, p) = two_lines(&Secret::new("someone\r\npass word\r\n")).unwrap();
        assert_eq!((u.expose(), p.expose()), ("someone", "pass word"));
        for bad in ["", "someone", "someone\n", "\nhunter2", "a\nb\nc"] {
            let e = two_lines(&Secret::new(bad)).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{bad:?}");
            assert!(
                !e.message().contains("hunter2") && !e.message().contains("someone"),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn an_op_item_names_its_two_fields() {
        let (u, p) = op_refs("op://Private/Some Login").unwrap();
        assert_eq!(u.as_str(), "op://Private/Some Login/username");
        assert_eq!(p.as_str(), "op://Private/Some Login/password");
        for bad in ["op://Private", "op://Private/Item/password", "Private/Item", "hunter2"] {
            let e = op_refs(bad).unwrap_err();
            assert!(!e.message().contains(bad), "{bad}");
        }
    }

    #[test]
    fn a_label_is_short_and_plain() {
        check_label("adult1").unwrap();
        check_label("child-2.b").unwrap();
        for bad in ["", "two words", "a/b", &"x".repeat(41)] {
            assert_eq!(check_label(bad).unwrap_err().exit_code(), 2, "{bad}");
        }
    }

    #[test]
    fn the_key_needs_a_portal() {
        let name = pk_cli_config::profile::ProfileName::parse("adult1").unwrap();
        let profiles: Profiles = serde_json::from_str(r#"{"adult1":{}}"#).unwrap();
        let p = profiles.stored(&name).unwrap();
        assert!(LoginSettings::default().key(&p).is_none());
        let s = LoginSettings {
            portal: Some("https://portal-someclinic.fertemr.com".into()),
            clinic: None,
            label: None,
        };
        assert_eq!(s.key(&p).unwrap().to_string(), "adult1/someclinic/adult1");
    }

    /// One vault serves every `--config`: the question says so, with how many
    /// sessions are of no profile here. With the key lost it cannot tell.
    #[test]
    fn a_reset_says_what_it_takes_from_other_configs() {
        use pk_cli_auth::vault::{MemoryKeys, Vault};
        let dir = std::env::temp_dir().join(format!("fertemr-auth-reset-{}", std::process::id()));
        let keys = std::sync::Arc::new(MemoryKeys::new());
        let vault = || Vault::new(keys.clone(), dir.join("vault"));
        for entry in ["adult1/someclinic/adult1", "adult2/someclinic/adult2"] {
            vault().put(entry, &Secret::new("{}")).unwrap();
        }
        let asked = |profiles: &str| {
            let profiles: Profiles = serde_json::from_str(profiles).unwrap();
            reset_question(&SessionStore::with_vault(vault()), || Ok(profiles))
        };
        let both = asked(r#"{"adult1":{},"adult2":{}}"#);
        assert!(!both.contains("of them"), "{both}");
        let one = asked(r#"{"adult1":{}}"#);
        assert!(one.contains("vault, 1 of them of no profile"), "{one}");
        keys.forget();
        let lost = asked(r#"{"adult1":{}}"#);
        assert!(!lost.contains("of them"), "{lost}");
        assert!(lost.contains("Every --config shares the vault"), "{lost}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Counting the other configs' entries asks the person nothing: with a
    /// keychain that would show a dialog, the question leaves the number out.
    #[test]
    fn a_resets_question_raises_no_keychain_dialog() {
        use pk_cli_auth::vault::{KeyStore, MemoryKeys, Vault};
        use pk_cli_secrets::QuietRead;
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        use std::sync::Arc;

        /// A keychain whose item opens only through a dialog, as after an
        /// upgrade: each `get` is one.
        struct Asks(MemoryKeys, AtomicUsize);
        impl KeyStore for Asks {
            fn get(&self, account: &str) -> Result<Option<Secret>, CliError> {
                self.1.fetch_add(1, SeqCst);
                self.0.get(account)
            }
            fn set(&self, account: &str, value: &Secret) -> Result<(), CliError> {
                self.0.set(account, value)
            }
            fn delete(&self, account: &str) -> Result<bool, CliError> {
                self.0.delete(account)
            }
            fn get_quiet(&self, _: &str) -> Result<QuietRead, CliError> {
                Ok(QuietRead::NeedsPerson)
            }
        }

        let dir = std::env::temp_dir().join(format!("fertemr-auth-quiet-{}", std::process::id()));
        let keys = Arc::new(Asks(MemoryKeys::new(), AtomicUsize::new(0)));
        let vault = || Vault::new(keys.clone(), dir.join("vault"));
        vault().put("adult9/one/adult9", &Secret::new("{}")).unwrap();
        keys.1.store(0, SeqCst);
        let asked = reset_question(&SessionStore::with_vault(vault()), || Ok(Profiles::default()));
        assert!(!asked.contains("of them"), "{asked}");
        assert_eq!(keys.1.load(SeqCst), 0, "a dialog");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
