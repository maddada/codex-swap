use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Fixture {
    _directory: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    main: PathBuf,
    homes: [PathBuf; 2],
    child: PathBuf,
}

impl Fixture {
    fn new(alias: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let data = root.join("data");
        let main = root.join("main");
        let homes = [root.join("account-1"), root.join("account-2")];
        for path in [&data, &main, &homes[0], &homes[1]] {
            fs::create_dir(path).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            }
        }
        write_json(&main.join("auth.json"), &auth(9));
        let accounts: Vec<_> = homes
            .iter()
            .enumerate()
            .map(|(index, home)| {
                let number = index + 1;
                write_json(&home.join("auth.json"), &auth(number));
                json!({
                    "number": number, "alias": if number == 1 { alias } else { "personal" },
                    "home": home, "managed": false, "shareHistory": false, "enabled": true,
                    "identity": {"accountId": format!("workspace-{number}"),
                        "email": format!("user{number}@example.invalid"), "plan": null}
                })
            })
            .collect();
        write_json(
            &data.join("accounts.json"),
            &json!({
                "schemaVersion": 1, "mainHome": main, "nextNumber": 3, "default": 2,
                "originalAccount": 1, "accounts": accounts,
                "directoryMappings": {}, "preferences": {}
            }),
        );
        let child = root.join(if cfg!(windows) {
            "mock-agent.exe"
        } else {
            "mock-agent"
        });
        Self {
            _directory: directory,
            root,
            data,
            main,
            homes,
            child,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_xswap"));
        command
            .env("HOME", &self.root)
            .env("USERPROFILE", &self.root)
            .env("CODEX_HOME", &self.main)
            .arg("--data-dir")
            .arg(&self.data)
            .arg("--codex-home")
            .arg(&self.main)
            .arg("--codex-bin")
            .arg(&self.child)
            .current_dir(&self.root);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn saved_files(&self) -> Vec<Vec<u8>> {
        [
            self.data.join("accounts.json"),
            self.main.join("auth.json"),
            self.homes[0].join("auth.json"),
            self.homes[1].join("auth.json"),
        ]
        .iter()
        .map(|path| fs::read(path).unwrap())
        .collect()
    }

    fn compile_child(&self) {
        // A native child keeps these argument assertions independent of shell quoting on Windows.
        let source = self.root.join("mock_agent.rs");
        fs::write(
            &source,
            r#"
fn main() {
    println!("{}", std::env::var("CODEX_HOME").unwrap());
    for argument in std::env::args().skip(1) {
        println!("{argument}");
    }
}
"#,
        )
        .unwrap();
        let output = Command::new(std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .args(["--crate-name", "mock_agent", "--edition=2024"])
            .arg(source)
            .arg("-o")
            .arg(&self.child)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn auth(number: usize) -> Value {
    let payload = URL_SAFE_NO_PAD.encode(format!(r#"{{"email":"user{number}@example.invalid"}}"#));
    json!({"auth_mode": "chatgpt", "tokens": {
        "account_id": format!("workspace-{number}"), "access_token": "synthetic-access",
        "refresh_token": "synthetic-refresh", "id_token": format!("e30.{payload}.synthetic")
    }})
}

fn write_json(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_vec(value).unwrap()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn leading_hyphen_aliases_fail_before_saved_files_change() {
    let fixture = Fixture::new("work-team");
    let before = fixture.saved_files();
    for alias in ["-work", "--work", "-"] {
        let add_alias = format!("--alias={alias}");
        let backup = fixture.root.join("backup.json");
        write_json(
            &backup,
            &json!({
                "format": "codex-swap-account-backup", "schemaVersion": 1, "default": 3,
                "accounts": [
                    {"number": 3, "alias": "imported-team", "enabled": true,
                        "shareHistory": false, "auth": auth(3)},
                    {"number": 4, "alias": alias, "enabled": true,
                        "shareHistory": false, "auth": auth(4)}
                ]
            }),
        );
        for args in [
            vec![
                "add",
                "--login",
                "--email",
                "user3@example.invalid",
                &add_alias,
            ],
            vec!["rename", "1", "--json", "--", alias],
            vec!["import", backup.to_str().unwrap()],
        ] {
            let output = fixture.run(&args);
            assert_eq!(output.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&output.stderr).contains("cannot start with a hyphen"));
            assert_eq!(fixture.saved_files(), before);
        }
        assert!(
            fs::read_dir(fixture.data.join("accounts"))
                .unwrap()
                .next()
                .is_none()
        );
    }
}

#[test]
fn snapshot_rejects_aliases_before_migrating_the_original_home() {
    let fixture = Fixture::new("work-team");
    let path = fixture.data.join("accounts.json");
    let mut registry: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    registry["accounts"][0]["home"] = json!(fixture.main);
    registry["accounts"][0]["identity"] = json!({
        "accountId": "workspace-9", "email": "user9@example.invalid", "plan": null
    });
    registry["originalAccount"] = Value::Null;
    write_json(&path, &registry);
    let before = fixture.saved_files();

    for alias in ["-work", "--work", "-", "work team", "PERSONAL"] {
        let argument = format!("--alias={alias}");
        let output = fixture.run(&["add", &argument]);
        assert_eq!(output.status.code(), Some(1));
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains(if alias == "PERSONAL" {
            "alias is already in use"
        } else {
            "alias must be"
        }));
        assert_eq!(fixture.saved_files(), before);
        assert!(!fixture.data.join("accounts").exists());
        assert!(
            fs::read_dir(&fixture.main)
                .unwrap()
                .all(|entry| entry.unwrap().file_name() == "auth.json")
        );
    }
}

#[test]
fn legacy_aliases_remain_readable_and_repairable_by_slot() {
    for alias in ["-work", "--work", "-"] {
        let fixture = Fixture::new(alias);
        let auth_before = fixture.saved_files()[1..].to_vec();
        let listed: Value =
            serde_json::from_str(&success(fixture.run(&["list", "--json"]))).unwrap();
        assert_eq!(listed["accounts"][0]["alias"], alias);
        success(fixture.run(&["rename", "1", "work-team", "--json"]));
        let registry: Value =
            serde_json::from_slice(&fs::read(fixture.data.join("accounts.json")).unwrap()).unwrap();
        assert_eq!(registry["accounts"][0]["alias"], "work-team");
        assert_eq!(fixture.saved_files()[1..], auth_before);
        let before = fixture.saved_files();
        let duplicate = fixture.run(&["rename", "2", "WORK-TEAM"]);
        assert_eq!(duplicate.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&duplicate.stderr).contains("alias is already in use"));
        assert_eq!(fixture.saved_files(), before);
    }
}

#[test]
fn explicit_accounts_and_default_child_arguments_stay_distinct() {
    let fixture = Fixture::new("-work");
    fixture.compile_child();
    let forwarded = [
        "-work",
        "--work",
        "-",
        "--status",
        "--switch-to",
        "--upgrade",
        "prompt with spaces",
        "",
    ];
    let check = |selection: Option<&str>, number: usize| {
        let mut args = vec!["run"];
        args.extend(selection);
        args.push("--");
        args.extend(forwarded);
        let output = success(fixture.run(&args));
        let mut expected = vec![
            fixture.homes[number - 1].to_str().unwrap(),
            "-c",
            "cli_auth_credentials_store=\"file\"",
        ];
        expected.extend(forwarded);
        assert_eq!(output.lines().collect::<Vec<_>>(), expected);
    };
    check(Some("1"), 1);
    for alias in ["work-team", "_work", "work.team"] {
        success(fixture.run(&["rename", "1", alias]));
        check(Some(&alias.to_ascii_uppercase()), 1);
    }
    check(None, 2);
    check(Some("personal"), 2);
}

#[test]
fn resolve_explains_the_same_home_and_account_as_run() {
    let fixture = Fixture::new("work");
    fixture.compile_child();
    // The global login is slot 1, while the saved launch default is slot 2.
    write_json(&fixture.main.join("auth.json"), &auth(1));
    let project = fixture.root.join("project");
    let child = project.join("sub");
    let deep = child.join("deep");
    fs::create_dir_all(&deep).unwrap();
    for (alias, directory) in [("personal", &project), ("work", &child)] {
        success(
            fixture
                .command()
                .args(["map", alias])
                .arg(directory)
                .output()
                .unwrap(),
        );
    }
    let check = |cwd: &Path,
                 selection: Option<&str>,
                 source: &str,
                 mapped: Option<&Path>,
                 number: usize| {
        let before = fixture.saved_files();
        let output = success(
            fixture
                .command()
                .current_dir(cwd)
                .arg("resolve")
                .args(selection)
                .arg("--json")
                .output()
                .unwrap(),
        );
        assert!(!output.contains("synthetic-access"));
        let report: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(report["schemaVersion"], 1);
        assert_eq!(report["globalAccount"], 1);
        assert_eq!(report["launchDefault"], 2);
        assert_eq!(report["source"], source);
        assert_eq!(report["mappedDirectory"], json!(mapped));
        assert_eq!(report["selectedAccount"]["number"], number);
        assert_eq!(report["selectedAccount"]["loginStatus"], "present");
        let home = if number == 1 {
            &fixture.main
        } else {
            &fixture.homes[1]
        };
        assert_eq!(report["selectedAccount"]["home"], json!(home));
        assert_eq!(report["codexHome"], json!(home));
        assert_eq!(fixture.saved_files(), before);
        let output = success(
            fixture
                .command()
                .current_dir(cwd)
                .arg("run")
                .args(selection)
                .output()
                .unwrap(),
        );
        assert_eq!(output.lines().next(), home.to_str());
    };
    check(&fixture.root, None, "launchDefault", None, 2);
    check(&project, None, "directoryMapping", Some(&project), 2);
    check(&deep, None, "directoryMapping", Some(&child), 1);
    check(&deep, Some("personal"), "explicit", None, 2);
    success(fixture.run(&["disable", "1"]));
    for action in ["resolve", "run"] {
        let blocked = fixture
            .command()
            .current_dir(&deep)
            .arg(action)
            .output()
            .unwrap();
        assert_eq!(blocked.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&blocked.stderr).contains("account 1 is disabled"));
    }
    check(&deep, Some("default"), "explicit", None, 1);
}

#[test]
fn resolve_describes_original_and_main_home_fallbacks() {
    let fixture = Fixture::new("work");
    let path = fixture.data.join("accounts.json");
    let mut registry: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    registry["default"] = Value::Null;
    for (original, source, home) in [
        (Some(1), "originalAccount", &fixture.homes[0]),
        (None, "mainHome", &fixture.main),
    ] {
        registry["originalAccount"] = json!(original);
        write_json(&path, &registry);
        let before = fixture.saved_files();
        let report: Value =
            serde_json::from_str(&success(fixture.run(&["resolve", "--json"]))).unwrap();
        assert!(report["globalAccount"].is_null());
        assert!(report["launchDefault"].is_null());
        assert_eq!(report["source"], source);
        assert_eq!(report["selectedAccount"]["number"], json!(original));
        assert_eq!(report["codexHome"], json!(home));
        assert_eq!(fixture.saved_files(), before);
    }
}

#[cfg(unix)]
#[test]
fn resolve_handles_a_non_utf8_home_without_panicking_or_emitting_partial_json() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    let directory = tempfile::tempdir().unwrap();
    let main = directory.path().join(OsString::from_vec(vec![0xff]));
    let child = Command::new(env!("CARGO_BIN_EXE_xswap"))
        .arg("--data-dir")
        .arg(directory.path().join("data"))
        .arg("--codex-home")
        .arg(main)
        .env("HOME", directory.path())
        .args(["resolve", "--json"])
        .output()
        .unwrap();
    assert_eq!(child.status.code(), Some(1));
    assert!(child.stdout.is_empty());
    assert!(String::from_utf8_lossy(&child.stderr).contains("invalid UTF-8"));
}

#[cfg(unix)]
fn supports_non_utf8_names(root: &Path) -> bool {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    // Probe the fixture volume: some Unix filesystems require valid UTF-8.
    let probe = root.join(OsStr::from_bytes(b"probe-\xff"));
    match fs::write(&probe, []) {
        Ok(()) => {
            fs::remove_file(probe).unwrap();
            true
        }
        Err(e) if matches!(e.raw_os_error(), Some(libc::EILSEQ | libc::EINVAL)) => false,
        Err(e) => panic!("failed to probe filename support: {e}"),
    }
}

#[cfg(unix)]
#[test]
fn human_reports_handle_native_paths_and_json_fails_cleanly() {
    use std::{
        ffi::OsStr,
        os::unix::{ffi::OsStrExt, fs::symlink},
    };
    let f = Fixture::new("work");
    let raw_names = supports_non_utf8_names(&f.root);
    let native_name = if raw_names {
        OsStr::from_bytes(b"physical-\xff")
    } else {
        OsStr::new("physical-路径")
    };
    let physical = f.root.join(native_name);
    fs::create_dir(&physical).unwrap();
    let alias = f.root.join("linked");
    symlink(&physical, &alias).unwrap();
    fs::rename(&f.main, physical.join("main")).unwrap();
    symlink(alias.join("main"), &f.main).unwrap();
    write_json(&f.main.join("auth.json"), &auth(1));
    for action in ["list", "status"] {
        assert!(f.run(&[action]).status.success());
        let out = f.run(&[action, "--json"]);
        if raw_names {
            assert_eq!(out.status.code(), Some(1));
            assert!(out.stdout.is_empty());
            assert!(String::from_utf8_lossy(&out.stderr).contains("invalid UTF-8"));
        } else {
            let _: Value = serde_json::from_str(&success(out)).unwrap();
        }
    }
    let config_path = |json: bool| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_xswap"));
        command
            .env("HOME", &f.root)
            .arg("--data-dir")
            .arg(alias.join("data"))
            .arg("--codex-home")
            .arg(&f.main)
            .args(["config", "path"]);
        if json {
            command.arg("--json");
        }
        command.output().unwrap()
    };
    let out = config_path(false);
    let rendered = success(out);
    assert!(rendered.contains(if raw_names {
        r"\xFF"
    } else {
        "physical-路径"
    }));
    let out = config_path(true);
    if raw_names {
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
    } else {
        let report: Value = serde_json::from_str(&success(out)).unwrap();
        assert_eq!(report["config"], json!(physical.join("data/accounts.json")));
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_backup_path_is_checked_before_creating_json_export() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    let f = Fixture::new("work");
    let file = f.root.join(OsString::from_vec(b"backup-\xff".to_vec()));
    let rejected = f
        .command()
        .arg("export")
        .arg(&file)
        .arg("--json")
        .output()
        .unwrap();
    assert_eq!(rejected.status.code(), Some(1));
    assert!(rejected.stdout.is_empty());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("invalid UTF-8"));
    assert!(!file.exists());
    let saved = f.command().arg("export").arg(&file).output().unwrap();
    if !supports_non_utf8_names(&f.root) {
        assert_eq!(saved.status.code(), Some(1));
        assert!(saved.stdout.is_empty());
        assert!(!file.exists());
        return;
    }
    assert!(
        saved.status.success(),
        "{}",
        String::from_utf8_lossy(&saved.stderr)
    );
    assert!(String::from_utf8(saved.stdout).unwrap().contains(r"\xFF"));
    let backup: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
    assert_eq!(backup["accounts"].as_array().unwrap().len(), 2);
}
