//! Load quota rows without blocking terminal input. Each reader is an ordinary
//! xswap usage command: dropping it before an account action releases its lease.
use crate::{
    auth::Identity,
    cli::Cli,
    store::{Account, Store},
    usage::{AccountUsage, compact},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    fs::File,
    io::Seek,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
};

struct Reader {
    child: Child,
    output: File,
}

impl Drop for Reader {
    fn drop(&mut self) {
        // This handle only owns the usage process we spawned. A finished child
        // (already reaped by try_wait) receives no signal.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct Quotas {
    accounts: Vec<Account>,
    snapshot: Option<PathBuf>,
    executable: PathBuf,
    data_dir: Option<PathBuf>,
    main_home: Option<PathBuf>,
    reader: Option<Reader>,
    credit_expiry: bool,
    next: usize,
    reports: BTreeMap<u32, AccountUsage>,
    error: Option<String>,
}

impl Quotas {
    pub fn new(cli: &Cli, accounts: &[Account], snapshot: Option<&Path>) -> Result<Self> {
        let mut quotas = Self {
            accounts: accounts.to_vec(),
            snapshot: snapshot.map(Path::to_owned),
            executable: std::env::current_exe()?,
            data_dir: cli.data_dir.clone(),
            main_home: cli.codex_home.clone(),
            reader: None,
            credit_expiry: false,
            next: accounts.len(),
            reports: BTreeMap::new(),
            error: None,
        };
        quotas.start()?;
        Ok(quotas)
    }

    pub fn get(&self, number: u32) -> Option<&AccountUsage> {
        self.reports.get(&number)
    }

    pub fn loading(&self) -> bool {
        self.reader.is_some() || self.next < self.accounts.len()
    }

    pub fn offline(&self) -> bool {
        self.snapshot.is_some()
    }

    pub fn set_credit_expiry(&mut self, requested: bool) {
        if self.offline() || self.credit_expiry == requested {
            return;
        }
        self.suspend();
        self.credit_expiry = requested;
        if requested {
            // Keep the existing cards visible while each slot's details arrive.
            self.next = 0;
        }
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Account actions need the same homes. Reap the reader now and retry its
    /// unfinished row if the dashboard returns to this roster.
    pub fn suspend(&mut self) {
        if self.reader.take().is_some() {
            self.next -= 1;
        }
    }

    fn cancel(&mut self) {
        self.next = self.accounts.len();
        self.reader = None;
    }

    pub fn reload(&mut self) {
        self.cancel();
        self.error = self.start().err().map(|e| format!("{e:#}"));
    }

    fn start(&mut self) -> Result<()> {
        if let Some(path) = &self.snapshot {
            let reports = compact::read_snapshot(path)?;
            let mut by_slot = BTreeMap::new();
            for report in reports {
                if let Some(n) = report.number {
                    ensure!(
                        by_slot.insert(n, report).is_none(),
                        "duplicate slot in usage snapshot"
                    );
                }
            }
            for a in &self.accounts {
                let report = by_slot
                    .remove(&a.number)
                    .context("No reading for this slot in the snapshot");
                self.reports.insert(a.number, self.for_slot(a, report));
            }
        } else {
            self.reports.clear();
            self.next = 0;
        }
        Ok(())
    }

    fn for_slot(&self, a: &Account, report: Result<AccountUsage>) -> AccountUsage {
        let result = report.and_then(|r| {
            let workspace = r
                .account_id
                .as_ref()
                .context("No verified owner for quota reading")?;
            let identity = Identity {
                account_id: workspace.clone(),
                user_id: r.user_id.clone(),
                email: r.email.clone(),
                plan: None,
                legacy_hint_unusable: false,
            };
            // Older snapshots omit userId. Only a unique saved owner match is usable.
            ensure!(
                r.number == Some(a.number)
                    && Store::account_for_identity_in(&self.accounts, &identity)?
                        .is_some_and(|owner| owner.number == a.number),
                "Reading belongs to a different account"
            );
            Ok(r)
        });
        result.unwrap_or_else(|e| AccountUsage {
            number: Some(a.number),
            alias: a.alias.clone(),
            account_id: None,
            user_id: None,
            email: None,
            fetched_at: String::new(),
            usage: None,
            error: Some(format!("{e:#}")),
        })
    }

    /// Advance the batch by at most one account. Call only while loading; poll
    /// reads a completed local report, never a live HTTP stream or terminal.
    pub fn poll(&mut self) -> bool {
        if !self.loading() {
            return false;
        }
        if let Some(reader) = &mut self.reader {
            match reader.child.try_wait() {
                Ok(None) => return false,
                Err(e) => {
                    self.cancel();
                    self.error = Some(format!("Could not check quota reader: {e}"));
                    return true;
                }
                Ok(Some(_)) => {}
            }
            let mut reader = self.reader.take().expect("active reader");
            let account = &self.accounts[self.next - 1];
            let report = (|| {
                reader.output.rewind()?;
                let mut reports = compact::read_reports(reader.output.try_clone()?)?;
                ensure!(reports.len() == 1, "expected one account report");
                Ok(reports.remove(0))
            })();
            self.reports
                .insert(account.number, self.for_slot(account, report));
        }
        if let Some(account) = self.accounts.get(self.next) {
            self.next += 1;
            match self.spawn(account.number) {
                Ok(reader) => self.reader = Some(reader),
                Err(e) => {
                    self.cancel();
                    self.error = Some(format!("Could not start quota reader: {e:#}"));
                }
            }
        }
        true
    }

    fn spawn(&self, number: u32) -> Result<Reader> {
        // A private anonymous file avoids a full stdout pipe blocking the child
        // while the dashboard is waiting for input. Nothing persists on exit.
        let output = tempfile::tempfile()?;
        let mut command = Command::new(&self.executable);
        if let Some(root) = &self.data_dir {
            command.arg("--data-dir").arg(root);
        }
        if let Some(main) = &self.main_home {
            command.arg("--codex-home").arg(main);
        }
        command.args(["usage", "--json"]);
        if self.credit_expiry {
            command.arg("--credit-expiry");
        }
        let child = command
            .arg(number.to_string())
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(output.try_clone()?)
            .spawn()?;
        Ok(Reader { child, output })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Action, Output};
    use serde_json::{Value, json};

    fn account(slot: u32) -> Account {
        Account {
            number: slot,
            home: PathBuf::from(format!("/fixture/{slot}")),
            alias: None,
            managed: true,
            enabled: true,
            share_history: false,
            identity: Some(Identity {
                account_id: "workspace".into(),
                user_id: Some(format!("member-{slot}")),
                email: Some("shared@example.test".into()),
                plan: None,
                legacy_hint_unusable: false,
            }),
        }
    }

    fn cli() -> Cli {
        Cli {
            data_dir: None,
            codex_home: None,
            codex_bin: None,
            stop_codex: false,
            command: Action::List(Output::default()),
        }
    }

    #[test]
    fn old_snapshot_needs_a_unique_owner_and_new_snapshot_can_disambiguate_members() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("snapshot.json");
        let accounts = [account(1), account(2)];
        let mut sample: Value =
            serde_json::from_str(include_str!("../tests/fixtures/usage-v1.json")).unwrap();
        for row in sample["accounts"].as_array_mut().unwrap() {
            row["accountId"] = json!("workspace");
            row["email"] = json!("shared@example.test");
        }
        sample["accounts"][1]["userId"] = json!("member-2");
        std::fs::write(&path, sample.to_string()).unwrap();
        let mut quotas = Quotas::new(&cli(), &accounts, Some(&path)).unwrap();
        assert!(quotas.offline() && !quotas.loading());
        assert!(
            quotas
                .get(1)
                .unwrap()
                .error
                .as_ref()
                .unwrap()
                .contains("ambiguous")
        );
        assert!(
            quotas
                .get(2)
                .unwrap()
                .usage
                .as_ref()
                .unwrap()
                .limit_reached
                .unwrap()
        );
        sample["accounts"][1]["userId"] = json!("member-1");
        std::fs::write(&path, sample.to_string()).unwrap();
        quotas.reload();
        assert!(
            quotas
                .get(2)
                .unwrap()
                .error
                .as_ref()
                .unwrap()
                .contains("different account")
        );
    }

    #[cfg(unix)]
    #[test]
    fn completed_reader_preserves_success_and_nonzero_account_reports() {
        use std::{
            fs,
            os::unix::fs::PermissionsExt,
            time::{Duration, Instant},
        };
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("dummy-xswap");
        let mut sample: Value =
            serde_json::from_str(include_str!("../tests/fixtures/usage-v1.json")).unwrap();
        for row in sample["accounts"].as_array_mut().unwrap() {
            let n = row["number"].as_u64().unwrap();
            row["accountId"] = json!("workspace");
            row["userId"] = json!(format!("member-{n}"));
            if n == 2 {
                row["usage"] = Value::Null;
                row["error"] = json!("fixture login expired");
            }
            fs::write(
                dir.path().join(n.to_string()),
                json!({"schemaVersion":1,"accounts":[row]}).to_string(),
            )
            .unwrap();
        }
        fs::write(
            &script,
            r#"#!/bin/sh
/bin/cat "${0%/*}/$3"
[ "$3" = 1 ]
"#,
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        let mut quotas = Quotas::new(&cli(), &[account(1), account(2)], None).unwrap();
        quotas.executable = script;
        let deadline = Instant::now() + Duration::from_secs(3);
        while quotas.loading() {
            assert!(Instant::now() < deadline);
            quotas.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!quotas.poll());
        assert!(quotas.get(1).unwrap().usage.is_some());
        assert_eq!(
            quotas.get(2).unwrap().error.as_deref(),
            Some("fixture login expired")
        );
    }

    #[cfg(unix)]
    #[test]
    fn suspending_reaps_reader_releases_lease_and_retries_its_slot() {
        use fs2::FileExt;
        use std::{
            ffi::CString,
            os::unix::{ffi::OsStrExt, process::CommandExt},
        };
        let fixture = tempfile::NamedTempFile::new().unwrap();
        let path = CString::new(fixture.path().as_os_str().as_bytes()).unwrap();
        let mut command = Command::new("/bin/cat");
        command.stdin(Stdio::piped());
        // Open the lease inside the reader, like xswap usage. A descriptor
        // opened in the test runner can also be inherited by unrelated forks.
        // SAFETY: open and flock use the prebuilt C string and no allocator.
        unsafe {
            command.pre_exec(move || {
                let fd = libc::open(path.as_ptr(), libc::O_RDONLY);
                if fd < 0 || libc::flock(fd, libc::LOCK_SH | libc::LOCK_NB) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        let pid = child.id();
        let mut quotas = Quotas::new(&cli(), &[account(1)], None).unwrap();
        quotas.next = 1;
        quotas.reader = Some(Reader {
            child,
            output: tempfile::tempfile().unwrap(),
        });
        assert!(fixture.as_file().try_lock_exclusive().is_err());
        quotas.suspend();
        assert!(quotas.loading());
        assert_eq!(quotas.next, 0);
        quotas.cancel();
        assert!(!quotas.loading());
        fixture.as_file().try_lock_exclusive().unwrap();
        let wait = unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(wait, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
}
