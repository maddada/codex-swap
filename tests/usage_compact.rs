use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

const SAMPLE: &str = include_str!("fixtures/usage-v1.json");

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xswap"))
        .args(args)
        .current_dir(root)
        .env("XSWAP_STOP_CODEX", "never")
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("CODEX_HOME", root.join("main"))
        .env("XSWAP_CODEX_HOME", root.join("main"))
        .env("XSWAP_HOME", root.join("data"))
        .output()
        .unwrap()
}

fn replay(root: &Path, snapshot: &Value) -> Output {
    fs::write(
        root.join("snapshot.json"),
        serde_json::to_vec(snapshot).unwrap(),
    )
    .unwrap();
    let output = run(
        root,
        &["usage", "--compact", "--from-json", "snapshot.json"],
    );
    assert!(!root.join("data").exists());
    assert!(!root.join("main").exists());
    output
}

#[test]
fn compact_snapshot_preserves_scopes_missing_values_and_individual_failures() {
    let dir = tempfile::tempdir().unwrap();
    let mut report: Value = serde_json::from_str(SAMPLE).unwrap();
    let output = replay(dir.path(), &report);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("CORE QUOTA STATUS"));
    assert!(text.contains("Saved usage snapshot"));
    assert!(text.contains(
        "1 work\tallowed\t2026-01-01T09:00:00Z\tcodex weekly (7d): 75.0% @ 2026-01-08T09:00:00Z"
    ));
    assert!(text.contains("fixture-model session (5h): 0.0% @ ?"));
    assert!(text.contains("2 lab\tlimited"));
    assert!(text.contains("fixture-model weekly (7d): ? @ 2026-01-08T09:00:00Z"));
    report["accounts"][1]["usage"] = Value::Null;
    report["accounts"][1]["error"] = json!("error\n\u{001b}[31msynthetic");
    let output = replay(dir.path(), &report);
    assert_eq!(output.status.code(), Some(1));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(text.contains("1 work\tallowed"));
    assert!(text.contains("2 lab\terror"));
    assert!(!text.contains('\u{1b}'));
    assert_eq!(text.lines().count(), 4);
}

#[test]
fn snapshot_rejects_wrong_command_version_and_inconsistent_windows_before_display() {
    let dir = tempfile::tempdir().unwrap();
    let original: Value = serde_json::from_str(SAMPLE).unwrap();
    let mut missing_slot = original.clone();
    missing_slot["accounts"][0]
        .as_object_mut()
        .unwrap()
        .remove("number");
    let mut mislabeled = original.clone();
    mislabeled["accounts"][0]["usage"]["windows"][0]["kind"] = json!("session");
    let mut wrong_version = original;
    wrong_version["schemaVersion"] = json!(2);
    for invalid in [
        missing_slot,
        mislabeled,
        wrong_version,
        json!({"schemaVersion":1, "accounts":[{"alias":"sensitive marker"}]}),
    ] {
        let output = replay(dir.path(), &invalid);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("sensitive marker"));
    }
    for args in [
        vec!["usage", "--compact", "--json"],
        vec!["usage", "--from-json", "f"],
        vec!["usage", "--all", "--compact", "--from-json", "f"],
        vec!["usage", "work", "--compact", "--from-json", "f"],
    ] {
        assert_eq!(run(dir.path(), &args).status.code(), Some(2));
    }
}

#[test]
fn live_compact_errors_replay_offline_with_the_same_status() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let data = root.join("data");
    let empty = run(&root, &["usage", "--all", "--compact"]);
    assert!(
        empty.status.success(),
        "{}",
        String::from_utf8_lossy(&empty.stderr)
    );
    fs::write(data.join("accounts.json"), serde_json::to_vec(&json!({
        "schemaVersion":1, "mainHome":root.join("main"), "nextNumber":3,
        "accounts":[
            {"number":1,"alias":"work","home":root.join("one"),"managed":true,"shareHistory":false,
             "identity":{"accountId":"team","userId":"worker","email":"work@example.invalid","plan":null}},
            {"number":2,"alias":"lab","home":root.join("two"),"managed":true,"shareHistory":false,"enabled":false}
        ]
    })).unwrap()).unwrap();
    let output = run(&root, &["usage", "--all", "--compact"]);
    let text = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("1 work\terror"));
    assert!(text.contains("2 lab\terror"));
    // A busy registered home contributes one error alongside the incomplete slot.
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(root.join("one").as_os_str().as_encoded_bytes());
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(data.join("locks").join(format!("{hash:x}.lock")))
        .unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    let json = run(&root, &["usage", "--all", "--json"]);
    assert_eq!(json.status.code(), Some(1));
    let saved: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert!(
        saved["accounts"][0]["error"]
            .as_str()
            .unwrap()
            .contains("busy")
    );
    let independent = tempfile::tempdir().unwrap();
    let copy = replay(
        independent.path(),
        &serde_json::from_slice(&json.stdout).unwrap(),
    );
    assert_eq!(copy.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&copy.stdout).contains("setup is incomplete"));
}
