#![cfg(unix)]
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::json;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{PermissionsExt, symlink},
    },
    path::Path,
    process::Command,
};

struct Fixture(tempfile::TempDir);

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir_in(env::temp_dir().canonicalize().unwrap()).unwrap();
        for dir in ["wrapper", "vendor", "data", "main", "selected"] {
            let path = root.path().join(dir);
            fs::create_dir(&path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        symlink(
            env!("CARGO_BIN_EXE_xswap"),
            root.path().join("wrapper/codex"),
        )
        .unwrap();
        let vendor = root.path().join("vendor/codex");
        fs::write(
            &vendor,
            b"#!/bin/sh\nprintf '%s\\0' \"$CODEX_HOME\" \"$OPENAI_API_KEY\" \"$@\"\n",
        )
        .unwrap();
        fs::set_permissions(&vendor, fs::Permissions::from_mode(0o700)).unwrap();
        Self(root)
    }

    fn registry(&self, live: bool) {
        let root = self.0.path();
        let home = root.join("selected");
        let email = "account@example.invalid";
        let claims = URL_SAFE_NO_PAD.encode(format!(r#"{{"email":"{email}"}}"#));
        let auth = json!({"auth_mode":"chatgpt","tokens":{"account_id":"workspace","access_token":"synthetic",
            "refresh_token":"synthetic","id_token":format!("e30.{claims}.synthetic")}});
        let registry = json!({"schemaVersion":1,"mainHome":root.join("main"),"nextNumber":2,
            "default":1,"originalAccount":1,"accounts":[{"number":1,"alias":"test","home":home,
            "managed":false,"shareHistory":false,"enabled":true,
            "identity":{"accountId":"workspace","email":email,"plan":null}}]});
        let write = |path: &Path, value: &serde_json::Value| {
            fs::write(path, value.to_string()).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        };
        write(&home.join("auth.json"), &auth);
        if live {
            write(&root.join("main/auth.json"), &auth);
        }
        write(&root.join("data/accounts.json"), &registry);
    }

    fn command(&self, launcher: bool) -> Command {
        let root = self.0.path();
        let shim = root.join("wrapper");
        let path = env::join_paths([&shim, &shim, &root.join("vendor")]).unwrap();
        let mut cmd = Command::new(if launcher {
            shim.join("codex")
        } else {
            env!("CARGO_BIN_EXE_xswap").into()
        });
        cmd.current_dir(root)
            .env_clear()
            .env("HOME", root)
            .env("XSWAP_HOME", root.join("data"))
            .env("PATH", path);
        cmd
    }
}

fn capture(cmd: &mut Command) -> Vec<OsString> {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
        .strip_suffix(&[0])
        .unwrap()
        .split(|b| *b == 0)
        .map(|v| OsString::from_vec(v.to_vec()))
        .collect()
}

#[test]
fn nested_links_preserve_native_argv_and_explicit_context() {
    let f = Fixture::new();
    let odd = OsStr::from_bytes(b"prompt\xff");
    let args = [OsStr::new("--"), OsStr::new(""), odd, OsStr::new("a b")];
    let mut expected: Vec<OsString> = ["", ""].into_iter().map(Into::into).collect();
    expected.extend(args.iter().map(|a| a.to_os_string()));
    assert_eq!(capture(f.command(true).args(args)), expected);
    assert!(!f.0.path().join("data/registry.lock").exists());
    f.registry(false);
    expected[0] = "/explicit".into();
    expected[1] = "synthetic-key".into();
    assert_eq!(
        capture(
            f.command(true)
                .env("CODEX_HOME", "/explicit")
                .env("OPENAI_API_KEY", "synthetic-key")
                .args(args)
        ),
        expected
    );
    for args in [
        vec!["-mfast", "app-server"],
        vec!["--version"],
        vec!["exec", "--", "--help"],
        vec!["resume", "--help"],
        vec!["--remote=unix://test", "resume"],
    ] {
        let out = capture(f.command(true).args(&args));
        assert_eq!(out[0], "");
        assert_eq!(out[2..], args);
    }
}

#[test]
fn bare_tui_and_xswap_run_skip_the_shim_and_isolate_the_account() {
    let f = Fixture::new();
    f.registry(false);
    let root = f.0.path();
    let prompt = "test this project";
    let expected = vec![
        root.join("selected").into_os_string(),
        "".into(),
        "-c".into(),
        "cli_auth_credentials_store=\"file\"".into(),
        "--no-daemon".into(),
        prompt.into(),
    ];
    assert_eq!(capture(f.command(true).arg(prompt)), expected);
    assert_eq!(
        capture(f.command(false).args(["run", "--", prompt])),
        expected
    );
    assert!(!root.join("main/auth.json").exists());
    let explicit = capture(f.command(true).args(["--no-daemon", "resume", "--last"]));
    assert_eq!(&explicit[4..], ["--no-daemon", "resume", "--last"]);
    let yolo = capture(f.command(true).arg("--yolo"));
    assert_eq!(&yolo[4..], ["--no-daemon", "--yolo"]);
    let out = f
        .command(true)
        .env("XSWAP_CODEX_BIN", root.join("wrapper/codex"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("points to xswap"));
}

#[test]
fn implicit_interactive_launch_uses_the_target_project_mapping() {
    let f = Fixture::new();
    f.registry(false);
    let root = f.0.path();
    let default = root.join("selected");
    let mapped = root.join("mapped");
    let project = root.join("project");
    fs::create_dir_all(project.join("subdir")).unwrap();
    symlink(&project, root.join("link")).unwrap();
    fs::create_dir(&mapped).unwrap();
    fs::set_permissions(&mapped, fs::Permissions::from_mode(0o700)).unwrap();
    let mut auth: serde_json::Value =
        serde_json::from_slice(&fs::read(default.join("auth.json")).unwrap()).unwrap();
    auth["tokens"]["account_id"] = "mapped-workspace".into();
    let saved = mapped.join("auth.json");
    fs::write(&saved, auth.to_string()).unwrap();
    fs::set_permissions(saved, fs::Permissions::from_mode(0o600)).unwrap();
    let registry = root.join("data/accounts.json");
    let mut data: serde_json::Value =
        serde_json::from_slice(&fs::read(&registry).unwrap()).unwrap();
    let mut second = data["accounts"][0].clone();
    second["number"] = 2.into();
    second["home"] = json!(mapped);
    second["alias"] = "mapped".into();
    second["identity"]["accountId"] = "mapped-workspace".into();
    data["accounts"].as_array_mut().unwrap().push(second);
    data["nextNumber"] = 3.into();
    data["directoryMappings"] = json!({project.to_str().unwrap(): 2});
    fs::write(registry, data.to_string()).unwrap();

    for options in [
        vec!["-C", "link/subdir"],
        vec!["--cd=link/subdir"],
        vec!["-Clink"],
    ] {
        assert_eq!(capture(f.command(true).args(&options))[0], mapped);
        assert_eq!(
            capture(f.command(false).args(["run", "--"]).args(&options))[0],
            mapped
        );
    }
    assert_eq!(
        capture(f.command(true).current_dir(&project).args(["-C", ".."]))[0],
        default
    );
    assert_eq!(
        capture(f.command(false).args(["run", "1", "--", "-C", "project"]))[0],
        default
    );
    assert_eq!(
        capture(
            f.command(false)
                .args(["run", "--", "-C", "project", "exec"])
        )[0],
        default
    );
    assert_eq!(
        capture(f.command(true).args(["--", "-C", "project"]))[0],
        default
    );
    let out = f
        .command(false)
        .current_dir(&project)
        .args(["resolve", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let selection: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(selection["codexHome"], json!(mapped));
}

#[test]
fn another_install_or_a_script_redirect_cannot_loop() {
    let f = Fixture::new();
    let root = f.0.path();
    let other = root.join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("xswap"), "#!/bin/sh\nexit 81\n").unwrap();
    fs::set_permissions(other.join("xswap"), fs::Permissions::from_mode(0o700)).unwrap();
    symlink("xswap", other.join("codex")).unwrap();
    let path = env::join_paths([root.join("wrapper"), other, root.join("vendor")]).unwrap();
    assert_eq!(
        capture(f.command(true).env("PATH", path).arg("--version")),
        ["", "", "--version"]
    );

    let redirect = root.join("redirect");
    fs::write(&redirect, "#!/bin/sh\nexec codex \"$@\"\n").unwrap();
    fs::set_permissions(&redirect, fs::Permissions::from_mode(0o700)).unwrap();
    let run = f
        .command(true)
        .env("XSWAP_CODEX_BIN", redirect)
        .arg("--version")
        .output()
        .unwrap();
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("executed xswap again"));
}

#[cfg(target_os = "linux")]
#[test]
fn plain_terminal_supervises_the_live_account_without_matching_native_codex() {
    use std::os::fd::FromRawFd;

    let f = Fixture::new();
    f.registry(true);
    let root = f.0.path();
    fs::write(root.join("vendor/codex"),
        b"#!/bin/sh\nIFS= read -r name < /proc/$PPID/comm\nprintf '%s\\n' \"$name\" \"$@\" > \"$HOME/observation\"\n").unwrap();
    let mut master = -1;
    let mut slave = -1;
    // All three child streams must be terminals to qualify for handoff.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(rc, 0);
    let _master = unsafe { fs::File::from_raw_fd(master) };
    let slave = unsafe { fs::File::from_raw_fd(slave) };
    let status = f
        .command(true)
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave)
        .status()
        .unwrap();
    assert!(status.success());
    let observation = fs::read_to_string(root.join("observation")).unwrap();
    assert_eq!(
        observation.lines().collect::<Vec<_>>(),
        [
            "xswap",
            "-c",
            "cli_auth_credentials_store=\"file\"",
            "--no-daemon"
        ]
    );
    let registry: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("data/accounts.json")).unwrap()).unwrap();
    assert_eq!(registry["accounts"][0]["shareHistory"], false);
}
