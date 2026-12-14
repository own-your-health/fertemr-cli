//! The installed binary's surface: help, exit codes, the error document,
//! `info`, completions. Offline and hermetic: each test has its own config
//! folder, `FERTEMR_KEYCHAIN_SERVICE` names a keychain service that holds
//! nothing, and nothing is ever stored, so no keychain item is read.

mod common;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use assert_cmd::Command;
use common::{Scenario, Stub, USER};
use predicates::prelude::*;
use serde_json::Value;

static N: AtomicUsize = AtomicUsize::new(0);

struct T {
    dir: PathBuf,
}

impl T {
    fn new() -> T {
        let dir = std::env::temp_dir().join(format!(
            "fertemr-surface-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        T { dir }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::cargo_bin("fertemr").unwrap();
        c.env("FERTEMR_KEYCHAIN_SERVICE", "piekstra.fertemr.hermetic-tests")
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env("XDG_DATA_HOME", self.dir.join("data"))
            .env("HOME", self.dir.join("home"))
            .env_remove("FERTEMR_PROFILE")
            .arg("--config")
            .arg(self.dir.join("config.json"));
        c
    }

    fn json(&self, args: &[&str]) -> (i32, Value) {
        let out = self.cmd().args(args).arg("--json").output().unwrap();
        let v = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        (out.status.code().unwrap_or(-1), v)
    }
}

impl Drop for T {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn every_command_has_help() {
    let t = T::new();
    for c in [
        &[][..],
        &["auth"],
        &["auth", "login"],
        &["auth", "status"],
        &["auth", "logout"],
        &["auth", "reset"],
        &["profiles"],
        &["profiles", "list"],
        &["profiles", "add"],
        &["profiles", "rename"],
        &["profiles", "remove"],
        &["profiles", "leftovers"],
        &["orgs", "list"],
        &["orgs", "show"],
        &["patients", "list"],
        &["records", "export"],
        &["documents", "list"],
        &["documents", "download"],
        &["api"],
        &["self-update"],
        &["completions"],
        &["info"],
    ] {
        t.cmd().args(c).arg("--help").assert().success();
    }
    t.cmd()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::starts_with("fertemr "));
}

#[test]
fn info_names_the_profiles_and_the_login() {
    let t = T::new();
    let (code, v) = t.json(&["info"]);
    assert_eq!(code, 0);
    assert_eq!(v["schema"], "cli-info/v1");
    assert_eq!(v["name"], "fertemr");
    let text = v.to_string();
    for want in [
        "health-records/v1",
        "documents/v1",
        "login-profiles",
        "auth-status-check",
    ] {
        assert!(text.contains(want), "{want}: {text}");
    }
    assert!(!text.contains("records-files"), "fertemr reads no record files");
}

#[test]
fn completions_and_no_color() {
    let t = T::new();
    for shell in ["bash", "zsh", "fish"] {
        t.cmd().args(["completions", shell]).assert().success();
    }
    t.cmd().env("NO_COLOR", "1").arg("info").assert().success();
}

#[test]
fn usage_errors_are_exit_2_with_the_error_document() {
    let t = T::new();
    // Where the records go is checked before anything is read.
    let (code, v) = t.json(&["records", "export", "--profile", "adult1"]);
    assert_eq!(code, 2);
    assert_eq!(v["error"]["code"], "usage", "{v}");
    t.cmd()
        .args(["records", "export", "--profile", "adult1", "--ndjson", "--json"])
        .assert()
        .code(2);
    t.cmd()
        .args([
            "records",
            "export",
            "--profile",
            "adult1",
            "--ndjson",
            "--since",
            "yesterday",
        ])
        .assert()
        .code(2);
    t.cmd().args(["profiles", "add", "Not A Name"]).assert().code(2);
    t.cmd().args(["api", "PPMessaging/SetReadStatus"]).assert().code(2);
    t.cmd().args(["api", "User/AcceptTOS"]).assert().code(2);
    t.cmd()
        .args(["documents", "list", "--since", "2025-02-30"])
        .assert()
        .code(2);
    t.cmd().args(["info", "--profile", "adult1"]).assert().code(2);
}

#[test]
fn there_is_no_default_profile() {
    let t = T::new();
    // None configured: the remedy names `profiles add`.
    t.cmd()
        .args(["patients", "list"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("profiles add"));
    t.cmd().args(["-q", "profiles", "add", "adult1"]).assert().success();
    // One configured is still not picked.
    t.cmd()
        .args(["patients", "list"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("adult1"));
    t.cmd()
        .args(["patients", "list", "--profile", "adult2"])
        .assert()
        .code(2);
    // Nor does the variable v0.1.2 read stand in for the flag.
    t.cmd()
        .env("FERTEMR_PROFILE", "adult1")
        .args(["patients", "list"])
        .assert()
        .code(2);
}

#[test]
fn a_profile_with_no_session_is_exit_3() {
    let t = T::new();
    t.cmd().args(["-q", "profiles", "add", "adult1"]).assert().success();
    let (code, v) = t.json(&["auth", "status", "--profile", "adult1"]);
    assert_eq!(code, 0);
    assert_eq!(v["schema"], "auth-status/v1");
    assert_eq!(v["authenticated"], false);
    for c in [
        &["patients", "list"][..],
        &["documents", "list"],
        &["documents", "download", "file-1"],
        &["api", "PPLab/List"],
    ] {
        let mut args = c.to_vec();
        args.extend(["--profile", "adult1"]);
        let (code, v) = t.json(&args);
        assert_eq!(code, 3, "{c:?}");
        assert_eq!(v["error"]["code"], "auth", "{c:?}: {v}");
    }
    // The stream's failure before its header is the error document.
    t.cmd()
        .args(["records", "export", "--profile", "adult1", "--ndjson"])
        .assert()
        .code(3)
        .stdout(predicate::str::is_empty());
    // Logging out with nothing stored is fine.
    t.cmd()
        .args(["-q", "auth", "logout", "--profile", "adult1"])
        .assert()
        .success();
}

/// An export that fails before its stream begins, here for want of
/// `--profile`, ends stderr with its `--json` error document, for medrec to
/// read its reason; stdout stays empty.
#[test]
fn an_export_that_fails_before_its_header_ends_stderr_with_its_error_document() {
    let t = T::new();
    let out = t.cmd().args(["records", "export", "--ndjson"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.starts_with("error: "), "{stderr}");
    let v: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap_or_else(|_| panic!("{stderr}"));
    assert_eq!(v["error"]["reason"], "profile_required", "{v}");
}

#[test]
fn destructive_commands_ask_or_need_force() {
    let t = T::new();
    t.cmd()
        .args(["auth", "reset", "--force", "--profile", "adult1"])
        .assert()
        .code(2);
    t.cmd().args(["-q", "profiles", "add", "adult1"]).assert().success();
    t.cmd().args(["profiles", "remove", "adult1"]).assert().code(6);
    t.cmd().args(["auth", "reset"]).assert().code(6);
    // HOME is a scratch folder. macOS has no keychain to reach there: the
    // removal stops before anything goes (exit 5), and the profile stays.
    // Elsewhere it goes through.
    let (code, left) = match cfg!(target_os = "macos") {
        true => (5, "adult1\n"),
        false => (0, ""),
    };
    t.cmd()
        .args(["-q", "profiles", "remove", "adult1", "--force"])
        .assert()
        .code(code);
    t.cmd().args(["profiles", "list"]).assert().success().stdout(left);
    t.cmd()
        .args(["profiles", "remove", "adult9", "--force"])
        .assert()
        .code(2);
}

#[test]
fn the_sign_in_source_is_checked_before_anything_is_read() {
    let t = T::new();
    t.cmd().args(["-q", "profiles", "add", "adult1"]).assert().success();
    // None given.
    t.cmd()
        .args(["auth", "login", "--profile", "adult1", "--portal", "someclinic"])
        .assert()
        .code(2);
    // Two given.
    t.cmd()
        .args([
            "auth",
            "login",
            "--profile",
            "adult1",
            "--stdin",
            "--op-item",
            "op://Private/Item",
        ])
        .assert()
        .code(2);
    // A value that is not an item is not echoed: it may be the password.
    t.cmd()
        .args([
            "auth",
            "login",
            "--profile",
            "adult1",
            "--portal",
            "someclinic",
            "--op-item",
            "hunter2-secret",
        ])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("hunter2").not());
    // No portal on a first sign-in.
    t.cmd()
        .args(["auth", "login", "--profile", "adult1", "--stdin"])
        .write_stdin(format!("{USER}\nx\n"))
        .assert()
        .code(2)
        .stderr(predicate::str::contains("--portal"));
    // A portal that is not https.
    t.cmd()
        .args([
            "auth",
            "login",
            "--profile",
            "adult1",
            "--portal",
            "http://portal-x.fertemr.com",
            "--stdin",
        ])
        .write_stdin(format!("{USER}\nx\n"))
        .assert()
        .code(2);
    // One line is not a sign-in, and is not echoed.
    t.cmd()
        .args([
            "auth",
            "login",
            "--profile",
            "adult1",
            "--portal",
            "http://127.0.0.1:9",
            "--stdin",
        ])
        .write_stdin("only-one-line-secret")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("only-one-line").not());
    // An unreachable portal.
    t.cmd()
        .args([
            "auth",
            "login",
            "--profile",
            "adult1",
            "--portal",
            "http://127.0.0.1:9",
            "--stdin",
        ])
        .write_stdin(format!("{USER}\nx\n"))
        .assert()
        .code(5);
}

#[test]
fn a_refused_password_is_exit_3_and_sent_once() {
    let stub = Stub::start(Scenario::default());
    let t = T::new();
    t.cmd().args(["-q", "profiles", "add", "adult2"]).assert().success();
    let out = t
        .cmd()
        .args([
            "auth",
            "login",
            "--profile",
            "adult2",
            "--portal",
            &stub.origin(),
            "--stdin",
            "--json",
        ])
        .write_stdin(format!("{USER}\nwrong-password\n"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["error"]["code"], "auth");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!said.contains("wrong-password"), "{said}");
    let attempts = stub.log().iter().filter(|l| l.ends_with("User/LoginAttempt")).count();
    assert_eq!(attempts, 1);
    // One line is refused before the portal is asked at all.
    t.cmd()
        .args([
            "auth",
            "login",
            "--profile",
            "adult2",
            "--portal",
            &stub.origin(),
            "--stdin",
        ])
        .write_stdin("only-one-line-secret")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("only-one-line").not());
    assert_eq!(
        stub.log().iter().filter(|l| l.ends_with("User/LoginAttempt")).count(),
        1
    );
    assert_eq!(stub.log().iter().filter(|l| l.ends_with("/config.json")).count(), 1);
    // The portal's public configuration, with no credential.
    let (code, v) = t.json(&["orgs", "show", &stub.origin()]);
    assert_eq!(code, 0);
    assert_eq!(v["schema"], "org-list/v1");
    assert_eq!(v["items"][0]["name"], "Example Fertility Clinic");
}
