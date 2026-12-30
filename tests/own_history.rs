//! An account keeps its own conversations and shares again, and no conversation is lost on the way.
#![cfg(unix)]

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const ITEMS: [&str; 5] = [
    "sessions",
    "archived_sessions",
    "thread-writer-locks",
    "history.jsonl",
    "session_index.jsonl",
];

struct Fixture {
    root: PathBuf,
    main: PathBuf,
    account: PathBuf,
    data: PathBuf,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (main, data) = (root.join("main"), root.join("data"));
        let account = data.join("accounts/1-fixture");
        for path in [&main, &data, &data.join("accounts"), &account] {
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let claim = URL_SAFE_NO_PAD.encode(br#"{"email":"fixture@example.test"}"#);
        private(
            &account.join("auth.json"),
            &json!({"auth_mode": "chatgpt", "tokens": {
                "account_id": "fixture-account", "id_token": format!("fixture.{claim}.fixture"),
                "access_token": "synthetic-not-valid", "refresh_token": "synthetic-not-valid"
            }})
            .to_string(),
        );
        private(
            &data.join("accounts.json"),
            &json!({"schemaVersion": 1, "mainHome": main, "nextNumber": 2, "default": 1,
                "accounts": [{"number": 1, "alias": "work", "home": account, "managed": true,
                    "shareHistory": false, "enabled": true,
                    "identity": {"accountId": "fixture-account", "email": "fixture@example.test", "plan": null}}]
            })
            .to_string(),
        );
        let codex = root.join("codex");
        fs::write(
            &codex,
            "#!/bin/sh\necho \"sqlite=$CODEX_SQLITE_HOME\"\n[ -z \"$WAIT\" ] || { : > \"$WAIT\"; exec sleep 30; }\n",
        )
        .unwrap();
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            root,
            main,
            account,
            data,
            _dir: dir,
        }
    }

    fn command(&self, flag: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_xswap"));
        command
            .args(["--data-dir", self.data.to_str().unwrap()])
            .args(["--codex-home", self.main.to_str().unwrap()])
            .args(["--codex-bin", self.root.join("codex").to_str().unwrap()])
            .args(["run", "work"])
            .args(flag.split(' ').filter(|flag| *flag != "--"))
            .args(["--", "--version"])
            .env("HOME", &self.root)
            .env("XSWAP_STOP_CODEX", "never")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, flag: &str) -> Output {
        self.command(flag).output().unwrap()
    }

    fn ok(&self, flag: &str) -> Output {
        let output = self.run(flag);
        assert!(output.status.success(), "{}", stderr(&output));
        output
    }

    fn shares(&self) -> bool {
        let registry: Value =
            serde_json::from_slice(&fs::read(self.data.join("accounts.json")).unwrap()).unwrap();
        registry["accounts"][0]["shareHistory"] == true
    }

    fn linked(&self, name: &str) -> bool {
        self.account.join(name).is_symlink()
    }
}

fn private(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn read(path: PathBuf) -> String {
    fs::read_to_string(path).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn stopping_takes_out_only_the_links_and_is_remembered() {
    let f = Fixture::new();
    let old = f.main.join("sessions/2026/12/30/old.jsonl");
    private(&old, "old\n");
    private(&f.main.join("history.jsonl"), "prompt\n");
    f.ok("--share-history");
    assert!(f.shares() && ITEMS.iter().all(|name| f.linked(name)));

    let stopped = f.ok("--no-share-history");
    assert!(stderr(&stopped).contains("Earlier ones stay"));
    assert_eq!(String::from_utf8_lossy(&stopped.stdout), "sqlite=\n");
    assert!(!f.shares());
    assert!(ITEMS.iter().all(|name| !f.account.join(name).exists()));
    assert_eq!(read(old), "old\n");
    assert_eq!(read(f.main.join("history.jsonl")), "prompt\n");

    // A plain launch and a second time leave it as it is.
    let plain = f.command("--").output().unwrap();
    assert!(plain.status.success(), "{}", stderr(&plain));
    f.ok("--no-share-history");
    assert!(!f.shares() && !f.linked("sessions"));
}

#[test]
fn sharing_again_brings_every_conversation_and_keeps_the_accounts_own_copy() {
    let f = Fixture::new();
    private(&f.main.join("sessions/a/went-on.jsonl"), "1\n");
    private(&f.main.join("sessions/a/split.jsonl"), "1\nmain\n");
    private(&f.main.join("history.jsonl"), "shared");
    f.ok("--share-history");
    f.ok("--no-share-history");
    private(&f.account.join("sessions/b/new.jsonl"), "new\n");
    private(&f.account.join("sessions/a/went-on.jsonl"), "1\n2\n");
    private(&f.account.join("sessions/a/split.jsonl"), "1\naccount\n");
    private(&f.account.join("archived_sessions/done.jsonl"), "done\n");
    private(&f.account.join("history.jsonl"), "shared\nown\n");
    let inode = fs::metadata(f.main.join("sessions/a/went-on.jsonl"))
        .unwrap()
        .ino();

    // The flag alone, which other programs pass on every launch, never shows them to the others.
    let refused = f.run("--share-history");
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("private history"));
    assert!(!f.shares() && !f.main.join("sessions/b/new.jsonl").exists());

    f.ok("--share-history --merge-history");
    assert!(f.shares() && ITEMS.iter().all(|name| f.linked(name)));
    let main = |name: &str| read(f.main.join(name));
    assert_eq!(main("sessions/b/new.jsonl"), "new\n");
    assert_eq!(main("sessions/a/went-on.jsonl"), "1\n2\n");
    assert_eq!(main("sessions/a/split.jsonl"), "1\nmain\n");
    assert_eq!(main("archived_sessions/done.jsonl"), "done\n");
    assert_eq!(main("history.jsonl"), "shared\nown\n");
    // Written on, not replaced: another account's Codex may have it open.
    let after = fs::metadata(f.main.join("sessions/a/went-on.jsonl"))
        .unwrap()
        .ino();
    assert_eq!(after, inode);

    let kept: Vec<PathBuf> = fs::read_dir(&f.account)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().contains("own-history-"))
        .collect();
    assert_eq!(kept.len(), 1);
    assert_eq!(read(kept[0].join("sessions/a/split.jsonl")), "1\naccount\n");
    assert_eq!(read(kept[0].join("history.jsonl")), "shared\nown\n");
}

#[test]
fn a_failed_return_leaves_the_account_as_it_was() {
    let f = Fixture::new();
    f.ok("--no-share-history");
    private(&f.account.join("sessions/b/new.jsonl"), "new\n");
    private(&f.main.join("session_index.jsonl/in-the-way"), "");
    assert!(!f.run("--share-history --merge-history").status.success());
    assert!(!f.shares());
    assert_eq!(read(f.account.join("sessions/b/new.jsonl")), "new\n");
    assert!(ITEMS.iter().all(|name| !f.linked(name)));
}

#[test]
fn a_running_codex_and_the_main_login_refuse_it() {
    let f = Fixture::new();
    f.ok("--share-history");
    let started = f.root.join("started");
    let mut running = f
        .command("--share-history")
        .env("WAIT", &started)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    while !started.exists() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let refused = f.run("--no-share-history");
    running.kill().unwrap();
    running.wait().unwrap();
    assert!(!refused.status.success());
    assert!(f.shares() && f.linked("sessions"));

    fs::copy(f.account.join("auth.json"), f.main.join("auth.json")).unwrap();
    let main = f.run("--no-share-history");
    assert!(!main.status.success());
    assert!(
        stderr(&main).contains("main Codex login"),
        "{}",
        stderr(&main)
    );
    assert!(f.shares() && f.linked("sessions"));
}

#[test]
fn a_shared_database_setting_refuses_it() {
    let f = Fixture::new();
    f.ok("--share-history");
    fs::write(f.main.join("config.toml"), "sqlite_home = \"~/state\"\n").unwrap();
    let refused = f.run("--no-share-history");
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("sqlite_home"));
    assert!(f.shares() && f.linked("sessions"));
}
