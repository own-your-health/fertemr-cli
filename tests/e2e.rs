//! fertemr end to end against a stub portal (`common::Stub`), in process,
//! with the sessions in an in-memory vault (`Vault::new(MemoryKeys, dir)`):
//! no keychain item is read and no real portal is reached.
//!
//! The sign-in reads its two lines from an environment variable
//! (`--from-env`), set while the tests hold one lock, so they run one at a
//! time.

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use clap::Parser;
use common::{Scenario, Stub, PASSWORD, USER};
use fertemr::app::{self, Config, Env};
use fertemr::auth::LoginSettings;
use fertemr::cli::Cli;
use fertemr::session::{Key, SessionStore};
use pk_cli_auth::vault::{KeyStore, MemoryKeys, Refusal, Vault};
use pk_cli_config::profile::{ProfileName, Profiles, StoredProfile, NEWER_KEY};
use pk_cli_config::ConfigStore;
use pk_cli_core::{CliError, Reason};
use pk_cli_secrets::Secret;
use serde_json::Value;

const SIGN_IN_VAR: &str = "FERTEMR_E2E_SIGN_IN";
const WRONG_VAR: &str = "FERTEMR_E2E_WRONG_SIGN_IN";

/// How long a command here waits for the keychain.
const KEY_WAIT: Duration = Duration::from_millis(400);
/// And for the refresh lock.
const LOCK_WAIT: Duration = Duration::from_secs(2);

static LOCK: Mutex<()> = Mutex::new(());
static N: AtomicUsize = AtomicUsize::new(0);

/// The calls a pull may send; anything else would be a write.
const READS: &[&str] = &[
    "GET /config.json",
    "POST User/LoginAttempt",
    "GET User/GetUserPrefs",
    "GET User/Logout",
    "POST PPVisits/List",
    "POST PPLab/List",
    "POST PPEmbryology/List",
    "POST PPFiles/List",
    "POST PPMessaging/List",
    "POST PPHP/ListInstances",
    "POST PPHP/Instance",
    "POST PPCalendar/List",
    "POST PPFiles/DownloadFile",
    "POST PPLab/DownloadFile",
    "POST PPMessaging/DownloadAttachment",
];

struct H {
    dir: PathBuf,
    keys: Arc<MemoryKeys>,
    stub: Stub,
    _lock: MutexGuard<'static, ()>,
}

impl H {
    fn new(scenario: Scenario) -> H {
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the tests in this file hold LOCK, so no other thread of
        // theirs reads the environment meanwhile.
        unsafe {
            std::env::set_var(SIGN_IN_VAR, format!("{USER}\n{PASSWORD}"));
            std::env::set_var(WRONG_VAR, format!("{USER}\nwrong-password"));
            std::env::remove_var("FERTEMR_PROFILE");
        }
        let dir = std::env::temp_dir().join(format!(
            "fertemr-e2e-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        H {
            dir,
            keys: Arc::new(MemoryKeys::new()),
            stub: Stub::start(scenario),
            _lock: lock,
        }
    }

    fn config(&self) -> PathBuf {
        self.dir.join("config.json")
    }

    /// One command's exit code.
    fn run(&self, args: &[&str]) -> i32 {
        run_in(&self.dir, self.keys.clone(), args)
    }

    fn outcome(&self, args: &[&str]) -> Result<i32, CliError> {
        outcome_in(&self.dir, self.keys.clone(), args)
    }

    fn store(&self) -> SessionStore {
        SessionStore::with_vault(Vault::new(self.keys.clone(), self.dir.join("vault")))
    }

    fn key(&self, profile: &str) -> Key {
        Key {
            profile: self.stored(profile),
            org: format!("127.0.0.1-{}", self.stub.port),
            patient: profile.into(),
        }
    }

    fn config_store(&self) -> ConfigStore {
        let store = ConfigStore::new("fertemr").with_override(Some(self.config()));
        store.with_lock_dir(&self.dir)
    }

    fn profiles(&self) -> Profiles {
        self.config_store().load::<Config>().unwrap().profiles
    }

    fn stored(&self, profile: &str) -> StoredProfile {
        self.profiles().stored(&name(profile)).unwrap()
    }

    /// The vault's entry files.
    fn entries(&self) -> Vec<String> {
        let Ok(files) = std::fs::read_dir(self.dir.join("vault")) else {
            return Vec::new();
        };
        let names = files.map(|f| f.unwrap().file_name().into_string().unwrap());
        let mut names: Vec<String> = names.filter(|f| !f.starts_with('.')).collect();
        names.sort();
        names
    }

    fn settings(&self, profile: &str) -> LoginSettings {
        self.profiles().settings(&name(profile)).unwrap()
    }

    /// Run `args` as another fertemr while the next sign-in or sign-out is
    /// being answered. Its exit code, once it ran.
    fn meanwhile(&self, args: &[&str]) -> mpsc::Receiver<i32> {
        let (tell, code) = mpsc::channel();
        let (dir, keys) = (self.dir.clone(), self.keys.clone());
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        self.stub.meanwhile(move || {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let _ = tell.send(run_in(&dir, keys, &args));
        });
        code
    }

    fn count(&self, entry: &str) -> usize {
        self.stub.log().iter().filter(|l| l.as_str() == entry).count()
    }

    fn signed_in(&self, profile: &str) {
        assert_eq!(self.run(&["profiles", "add", profile]), 0);
        let portal = self.stub.origin();
        assert_eq!(
            self.run(&[
                "auth",
                "login",
                "--profile",
                profile,
                "--portal",
                &portal,
                "--from-env",
                SIGN_IN_VAR
            ]),
            0
        );
    }

    fn writes(&self) -> Vec<String> {
        self.stub
            .log()
            .into_iter()
            .filter(|l| !READS.contains(&l.as_str()))
            .collect()
    }
}

/// One command's exit code, with everything under `dir`.
fn run_in(dir: &Path, keys: Arc<dyn KeyStore>, args: &[&str]) -> i32 {
    outcome_in(dir, keys, args).unwrap_or_else(|e| e.exit_code())
}

fn outcome_in(dir: &Path, keys: Arc<dyn KeyStore>, args: &[&str]) -> Result<i32, CliError> {
    let config = dir.join("config.json").display().to_string();
    let mut full = vec!["fertemr", "-q", "--config", &config];
    full.extend_from_slice(args);
    let cli = Cli::try_parse_from(&full).unwrap_or_else(|e| panic!("{full:?}: {e}"));
    let vault_dir = dir.join("vault");
    let open = move || Ok(open_in(&vault_dir, keys.clone()));
    let env = Env {
        sessions: &open,
        hermetic: true,
        lock_dir: Some(dir.to_path_buf()),
    };
    app::run(&cli, &env)
}

/// The sign-ins in `vault_dir`, with short waits.
fn open_in(vault_dir: &Path, keys: Arc<dyn KeyStore>) -> SessionStore {
    let mut store = SessionStore::with_vault(Vault::new(keys, vault_dir).bound_key_reads(KEY_WAIT));
    store.lock = store.lock.wait_at_most(LOCK_WAIT);
    store
}

fn name(profile: &str) -> ProfileName {
    ProfileName::parse(profile).unwrap()
}

impl Drop for H {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The stream's lines: header, resources, trailer.
fn lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn ids(stream: &[Value], kind: &str) -> Vec<String> {
    stream
        .iter()
        .filter(|r| r["resourceType"] == kind)
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect()
}

fn find<'a>(stream: &'a [Value], kind: &str, id: &str) -> &'a Value {
    stream
        .iter()
        .find(|r| r["resourceType"] == kind && r["id"] == id)
        .unwrap_or_else(|| panic!("no {kind}/{id}"))
}

#[test]
fn sign_in_export_documents_and_sign_out() {
    let h = H::new(Scenario::default());
    h.signed_in("adult1");
    assert_eq!(h.stub.sign_ins(), 1);
    let session = h.store().get(&h.key("adult1")).unwrap().expect("a session is stored");
    assert_eq!(session.patient_id, Some(303));
    assert_eq!(session.full_name.as_deref(), Some("Jane Example"));
    let settings = h.settings("adult1");
    assert_eq!(settings.portal.as_deref(), Some(h.stub.origin().as_str()));
    assert_eq!(settings.clinic.as_deref(), Some("Example Fertility Clinic"));
    assert_eq!(settings.label.as_deref(), Some("adult1"));
    // The device id the sign-in sent is the one the session is bound to.
    assert!(!session.device_id.is_empty());

    assert_eq!(h.run(&["auth", "status", "--check", "--profile", "adult1"]), 0);
    assert_eq!(h.run(&["patients", "list", "--profile", "adult1"]), 0);

    let out = h.dir.join("export");
    let out_s = out.display().to_string();
    assert_eq!(h.run(&["records", "export", "--profile", "adult1", "-o", &out_s]), 0);
    let text = std::fs::read_to_string(out.join("records.ndjson")).unwrap();
    // A value keeps the portal's spelling.
    assert!(text.contains(r#""value":1.50"#), "1.50 was respelled");
    let stream = lines(&out.join("records.ndjson"));
    let header = &stream[0];
    assert_eq!(header["schema"], "records-stream/v1");
    assert_eq!(header["method"], "portal");
    assert_eq!(header["patient"]["id"], "303");
    assert_eq!(header["patient"]["label"], "adult1");
    assert_eq!(header["organization"]["vendor"], "fert");
    let trailer = stream.last().unwrap();
    assert_eq!(trailer["complete"], true, "{trailer}");
    assert_eq!(trailer["skipped"].as_array().unwrap().len(), 0, "{trailer}");

    assert_eq!(ids(&stream, "Patient"), ["303"]);
    assert_eq!(ids(&stream, "Encounter"), ["visit-511", "visit-512", "visit-513"]);
    assert_eq!(find(&stream, "Encounter", "visit-511")["status"], "cancelled");
    assert_eq!(find(&stream, "Encounter", "visit-512")["status"], "finished");
    assert_eq!(find(&stream, "Encounter", "visit-513")["status"], "planned");
    assert_eq!(
        ids(&stream, "Observation"),
        ["lab-7001", "lab-7002", "lab-7003", "embryo-901"]
    );
    assert_eq!(ids(&stream, "DiagnosticReport"), ["lab-order-601", "lab-order-602"]);
    assert_eq!(
        find(&stream, "DiagnosticReport", "lab-order-601")["presentedForm"][0]["url"],
        "Binary/labpdf-801-1"
    );
    assert_eq!(
        find(&stream, "Observation", "lab-7002")["valueQuantity"]["comparator"],
        "<"
    );
    assert_eq!(find(&stream, "Observation", "lab-7003")["valueString"], "Negative");
    assert_eq!(find(&stream, "Observation", "lab-7003")["status"], "preliminary");
    // Drafts stay out; a reply names the message it answers.
    assert_eq!(
        ids(&stream, "Communication"),
        ["msg-1103", "msg-1104", "msg-1102", "msg-1101"]
    );
    assert_eq!(
        find(&stream, "Communication", "msg-1104")["inResponseTo"][0]["reference"],
        "Communication/msg-1103"
    );
    assert_eq!(
        ids(&stream, "DocumentReference"),
        ["file-1001", "file-1002", "att-1201", "att-1202", "calendar"]
    );
    assert_eq!(
        find(&stream, "DocumentReference", "file-1002")["content"][0]["attachment"]["url"],
        "https://example.com/education"
    );
    assert_eq!(
        ids(&stream, "Binary"),
        ["labpdf-801-1", "file-1001", "att-1201", "att-1202", "calendar"]
    );
    // Each Binary right after the resource that names it.
    for (i, r) in stream.iter().enumerate() {
        if r["resourceType"] == "Binary" {
            let before = &stream[i - 1];
            let named = before
                .to_string()
                .contains(&format!("Binary/{}", r["id"].as_str().unwrap()));
            assert!(named, "Binary/{} follows {}", r["id"], before["resourceType"]);
        }
    }
    let form = find(&stream, "QuestionnaireResponse", "form-1301");
    assert_eq!(form["status"], "completed");
    let sections = form["item"][0]["item"].as_array().unwrap();
    assert_eq!(sections.len(), 2, "the unanswered section is left out");
    assert_eq!(sections[1]["item"][0]["answer"][0]["valueString"], "Often");
    assert_eq!(sections[1]["item"][1]["answer"].as_array().unwrap().len(), 3);
    for r in &stream[1..stream.len() - 1] {
        assert_eq!(r["meta"]["source"], "fertemr:portal", "{}", r["id"]);
    }
    // Inbox, Sent and Archive, each asked for as the app asks.
    let folders: Vec<Value> = h
        .stub
        .bodies("PPMessaging/List")
        .iter()
        .map(|b| b["Folder"].clone())
        .collect();
    assert_eq!(folders, ["Inbox", "Sent", "Archive"]);
    assert_eq!(h.stub.bodies("PPMessaging/List")[0]["PageSize"], 1000);

    // Documents: list, one, all.
    assert_eq!(h.run(&["documents", "list", "--profile", "adult1"]), 0);
    let one = h.dir.join("one.pdf").display().to_string();
    assert_eq!(
        h.run(&["documents", "download", "att-1201", "--profile", "adult1", "-o", &one]),
        0
    );
    assert!(std::fs::read(&one).unwrap().starts_with(b"%PDF"));
    assert_eq!(
        h.run(&["documents", "download", "att-1201", "--profile", "adult1", "-o", &one]),
        2,
        "no overwrite"
    );
    let all = h.dir.join("all");
    let all_s = all.display().to_string();
    assert_eq!(
        h.run(&["documents", "download", "--all", "--profile", "adult1", "-o", &all_s]),
        0
    );
    let mut saved: Vec<String> = std::fs::read_dir(&all)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    saved.sort();
    assert_eq!(
        saved,
        [
            "Example consent.pdf",
            "Example letter.pdf",
            "Example report.pdf",
            "Example summary.pdf"
        ]
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(all.join("Example consent.pdf"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "a saved document is owner-only");
    }
    // Again into the same folder: each file is already there, so nothing is
    // saved twice.
    assert_eq!(
        h.run(&["documents", "download", "--all", "--profile", "adult1", "-o", &all_s]),
        0
    );
    assert_eq!(
        std::fs::read_dir(&all).unwrap().count(),
        4,
        "a repeat saves no second copy"
    );
    // A different file holding a document's name leaves it saved beside it.
    std::fs::write(all.join("Example consent.pdf"), b"%PDF-1.4 another file").unwrap();
    assert_eq!(
        h.run(&["documents", "download", "--all", "--profile", "adult1", "-o", &all_s]),
        0
    );
    assert!(all.join("file-1001_Example consent.pdf").exists());
    assert_eq!(std::fs::read_dir(&all).unwrap().count(), 5);
    assert_eq!(
        h.run(&["documents", "download", "file-9", "--profile", "adult1", "-o", &one]),
        4
    );
    assert_eq!(
        h.run(&["documents", "list", "--profile", "adult1", "--since", "2025-02-30"]),
        2,
        "a day the month does not have"
    );

    // The passthrough reads, and refuses what is not a read before sending.
    assert_eq!(h.run(&["api", "PPLab/List", "--profile", "adult1"]), 0);
    let before = h.stub.log().len();
    assert_eq!(h.run(&["api", "PPMessaging/SetReadStatus", "--profile", "adult1"]), 2);
    assert_eq!(h.run(&["api", "PPFiles/DownloadFile", "--profile", "adult1"]), 2);
    assert_eq!(
        h.run(&["api", "PPLab/List", "--data", "not json", "--profile", "adult1"]),
        2
    );
    assert_eq!(h.stub.log().len(), before, "a refused passthrough sends nothing");
    assert_eq!(
        h.writes(),
        Vec::<String>::new(),
        "fertemr sent something other than a read"
    );

    // A second sign-in needs --overwrite and sends nothing without it.
    let portal = h.stub.origin();
    assert_eq!(
        h.run(&["auth", "login", "--profile", "adult1", "--from-env", SIGN_IN_VAR]),
        2
    );
    assert_eq!(h.stub.sign_ins(), 1);
    assert_eq!(
        h.run(&[
            "auth",
            "login",
            "--profile",
            "adult1",
            "--from-env",
            SIGN_IN_VAR,
            "--overwrite"
        ]),
        0
    );
    assert_eq!(h.stub.sign_ins(), 2);
    let again = h.store().get(&h.key("adult1")).unwrap().unwrap();
    assert_eq!(again.device_id, session.device_id, "the device id stays the profile's");
    // Another portal is another profile.
    assert_eq!(
        h.run(&[
            "auth",
            "login",
            "--profile",
            "adult1",
            "--portal",
            "someclinic",
            "--from-env",
            SIGN_IN_VAR,
            "--overwrite"
        ]),
        2
    );
    let _ = portal;

    // Sign-out ends the session at the portal and in the vault.
    assert_eq!(h.run(&["auth", "logout", "--profile", "adult1"]), 0);
    assert!(!h.stub.holds_session());
    assert!(h.store().get(&h.key("adult1")).unwrap().is_none());
    assert_eq!(h.run(&["records", "export", "--profile", "adult1", "-o", &out_s]), 3);
    assert_eq!(h.run(&["auth", "status", "--profile", "adult1"]), 0);
}

#[test]
fn since_leaves_out_what_is_dated_before() {
    let h = H::new(Scenario::default());
    h.signed_in("adult1");
    let out = h.dir.join("since");
    let out_s = out.display().to_string();
    assert_eq!(
        h.run(&[
            "records",
            "export",
            "--profile",
            "adult1",
            "--since",
            "2025-01-01",
            "-o",
            &out_s
        ]),
        0
    );
    let stream = lines(&out.join("records.ndjson"));
    assert_eq!(stream[0]["since"], "2025-01-01");
    assert!(stream[0]["since_unbounded"]
        .as_array()
        .unwrap()
        .contains(&"Observation".into()));
    assert_eq!(ids(&stream, "DiagnosticReport"), ["lab-order-601"]);
    assert_eq!(ids(&stream, "Communication"), ["msg-1103", "msg-1104", "msg-1102"]);
    // Undated embryology stays in.
    assert!(ids(&stream, "Observation").contains(&"embryo-901".to_string()));
    assert_eq!(
        h.run(&[
            "records",
            "export",
            "--profile",
            "adult1",
            "--since",
            "2025-13-01",
            "-o",
            &out_s
        ]),
        2
    );
}

#[test]
fn a_session_the_portal_ends_mid_export_ends_the_stream_incomplete() {
    let h = H::new(Scenario {
        expire_after: Some(3),
        ..Scenario::default()
    });
    h.signed_in("adult1");
    let out = h.dir.join("cut");
    let out_s = out.display().to_string();
    assert_eq!(h.run(&["records", "export", "--profile", "adult1", "-o", &out_s]), 3);
    assert!(!out.join("records.ndjson").exists());
    let stream = lines(&out.join("records.incomplete.ndjson"));
    let trailer = stream.last().unwrap();
    assert_eq!(trailer["complete"], false);
    assert_eq!(trailer["error"]["code"], "auth");
    assert_eq!(trailer["error"]["exit_code"], 3);
}

#[test]
fn what_the_portal_does_not_serve_is_a_skip() {
    let h = H::new(Scenario {
        forms_offered: false,
        visits_fail: true,
        bad_pdf: true,
        calendar: false,
        ..Scenario::default()
    });
    h.signed_in("adult1");
    let out = h.dir.join("skips");
    let out_s = out.display().to_string();
    assert_eq!(h.run(&["records", "export", "--profile", "adult1", "-o", &out_s]), 0);
    let stream = lines(&out.join("records.ndjson"));
    let trailer = stream.last().unwrap();
    assert_eq!(trailer["complete"], true);
    let skips: Vec<(String, String)> = trailer["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["code"].as_str().unwrap().to_string(),
                s["search"]
                    .as_str()
                    .or(s["id"].as_str())
                    .unwrap_or_default()
                    .to_string(),
            )
        })
        .collect();
    assert!(
        skips.contains(&("unsupported".into(), "PPHP/ListInstances".into())),
        "{skips:?}"
    );
    assert!(
        skips.contains(&("upstream".into(), "PPVisits/List".into())),
        "{skips:?}"
    );
    assert!(
        skips.contains(&("verify_failed".into(), "lab-order-601".into())),
        "{skips:?}"
    );
    // The report stays, without the file that did not verify.
    let report = find(&stream, "DiagnosticReport", "lab-order-601");
    assert!(report.get("presentedForm").is_none());
    assert!(!ids(&stream, "Binary").contains(&"labpdf-801-1".to_string()));
    assert!(ids(&stream, "QuestionnaireResponse").is_empty());
    assert!(ids(&stream, "Encounter").is_empty());
    assert!(!ids(&stream, "DocumentReference").contains(&"calendar".to_string()));
    // documents list says what it could not read and lists the rest.
    assert_eq!(h.run(&["documents", "list", "--profile", "adult1"]), 0);
}

#[test]
fn a_refused_sign_in_stores_nothing_and_is_sent_once() {
    let h = H::new(Scenario::default());
    assert_eq!(h.run(&["profiles", "add", "adult2"]), 0);
    let portal = h.stub.origin();
    assert_eq!(
        h.run(&[
            "auth",
            "login",
            "--profile",
            "adult2",
            "--portal",
            &portal,
            "--from-env",
            WRONG_VAR
        ]),
        3
    );
    let attempts = h.stub.log().iter().filter(|l| l.ends_with("User/LoginAttempt")).count();
    assert_eq!(attempts, 1, "a refused sign-in is not retried");
    assert!(h.store().get(&h.key("adult2")).unwrap().is_none());
    assert_eq!(
        h.settings("adult2").portal,
        None,
        "nothing is kept of a refused sign-in"
    );
    // No session: every reading command is exit 3, before any request.
    let before = h.stub.log().len();
    for cmd in [
        &["patients", "list"][..],
        &["records", "export", "--ndjson"],
        &["documents", "list"],
        &["api", "PPLab/List"],
    ] {
        let mut args = cmd.to_vec();
        args.extend(["--profile", "adult2"]);
        assert_eq!(h.run(&args), 3, "{cmd:?}");
    }
    assert_eq!(h.stub.log().len(), before);
}

#[test]
fn a_portal_that_is_not_one_gets_no_sign_in() {
    let h = H::new(Scenario {
        no_config: true,
        ..Scenario::default()
    });
    assert_eq!(h.run(&["profiles", "add", "adult1"]), 0);
    let portal = h.stub.origin();
    let login = [
        "auth",
        "login",
        "--profile",
        "adult1",
        "--portal",
        &portal,
        "--from-env",
        SIGN_IN_VAR,
    ];
    assert_eq!(h.run(&login), 4);
    assert_eq!(h.run(&["orgs", "show", &portal]), 4);
    // The lock is one harness's at a time.
    drop(h);

    let h = H::new(Scenario {
        api_base: Some("https://api.example.com".into()),
        ..Scenario::default()
    });
    assert_eq!(h.run(&["profiles", "add", "adult1"]), 0);
    let portal = h.stub.origin();
    let login = [
        "auth",
        "login",
        "--profile",
        "adult1",
        "--portal",
        &portal,
        "--from-env",
        SIGN_IN_VAR,
    ];
    assert_eq!(h.run(&login), 5);
    assert_eq!(h.stub.sign_ins(), 0);
    assert!(!h.stub.log().iter().any(|l| l.ends_with("LoginAttempt")));
}

#[test]
fn a_session_the_portal_dropped_reads_as_signed_out() {
    let h = H::new(Scenario::default());
    h.signed_in("adult1");
    h.stub.end_session();
    // status --check answers, exit 0, and says the session is not valid.
    assert_eq!(h.run(&["auth", "status", "--check", "--profile", "adult1"]), 0);
    assert_eq!(h.run(&["documents", "list", "--profile", "adult1"]), 3);
    let out = h.dir.join("gone").display().to_string();
    assert_eq!(h.run(&["records", "export", "--profile", "adult1", "-o", &out]), 3);
    // Signing out a session the portal already ended: the portal says so,
    // which is signed out, and the session goes.
    let session = h.store().get(&h.key("adult1")).unwrap().unwrap();
    let api = fertemr::portal::Api::new(&session.api_base).unwrap();
    assert!(api.sign_out(&session.device()).is_ok());
    assert_eq!(h.run(&["auth", "logout", "--profile", "adult1"]), 0);
    assert!(h.store().get(&h.key("adult1")).unwrap().is_none());
}

#[test]
fn a_sign_out_the_portal_fails_still_removes_the_session() {
    let h = H::new(Scenario {
        logout_fails: true,
        ..Scenario::default()
    });
    h.signed_in("adult1");
    let session = h.store().get(&h.key("adult1")).unwrap().unwrap();
    let api = fertemr::portal::Api::new(&session.api_base).unwrap();
    let e = api.sign_out(&session.device()).unwrap_err();
    assert_eq!(e.exit_code(), 5, "an error of the portal's is not a sign-out");
    assert_eq!(h.run(&["auth", "logout", "--profile", "adult1"]), 0);
    assert!(h.store().get(&h.key("adult1")).unwrap().is_none());
    assert!(h.stub.holds_session(), "the portal was not told");
}

/// `auth reset`'s document is the family's `auth-reset/v1`: `entries_removed`,
/// with `sessions_removed` kept for this version (deprecated),
/// `ended_at_provider`, and the command to sign in again, which its text says
/// too.
#[test]
fn a_reset_says_the_shared_fields() {
    let h = H::new(Scenario::default());
    h.signed_in("adult1");
    let stored = h.entries().len();
    assert!(stored > 0);
    let v = fertemr::auth::reset_done(&h.store()).unwrap();
    assert_eq!(v["schema"], "auth-reset/v1", "{v}");
    assert_eq!(v["entries_removed"], stored, "{v}");
    assert_eq!(v["sessions_removed"], v["entries_removed"], "{v}");
    assert_eq!(v["ended_at_provider"], false, "{v}");
    let remedy = "sign in again: `fertemr auth login --browser --profile <NAME>`";
    assert_eq!(v["remedy"], remedy, "{v}");
    assert!(h.entries().is_empty());
    assert_eq!(
        fertemr::auth::reset_text(&v),
        format!("reset: {stored} stored session(s) and the vault's key removed; no portal was told, so each session stays live there until it ends by itself; {remedy}")
    );
}

/// `auth key` returns its report's exit code through `run`: 0 for the key, 1
/// for a vault whose key is gone. It takes no `--profile`.
#[test]
fn auth_key_returns_its_code_through_run() {
    let h = H::new(Scenario::default());
    h.signed_in("adult1");
    assert_eq!(h.outcome(&["auth", "key", "--no-dialog"]).unwrap(), 0);
    let lost: Arc<dyn KeyStore> = Arc::new(MemoryKeys::new());
    let code = outcome_in(&h.dir, lost, &["auth", "key", "--no-dialog"]);
    assert_eq!(code.unwrap(), 1);
    let e = h.outcome(&["auth", "key", "--profile", "adult1"]).unwrap_err();
    assert_eq!(e.exit_code(), 2, "{e}");
    assert!(e.to_string().contains("--profile"), "{e}");
}

#[test]
fn profiles_and_reset() {
    let h = H::new(Scenario::default());
    h.signed_in("adult1");
    assert_eq!(h.run(&["profiles", "add", "adult2"]), 0);
    assert_eq!(h.run(&["profiles", "list"]), 0);
    assert_eq!(h.run(&["orgs", "list"]), 0);
    // No profile, or one not configured: exit 2.
    assert_eq!(h.run(&["patients", "list"]), 2);
    assert_eq!(h.run(&["patients", "list", "--profile", "adult9"]), 2);
    // A command that needs no sign-in takes no --profile.
    assert_eq!(h.run(&["profiles", "list", "--profile", "adult1"]), 2);
    assert_eq!(h.run(&["profiles", "remove", "adult1", "--force"]), 0);
    assert!(h.entries().is_empty());
    assert_eq!(h.run(&["profiles", "remove", "adult1", "--force"]), 2);
    assert_eq!(h.run(&["profiles", "add", "adult2"]), 2);
    h.signed_in("adult3");
    assert_eq!(h.run(&["auth", "reset", "--force"]), 0);
    assert!(h.store().get(&h.key("adult3")).unwrap().is_none());
}

/// The current user comes in the portal's envelope: a live session reads as
/// valid and names the patient, and one the portal ended reads as signed out.
#[test]
fn the_current_user_read_tells_a_live_session_from_an_ended_one() {
    let h = H::new(Scenario::default());
    h.signed_in("adult1");
    let session = h.store().get(&h.key("adult1")).unwrap().unwrap();
    let api = fertemr::portal::Api::new(&session.api_base).unwrap();
    let user = api.current_user(&session.device()).unwrap();
    assert_eq!(user.pt_id, Some(303));
    h.stub.end_session();
    assert!(api.current_user(&session.device()).unwrap_err().is_auth());
}

const LOGOUT: &str = "GET User/Logout";

/// `auth login` of `profile` at the stub.
fn login<'a>(profile: &'a str, portal: &'a str) -> Vec<&'a str> {
    vec![
        "auth",
        "login",
        "--profile",
        profile,
        "--portal",
        portal,
        "--from-env",
        SIGN_IN_VAR,
    ]
}

/// What v0.1.2 wrote (`fixtures/written-by-v0.1.2.json`) is read with no
/// sign-in and no new key, and a rename moves none of it. The config keeps
/// the shape v0.1.2 reads until then.
#[test]
fn what_v0_1_2_stored_works_without_a_new_sign_in() {
    let h = H::new(Scenario::default());
    let old: Value = serde_json::from_str(include_str!("fixtures/written-by-v0.1.2.json")).unwrap();
    std::fs::write(h.config(), old["config"].to_string()).unwrap();
    std::fs::create_dir_all(h.dir.join("vault")).unwrap();
    for (file, sealed) in old["vault"].as_object().unwrap() {
        let bytes = STANDARD.decode(sealed.as_str().unwrap()).unwrap();
        std::fs::write(h.dir.join("vault").join(file), bytes).unwrap();
    }
    let key = Secret::new(old["vault_key"].as_str().unwrap());
    h.keys.set("vault-key", &key).unwrap();
    let files = h.entries();
    assert_eq!(files.len(), 2);
    let patient = |profile: &str| {
        let key = h.settings(profile).key(&h.stored(profile)).unwrap();
        h.store().get(&key).unwrap().and_then(|s| s.patient_id)
    };

    // Neither needs a request: the session carries the patient.
    assert_eq!(h.run(&["patients", "list", "--profile", "adult1"]), 0);
    assert_eq!(h.run(&["auth", "status", "--profile", "adult2"]), 0);
    assert_eq!((patient("adult1"), patient("adult2")), (Some(301), Some(302)));
    assert_eq!(h.settings("adult1").label.as_deref(), Some("kid1"));
    let config = || std::fs::read_to_string(h.config()).unwrap();
    assert!(!config().contains(NEWER_KEY) && !config().contains("storage_name"));

    // adult2's label was its name's default, and stays.
    assert_eq!(h.run(&["profiles", "rename", "adult2", "home"]), 0);
    assert_eq!(h.run(&["patients", "list", "--profile", "home"]), 0);
    assert_eq!(patient("home"), Some(302));
    assert_eq!(h.entries(), files);
    assert_eq!(h.keys.writes(), 1, "the key stays the one v0.1.2 made");
    assert!(config().contains(NEWER_KEY));

    assert_eq!(h.run(&["profiles", "remove", "home", "--force"]), 0);
    assert_eq!(h.entries().len(), 1);
    assert_eq!(patient("adult1"), Some(301));
}

/// A rename is one config write; a profile removed and added again starts
/// signed out, and what a removal outside fertemr left is listed and
/// removed by its storage name.
#[test]
fn a_profile_keeps_its_session_through_a_rename_and_no_later_one_finds_it() {
    let h = H::new(Scenario::default());
    h.signed_in("adult1");
    let first = h.key("adult1");
    assert!(first.to_string().starts_with("adult1."), "{first}");
    assert_eq!(h.run(&["profiles", "rename", "adult1", "home"]), 0);
    assert_eq!(h.run(&["documents", "list", "--profile", "home"]), 0);
    assert_eq!(h.run(&["documents", "list", "--profile", "adult1"]), 2);
    assert_eq!(h.run(&["profiles", "rename", "home", "adult1"]), 0);

    let again = |c: &mut Config| {
        assert!(c.profiles.remove(&name("adult1")) && c.profiles.add(name("adult1")));
        Ok(())
    };
    h.config_store().update(again).unwrap();
    let portal = h.stub.origin();
    assert_eq!(h.run(&["patients", "list", "--profile", "adult1"]), 3);
    assert_eq!(h.run(&login("adult1", &portal)), 0);
    assert_eq!(h.entries().len(), 2);
    let left = first.profile.storage().as_str();
    assert_eq!(h.run(&["profiles", "leftovers"]), 0);
    assert_eq!(h.run(&["profiles", "leftovers", "--remove", left, "--force"]), 0);
    assert!(h.store().get(&first).unwrap().is_none());
    assert_eq!(h.run(&["patients", "list", "--profile", "adult1"]), 0);
}

/// A sign-in that ends after its profile was removed stores nothing, added
/// again under the name or not. One whose profile was renamed stores for it.
#[test]
fn a_sign_in_stores_only_for_the_profile_it_started_for() {
    let h = H::new(Scenario::default());
    let portal = h.stub.origin();
    for added_again in [false, true] {
        assert_eq!(h.run(&["profiles", "add", "adult1"]), 0);
        let config = h.config_store();
        h.stub.meanwhile(move || {
            let gone = |c: &mut Config| {
                assert!(c.profiles.remove(&name("adult1")));
                Ok(added_again && c.profiles.add(name("adult1")))
            };
            config.update(gone).unwrap();
        });
        assert_eq!(h.run(&login("adult1", &portal)), 1, "added again: {added_again}");
        assert!(h.entries().is_empty());
    }
    assert_eq!(h.settings("adult1").portal, None, "nor any settings");

    let config = h.config_store();
    h.stub.meanwhile(move || {
        let renamed = |c: &mut Config| c.profiles.rename(&name("adult1"), &name("home"));
        config.update(renamed).unwrap();
    });
    assert_eq!(h.run(&login("adult1", &portal)), 0);
    assert_eq!(h.settings("home").portal, Some(portal.clone()));
    assert_eq!(h.run(&["patients", "list", "--profile", "home"]), 0);
}

/// Two sign-ins of one profile that overlap, under different labels: the
/// first to finish is kept and the other refused, so the settings name every
/// entry and a removal leaves none.
#[test]
fn overlapping_sign_ins_leave_one_entry() {
    let h = H::new(Scenario::default());
    let portal = h.stub.origin();
    assert_eq!(h.run(&["profiles", "add", "adult1"]), 0);
    let second = h.meanwhile(&[&login("adult1", &portal)[..], &["--label", "kid2"]].concat());
    let first = [&login("adult1", &portal)[..], &["--label", "kid1"]].concat();
    assert_eq!((h.run(&first), second.try_recv()), (2, Ok(0)));
    assert_eq!(h.stub.sign_ins(), 2);
    assert_eq!(h.entries().len(), 1);
    assert_eq!(h.settings("adult1").label.as_deref(), Some("kid2"));
    assert_eq!(h.run(&["patients", "list", "--profile", "adult1"]), 0);
    assert_eq!(h.run(&["auth", "logout", "--profile", "adult1"]), 0);
    assert!(h.entries().is_empty());
}

/// With the vault's key lost, `auth logout` and `profiles remove` still find
/// the session by the profile's settings and delete it. The portal cannot be
/// told.
#[test]
fn a_profile_goes_without_the_vaults_key() {
    let h = H::new(Scenario::default());
    for profile in ["adult1", "adult2"] {
        h.signed_in(profile);
    }
    h.keys.forget();
    assert_eq!(h.run(&["profiles", "remove", "adult1", "--force"]), 0);
    assert_eq!(h.entries().len(), 1);
    assert_eq!(h.run(&["auth", "logout", "--profile", "adult2"]), 0);
    assert!(h.entries().is_empty());
    let left: Vec<String> = h.profiles().names().map(|n| n.to_string()).collect();
    assert_eq!(left, ["adult2"]);
    assert_eq!(h.count(LOGOUT), 0);
}

/// `profiles remove` signs out at the portal, as `auth logout` does, and goes
/// through when the portal does not answer it.
#[test]
fn a_removal_signs_out_at_the_portal() {
    for logout_fails in [false, true] {
        let h = H::new(Scenario {
            logout_fails,
            ..Scenario::default()
        });
        h.signed_in("adult1");
        assert_eq!(h.run(&["profiles", "remove", "adult1", "--force"]), 0);
        assert_eq!(h.count(LOGOUT), 1);
        assert_eq!(h.stub.holds_session(), logout_fails);
        assert!(h.entries().is_empty());
    }
}

/// A session that another sign-in stores while a sign-out or a removal waits
/// for the refresh lock is taken and ended too, under whatever label.
#[test]
fn a_sign_out_takes_a_session_stored_while_it_waits() {
    for command in [
        &["auth", "logout", "--profile", "adult1"][..],
        &["profiles", "remove", "adult1", "--force"],
    ] {
        let h = H::new(Scenario::default());
        h.signed_in("adult1");
        let (store, key) = (h.store(), h.key("adult1"));
        let mut session = store.get(&key).unwrap().unwrap();
        session.session_id = Secret::new("dummy-second-session");
        let mut other = h.key("adult1");
        other.patient = "kid2".into();
        let code = std::thread::scope(|s| {
            let held = store.lock.hold(|| {
                let (dir, keys) = (h.dir.clone(), h.keys.clone());
                let ending = s.spawn(move || run_in(&dir, keys, command));
                let started = std::time::Instant::now();
                while store.contains(&key)? {
                    assert!(started.elapsed().as_secs() < 10, "nothing was removed");
                    std::thread::sleep(Duration::from_millis(5));
                }
                // What a sign-in that waited for this lock before it stores.
                h.config_store().update(|c: &mut Config| {
                    let mut now: LoginSettings = c.profiles.settings(&name("adult1"))?;
                    now.label = Some("kid2".into());
                    c.profiles.set_settings(&name("adult1"), &now)
                })?;
                store.put(&other, &session)?;
                Ok(ending)
            });
            held.unwrap().join().unwrap()
        });
        assert_eq!(code, 0, "{command:?}");
        assert!(h.entries().is_empty());
        assert_eq!(h.count(LOGOUT), 2, "{command:?}");
    }
}

/// A sign-in that finishes while a sign-out, or a removal, signs the one before
/// out: it is taken with the lock held and signed out too. The first is still
/// stored then, and its profile configured, so an interrupted command can be
/// run again.
#[test]
fn a_session_stored_during_a_sign_out_is_signed_out_too() {
    for command in [
        &["auth", "logout", "--profile", "adult1"][..],
        &["profiles", "remove", "adult1", "--force"],
    ] {
        let h = H::new(Scenario::default());
        h.signed_in("adult1");
        let (tell, kept) = mpsc::channel();
        let (store, key, config) = (h.store(), h.key("adult1"), h.config_store());
        h.stub.meanwhile(move || {
            let configured = config.load::<Config>().unwrap().profiles.contains(&name("adult1"));
            let _ = tell.send((store.contains(&key).unwrap(), configured));
        });
        assert_eq!(h.run(command), 0);
        assert_eq!(kept.try_recv(), Ok((true, true)), "{command:?}");
        // The harness holds a lock that the next one takes.
        drop(h);

        let h = H::new(Scenario::default());
        h.signed_in("adult1");
        let portal = h.stub.origin();
        let again = [&login("adult1", &portal)[..], &["--overwrite"]].concat();
        let sign_in = h.meanwhile(&again);
        assert_eq!(h.run(command), 0);
        assert_eq!(sign_in.try_recv(), Ok(0), "{command:?}");
        assert!(h.entries().is_empty(), "{command:?}");
        // Each has an id of its own, so each is a sign-out of its own.
        assert_eq!((h.stub.sign_ins(), h.count(LOGOUT)), (2, 2), "{command:?}");
        assert!(!h.stub.holds_session(), "{command:?}");
    }
}

/// The label is part of the session's entry: it changes only with no session
/// stored, so no entry is left that the settings do not name.
#[test]
fn a_label_changes_after_a_sign_out_only() {
    let h = H::new(Scenario::default());
    h.signed_in("adult1");
    let portal = h.stub.origin();
    let mut relabel = login("adult1", &portal);
    relabel.extend(["--label", "kid1", "--overwrite"]);
    assert_eq!(h.run(&relabel), 2);
    assert_eq!(h.stub.sign_ins(), 1);
    assert_eq!(h.run(&["auth", "logout", "--profile", "adult1"]), 0);
    assert_eq!(h.run(&relabel), 0);
    assert_eq!(h.settings("adult1").label.as_deref(), Some("kid1"));
    assert_eq!(h.run(&["profiles", "remove", "adult1", "--force"]), 0);
    assert!(h.entries().is_empty());
}

/// A keychain that holds the vault's key and does not give it: the read fails
/// as it does when the person denies the dialog, or it hangs on a dialog that
/// nobody answers.
struct Refuses {
    keys: Arc<MemoryKeys>,
    denial: Option<fn() -> CliError>,
}

impl KeyStore for Refuses {
    fn get(&self, account: &str) -> Result<Option<Secret>, CliError> {
        if let Some(denial) = self.denial {
            return Err(denial());
        }
        std::thread::sleep(KEY_WAIT * 3);
        self.keys.get(account)
    }
    fn set(&self, account: &str, value: &Secret) -> Result<(), CliError> {
        self.keys.set(account, value)
    }
    fn delete(&self, account: &str) -> Result<bool, CliError> {
        self.keys.delete(account)
    }
}

/// A key that is refused or out of reach is not a lost one: a sign-out stops
/// with nothing deleted and the portal not asked, and so do a new sign-in and
/// either removal.
#[test]
fn a_keychain_that_refuses_stops_a_removal_with_nothing_changed() {
    let h = H::new(Scenario::default());
    for profile in ["adult1", "adult2"] {
        h.signed_in(profile);
    }
    let left = h.stored("adult2").storage().to_string();
    let gone = |c: &mut Config| Ok(c.profiles.remove(&name("adult2")));
    assert!(h.config_store().update(gone).unwrap());
    let portal = h.stub.origin();
    let again = [&login("adult1", &portal)[..], &["--overwrite"]].concat();
    // adult3 has none, beside adult1's: it could not be stored either.
    assert_eq!(h.run(&["profiles", "add", "adult3"]), 0);
    let new = login("adult3", &portal);
    let logout = vec!["auth", "logout", "--profile", "adult1"];
    let leftover = vec!["profiles", "leftovers", "--remove", &left, "--force"];
    let remove = vec!["profiles", "remove", "adult1", "--force"];
    // As cli-common's own stand-in refuses (`MemoryKeys::refuse`): denied
    // (exit 1) and refused by macOS (exit 3), both `key_not_read`; then a
    // dialog nobody answers past fertemr's wait (exit 3), and a keychain out
    // of reach (exit 5).
    let unanswered: Arc<dyn KeyStore> = Arc::new(Refuses {
        keys: h.keys.clone(),
        denial: None,
    });
    let refusals = [
        (1, Some(Refusal::Denied), h.keys.clone() as Arc<dyn KeyStore>),
        (3, Some(Refusal::Refused), h.keys.clone()),
        (3, None, unanswered),
        (5, None, h.keys.clone()),
    ];
    let state = || (h.entries(), std::fs::read(h.config()).unwrap(), h.stub.log().len());
    let before = state();
    for (code, refusal, keys) in refusals {
        match (code, refusal) {
            (5, _) => h.keys.cut_off(),
            (_, Some(how)) => h.keys.refuse(how),
            _ => {}
        }
        for command in [&again, &new, &logout, &leftover, &remove] {
            let e = outcome_in(&h.dir, keys.clone(), command).unwrap_err();
            assert_eq!(e.exit_code(), code, "{command:?}: {e}");
            if code < 5 && command != &logout {
                assert_eq!(e.reason(), Some(Reason::KeyNotRead), "{command:?}: {e}");
            }
            assert_eq!(state(), before, "{code} {command:?}");
        }
        h.keys.reconnect();
    }
    let told = h.count(LOGOUT);
    assert_eq!((h.run(&leftover), h.run(&remove)), (0, 0));
    assert_eq!(h.count(LOGOUT), told + 2);
    assert!(h.entries().is_empty());
}

/// A stored session that is damaged (it does not decrypt into a session) is
/// lost, not refused: `auth status` names it, and `auth logout` deletes it
/// without telling the portal, since it cannot be read to tell.
#[test]
fn a_damaged_session_is_lost_not_refused() {
    use fertemr::session::Held;
    let h = H::new(Scenario::default());
    h.signed_in("adult1");
    let key = h.key("adult1");
    Vault::new(h.keys.clone(), h.dir.join("vault"))
        .put(&key.to_string(), &Secret::new("not a session"))
        .unwrap();
    match h.store().held(&key) {
        Ok(Held::Lost(e)) => assert_eq!(e.reason(), Some(Reason::CredentialUnreadable), "{e}"),
        Ok(_) => panic!("a damaged entry read as something else"),
        Err(e) => panic!("a damaged entry is an error: {e}"),
    }
    assert_eq!(h.run(&["auth", "status", "--profile", "adult1"]), 0);
    let told = h.count(LOGOUT);
    assert_eq!(h.run(&["auth", "logout", "--profile", "adult1"]), 0);
    assert!(h.entries().is_empty());
    assert_eq!(h.count(LOGOUT), told, "the portal was told");
}

/// A command that cannot ask says so before it reads anything: no dialog, no
/// request, nothing changed.
#[test]
fn a_run_that_cannot_ask_reads_no_key() {
    let h = H::new(Scenario::default());
    h.signed_in("adult1");
    let keys: Arc<dyn KeyStore> = Arc::new(Refuses {
        keys: h.keys.clone(),
        denial: Some(|| panic!("the keychain was read")),
    });
    let before = (h.entries(), h.stub.log().len());
    // `--json` never asks, at a terminal too.
    for command in [
        &["--json", "auth", "reset"][..],
        &["--json", "profiles", "remove", "adult1"],
        &["--json", "profiles", "leftovers", "--remove", "adult9"],
    ] {
        assert_eq!(run_in(&h.dir, keys.clone(), command), 6, "{command:?}");
    }
    assert_eq!((h.entries(), h.stub.log().len()), before);
}

/// With the vault's key lost nothing can be stored: a sign-in stops before it
/// sends anything, for a profile that has none beside another's too. Each
/// command that needs the key names `auth reset`.
#[test]
fn a_lost_key_stops_a_sign_in_and_names_the_way_out() {
    let h = H::new(Scenario::default());
    let portal = h.stub.origin();
    h.signed_in("adult1");
    assert_eq!(h.run(&["profiles", "add", "adult3"]), 0);
    h.keys.forget();
    let before = (h.entries(), h.stub.log().len());
    for command in [
        &login("adult1", &portal)[..],
        &login("adult3", &portal),
        &["profiles", "leftovers"],
        &["profiles", "leftovers", "--remove", "adult9", "--force"],
    ] {
        let e = h.outcome(command).unwrap_err();
        assert_eq!(e.exit_code(), 1, "{command:?}: {e}");
        assert!(
            e.remedy().unwrap().starts_with("fertemr auth reset"),
            "{command:?}: {e}"
        );
        assert_eq!((h.entries(), h.stub.log().len()), before, "{command:?}");
    }
}

/// The refresh lock is not had in time, and another sign-in was stored while
/// the first was being ended. The delete has gone through all the same, so both
/// are ended before the error, which says to run it again. That finishes it.
#[test]
fn a_removal_without_the_lock_ends_what_it_deleted() {
    for command in [
        &["auth", "logout", "--profile", "adult1"][..],
        &["profiles", "remove", "adult1", "--force"],
    ] {
        let h = H::new(Scenario::default());
        h.signed_in("adult1");
        let (store, key) = (h.store(), h.key("adult1"));
        let mut second = store.get(&key).unwrap().unwrap();
        second.session_id = Secret::new("dummy-second-session");
        h.stub.meanwhile(move || store.put(&key, &second).unwrap());
        let held = h.store().lock.hold(|| Ok(h.outcome(command)));
        let e = held.unwrap().unwrap_err();
        assert_eq!(e.exit_code(), 5, "{command:?}: {e}");
        assert!(h.entries().is_empty(), "{command:?}");
        assert_eq!(h.count(LOGOUT), 2, "{command:?}");
        assert_eq!(h.profiles().names().count(), 1, "{command:?}");
        assert_eq!(h.run(command), 0, "{command:?}");
    }
}
