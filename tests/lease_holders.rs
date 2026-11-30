#![cfg(any(target_os = "linux", target_os = "macos"))]

use fs2::FileExt;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    process::{Command, Stdio},
};

#[test]
fn stop_codex_never_terminates_an_unidentified_lease_holder() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let registry = root.join("registry");
    let main = root.join("main");
    for path in [&registry, &main, &registry.join("locks")] {
        fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    let hash = format!("{:x}", Sha256::digest(main.as_os_str().as_encoded_bytes()));
    let lease = OpenOptions::new()
        .write(true)
        .read(true)
        .create_new(true)
        .mode(0o600)
        .open(registry.join("locks").join(format!("{hash}.lock")))
        .unwrap();
    lease.lock_exclusive().unwrap();
    // Keep the lease in a disposable non-Codex process for the duration of purge.
    let mut holder = Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .stdout(lease)
        .spawn()
        .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_xswap"))
        .env_clear()
        .env("HOME", &root)
        .env("XSWAP_HOME", &registry)
        .env("CODEX_HOME", &main)
        .args(["--stop-codex", "purge", "--yes"])
        .output()
        .unwrap();
    let early_exit = holder.try_wait().unwrap();
    drop(holder.stdin.take());
    holder.wait().unwrap();
    assert!(early_exit.is_none(), "an unrelated holder was stopped");
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("busy"));
}
