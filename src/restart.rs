//! Confirm a complete, verifiable Linux session handoff before signalling anything.
mod detached;
mod discover;
mod handoff;
mod in_place;
mod program;
mod selection;
mod signals;
mod supervisor;
pub use selection::{pick, sessions};
mod terminals;
pub(crate) use detached::resume as resume_detached;
pub(crate) use in_place::resume_terminal;
pub(crate) use supervisor::{supervise, supervised_child};

use crate::auth::owner_key;
use crate::restart_receipt::{Recovery, SavedSession, valid_uuid};
use crate::{
    account_state, auth,
    cli::{Cli, StopCodex},
    launch, platform,
    store::{Account, Store},
};
use anyhow::{Context, Result, ensure};
pub(crate) use discover::BlockedSessions;
use discover::Session;
use handoff::Handoff;
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, IsTerminal, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::PermissionsExt,
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const WRITER_TIMEOUT: Duration = Duration::from_secs(15);
const MANUAL_RESUME: &str = "If the original terminal no longer has a writer, use `xswap run ACCOUNT --restartable -- resume UUID` from the saved project.";

pub fn should_offer(cli: &Cli) -> bool {
    cli.stop_policy() == StopCodex::Ask && io::stdin().is_terminal() && io::stderr().is_terminal()
}

pub fn validate_launch(args: &[OsString]) -> Result<()> {
    ensure!(
        crate::picker::interactive_terminal(),
        "--restartable requires an interactive terminal"
    );
    let args = match args {
        [flag, rest @ ..] if flag == "--no-daemon" => rest,
        _ => args,
    };
    ensure!(
        args.is_empty()
            || matches!(args, [cmd, id] if cmd == "resume" && id.to_str().is_some_and(valid_uuid)),
        "--restartable supports an interactive launch or -- resume UUID"
    );
    Ok(())
}

/// The pane can start after another xswap invocation. Recheck the owner and
/// the effective global home under the same lock used to prepare the launch.
pub fn resume(cli: &Cli, slot: u32, owner: &str, uuid: &str, independent: bool) -> Result<()> {
    prepare_resume(cli, slot, owner, uuid, independent)?.execute()
}

fn prepare_resume(
    cli: &Cli,
    slot: u32,
    owner: &str,
    uuid: &str,
    independent: bool,
) -> Result<launch::Prepared> {
    ensure!(valid_uuid(uuid), "invalid saved session UUID");
    let mut store = Store::open(cli)?;
    store.refuse_lease_stops();
    let live = store.live_account()?;
    let saved = store.resolve(&slot.to_string())?;
    let effective = store.effective_account(&saved, live.as_ref());
    let identity = auth::verify(&effective.home, &saved.identity)?;
    ensure!(
        (independent || live.as_ref().is_some_and(|a| a.number == slot))
            && effective.share_history
            && owner_key(&identity)? == owner,
        "account or shared history changed before resume; check xswap status"
    );
    launch::prepare_in_store(
        cli,
        store,
        Some(&slot.to_string()),
        launch::Mode::Account,
        &["--no-daemon".into(), "resume".into(), uuid.into()],
    )
}

struct Process(OwnedFd);

impl Process {
    fn pin(pid: u32) -> Result<Self> {
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0u32) };
        if fd < 0 {
            return Err(io::Error::last_os_error())
                .context("automatic restart requires Linux pidfd support");
        }
        let proc = Self(unsafe { OwnedFd::from_raw_fd(fd as i32) });
        proc.signal(0)?;
        Ok(proc)
    }

    fn running(&self) -> bool {
        let mut poll = libc::pollfd {
            fd: self.0.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        unsafe { libc::poll(&mut poll, 1, 0) == 0 }
    }

    fn signal(&self, sig: i32) -> Result<()> {
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                sig,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error()).context("signal confirmed Codex process");
        }
        Ok(())
    }
}

fn executable(binary: &OsStr) -> Result<PathBuf> {
    let path = Path::new(binary);
    let executable = |p: &Path| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if path.components().count() > 1 || path.is_absolute() {
        let path = std::path::absolute(path)?;
        ensure!(
            executable(&path),
            "configured Codex executable is unavailable"
        );
        return Ok(path);
    }
    let path = std::env::var_os("PATH").context("PATH is missing")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(binary))
        .find(|p| executable(p))
        .map(std::path::absolute)
        .transpose()?
        .context("could not find configured Codex executable on PATH")
}

fn same_owner(a: &Option<auth::Identity>, b: &Option<auth::Identity>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.same_owner(b),
        _ => false,
    }
}

struct Journal {
    path: PathBuf,
    data: Recovery,
}
impl Journal {
    fn save(&self) {
        // Once stopping starts, a journal update failure must not prevent resume.
        if let Err(e) = crate::fsutil::atomic_json(&self.path, &self.data) {
            eprintln!("Could not update recovery progress: {e:#}");
        }
    }
    fn mark(&mut self, i: usize, state: &str) {
        self.data.sessions[i].progress = Some(state.into());
        self.save();
    }
}

fn verified_writer(
    terminals: &mut Handoff,
    i: usize,
    root: &Path,
    home: &Path,
    bin: &OsStr,
    s: &Session,
) -> bool {
    let Ok(pid) = terminals.writer(i, root) else {
        return false;
    };
    let verified = discover::discover(&[pid], home, bin, root)
        .is_ok_and(|found| found.iter().any(|r| r.same_rollout(s)));
    if verified {
        terminals.verified(i, pid, &s.uuid);
    }
    verified
}

fn dispatch(
    sessions: &[Session],
    terminals: &mut Handoff,
    root: &Path,
    home: &Path,
    bin: &OsStr,
    journal: &mut Journal,
) -> Result<()> {
    let slot = journal.data.target_slot;
    let independent = journal.data.independent;
    let mut failures = Vec::new();
    let mut pending = Vec::new();
    for (i, s) in sessions.iter().enumerate() {
        match terminals.launch(i) {
            Ok(()) => {
                journal.mark(i, "dispatched");
                pending.push((i, s));
            }
            Err(e) => failures.push(format!("{}: {e:#}", s.uuid)),
        }
    }
    let until = Instant::now() + WRITER_TIMEOUT;
    while !pending.is_empty() && Instant::now() < until {
        pending.retain(|(i, s)| {
            if terminals.failed(*i) {
                failures.push(format!(
                    "{}: Codex exited, resumed writer not confirmed",
                    s.uuid
                ));
                return false;
            }
            let verified = verified_writer(terminals, *i, root, home, bin, s);
            if verified {
                journal.mark(*i, "writerVerified");
                eprintln!("Verified resumed {}  cwd {:?}", s.uuid, s.cwd);
            }
            !verified
        });
        if !pending.is_empty() {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    failures.extend(
        pending
            .iter()
            .map(|(_, s)| format!("{}: dispatched, resumed writer not confirmed", s.uuid)),
    );
    ensure!(
        failures.is_empty(),
        "{}; inspect the resume terminals: {}",
        if independent {
            format!("Session move to slot {slot} incomplete")
        } else {
            format!("Global account switched to slot {slot}")
        },
        failures.join(", ")
    );
    Ok(())
}

pub struct Plan {
    sessions: Vec<Session>,
    handles: Vec<Process>,
    markers: Vec<Option<supervisor::Launcher>>,
    independent: bool,
    origins: Vec<selection::Origin>,
}

impl Plan {
    pub fn inspect(cli: &Cli, store: &Store) -> Result<Option<Self>> {
        let bin = store.codex_bin(cli);
        let pids = platform::codex_pids(&bin)?;
        if pids.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self::inspect_pids(cli, store, &pids, false)?))
    }

    fn inspect_pids(cli: &Cli, store: &Store, pids: &[u32], independent: bool) -> Result<Self> {
        let bin = store.codex_bin(cli);
        if cli.stop_policy() == StopCodex::Never {
            return Err(BlockedSessions(
                pids.iter()
                    .map(|&p| discover::blocker(p, "XSWAP_STOP_CODEX=never forbids stopping it"))
                    .collect(),
            )
            .into());
        }
        let inspected = discover::inspect_group(pids, &store.data.main_home, |history, pid| {
            let handle = Process::pin(pid)?;
            let session = history.session(pid, &bin, &store.root)?;
            let marker = supervisor::marker(&store.root, pid)?;
            let origin = selection::origin(store, &session, marker.as_ref())?;
            Ok((session, (handle, marker, origin)))
        })
        .context("Restart preflight failed; no processes stopped")?;
        let (sessions, terminals): (Vec<_>, Vec<_>) = inspected.into_iter().unzip();
        let mut plan = Self {
            sessions,
            handles: Vec::new(),
            markers: Vec::new(),
            origins: Vec::new(),
            independent,
        };
        for (handle, marker, origin) in terminals {
            plan.handles.push(handle);
            plan.markers.push(marker);
            plan.origins.push(origin);
        }
        Ok(plan)
    }

    /// Non-Codex holders (including background tools from older/direct launches)
    /// must be discovered before any member of the confirmed group is stopped.
    fn check_leases(&self, store: &Store) -> Result<Vec<PathBuf>> {
        let allowed: std::collections::BTreeSet<_> = self
            .sessions
            .iter()
            .map(|s| s.pid)
            .chain(self.markers.iter().flatten().map(|m| m.pid))
            .collect();
        let homes: std::collections::BTreeSet<_> = std::iter::once(&store.data.main_home)
            .chain(store.data.accounts.iter().map(|a| &a.home))
            .collect();
        let mut busy = Vec::new();
        for home in homes {
            let path = store.lease_path(home)?;
            match crate::fsutil::lock(&path, true, false) {
                Ok(_) => (),
                Err(e) if crate::fsutil::contended(&e) => {
                    let holders = platform::lease_holders(&path);
                    ensure!(
                        !holders.is_empty() && holders.iter().all(|pid| allowed.contains(pid)),
                        "another process holds an account lease (PIDs {holders:?}); no sessions were stopped"
                    );
                    busy.push(path);
                }
                Err(e) => return Err(e),
            }
        }
        Ok(busy)
    }

    fn confirm(
        &self,
        target: &Account,
        prompt: Option<crate::dashboard::RestartPrompt>,
    ) -> Result<bool> {
        if let Some(prompt) = prompt {
            let rows = self
                .sessions
                .iter()
                .enumerate()
                .map(|(i, s)| (s.pid, s.uuid.as_str(), s.cwd.as_path(), self.route(i)))
                .collect::<Vec<_>>();
            return crate::dashboard::confirm_restart(
                target.number,
                target.alias.as_deref(),
                &rows,
                prompt,
                self.independent,
            );
        }
        if self.independent {
            eprintln!(
                "Only the listed sessions move. Main login and launch default stay unchanged."
            );
        }
        let label = target
            .alias
            .as_ref()
            .map(|a| format!(" ({a:?})"))
            .unwrap_or_default();
        eprintln!(
            "Switch to slot {}{label} and restart {} Codex session(s)?",
            target.number,
            self.sessions.len()
        );
        for (i, s) in self.sessions.iter().enumerate() {
            let route = self.route(i);
            eprintln!(
                "  PID {}  {}  cwd {:?}  terminal {:?}  ({route})",
                s.pid, s.uuid, s.cwd, s.tty
            );
        }
        eprintln!(
            "This interrupts the current turns. Resume opens the saved conversations; running tools and unsent input are not replayed."
        );
        eprint!("Stop, switch and resume these exact sessions? [y/N] ");
        io::stderr().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        Ok(matches!(
            answer.trim().to_ascii_lowercase().as_str(),
            "y" | "yes"
        ))
    }

    fn save_recovery(&self, root: &Path, home: &Path, attach: &str, slot: u32) -> Result<Journal> {
        let mut log = tempfile::Builder::new()
            .prefix("resume-")
            .suffix(".json")
            .tempfile_in(root)?;
        let sessions = self
            .sessions
            .iter()
            .zip(&self.origins)
            .map(|(s, origin)| SavedSession {
                source_slot: Some(origin.slot),
                progress: Some("prepared".into()),
                uuid: s.uuid.clone(),
                cwd: s.cwd.clone(),
                old_pid: s.pid,
                terminal: s.tty.clone(),
            })
            .collect();
        let data = Recovery {
            independent: self.independent,
            global_committed: false,
            sessions,
            main_home: home.to_owned(),
            target_slot: slot,
            attach: attach.to_owned(),
        };
        serde_json::to_writer_pretty(&mut log, &data)?;
        log.as_file().sync_all()?;
        let (_, path) = log.keep()?;
        fs::File::open(root)?.sync_all()?;
        Ok(Journal { path, data })
    }

    pub fn switch(
        self,
        cli: &Cli,
        store: Store,
        target: Account,
        default: Option<u32>,
        prompt: Option<crate::dashboard::RestartPrompt>,
    ) -> Result<String> {
        ensure!(
            io::stdin().is_terminal() && io::stderr().is_terminal(),
            "restart needs a terminal to confirm the sessions to interrupt"
        );
        if !self.independent {
            self.check_leases(&store)?;
        }
        let bin = store.codex_bin(cli);
        let root = store.root.clone();
        let home = store.data.main_home.clone();
        let current = auth::identity(&home)?;
        let launch_default = store.data.default;
        let effective = store.effective_account(&target, store.live_account()?.as_ref());
        if self.independent {
            ensure!(
                effective.share_history,
                "target has private history; enable shared history with xswap run {} --restartable first",
                target.number
            );
            let _lease = store.usage_lease(&effective.home)?;
        }
        let credential_home = effective.home;
        let target_key = owner_key(&auth::verify(&credential_home, &target.identity)?)?;
        drop(store);

        ensure!(
            self.confirm(&target, prompt)?,
            "restart cancelled; no process was stopped"
        );

        let mut store = Store::open(cli)?;
        store.refuse_lease_stops();
        let selected = store.resolve(&target.number.to_string())?;
        ensure!(
            store.root == root
                && store.data.main_home == home
                && bin == store.codex_bin(cli)
                && selected == target
                && store.data.default == launch_default
                && same_owner(&auth::identity(&home)?, &current),
            "account selection changed; no process was stopped"
        );
        launch::validate_file_store(&home)?;
        ensure!(
            owner_key(&auth::verify(&credential_home, &target.identity)?)? == target_key,
            "target credentials changed; no process was stopped"
        );
        let mut terminals = Handoff::reserve(&root, &self)?;
        let exe = std::env::current_exe()?;
        let mut tickets = Vec::new();
        let mut fallback = Vec::new();
        for (i, s) in self.sessions.iter().enumerate() {
            let mut args = vec![
                OsString::from("--data-dir"),
                root.as_os_str().to_owned(),
                "--codex-home".into(),
                home.as_os_str().to_owned(),
                "--codex-bin".into(),
                self.origins[i].program.path.as_os_str().to_owned(),
                "resume-switched".into(),
            ];
            let mut original = args.clone();
            args.extend([
                OsString::from(target.number.to_string()),
                target_key.clone().into(),
                s.uuid.clone().into(),
            ]);
            original.extend([
                self.origins[i].slot.to_string().into(),
                self.origins[i].key.clone().into(),
                s.uuid.clone().into(),
                "--independent".into(),
            ]);
            fallback.push(original);
            if self.independent {
                args.push("--independent".into());
            }
            tickets.push(terminals.stage(&self, i, &root, &exe, &args)?);
        }
        let attach = terminals.destinations(true);
        let pids = if self.independent {
            self.sessions.iter().map(|s| s.pid).collect()
        } else {
            platform::codex_pids(&bin)?
        };
        ensure!(
            discover::discover(&pids, &home, &bin, &root)? == self.sessions,
            "session list changed; no process was stopped"
        );
        for ((s, handle), marker) in self.sessions.iter().zip(&self.handles).zip(&self.markers) {
            ensure!(
                supervisor::marker(&root, s.pid)? == *marker,
                "terminal supervisor changed"
            );
            handle.signal(0)?;
        }
        for (i, (s, expected)) in self.sessions.iter().zip(&self.origins).enumerate() {
            let now = selection::origin(&store, s, self.markers[i].as_ref())?;
            ensure!(
                now.terminal == expected.terminal && now.program == expected.program,
                "terminal or Codex installation changed; no process was stopped"
            );
            ensure!(
                now.key == expected.key && now.slot == expected.slot,
                "source account changed; no process was stopped"
            );
        }
        let mut busy = if self.independent {
            let effective = store.effective_account(&selected, store.live_account()?.as_ref());
            ensure!(
                effective.home == credential_home && effective.share_history,
                "target changed; retry"
            );
            let _lease = store.usage_lease(&credential_home)?;
            if credential_home != home {
                crate::sharing::history(&home, &credential_home)?;
                if selected.managed {
                    crate::sharing::config(&home, &credential_home)?;
                }
            }
            Vec::new()
        } else {
            self.check_leases(&store)?
        };
        let mut journal = self.save_recovery(&root, &home, &attach, target.number)?;
        let receipt = journal.path.clone();
        let mut signalled = 0;
        terminals.preserve();
        eprintln!("Recovery list: {receipt:?}\n{attach}");
        let handoff = (|| -> Result<()> {
            for ((s, handle), ticket) in self.sessions.iter().zip(&self.handles).zip(&tickets) {
                // A still-live process may have changed threads since the batch scan.
                ensure!(
                    discover::discover(&[s.pid], &home, &bin, &root)?.first() == Some(s),
                    "PID {} changed sessions; stopping the batch",
                    s.pid
                );
                self.origins[signalled].program.verify()?;
                if let Some((path, data)) = ticket {
                    // A previous switch may have exited before retracting its ticket.
                    // The registry lock and live marker identify this exact supervisor.
                    crate::fsutil::atomic_json(path, data)?;
                }
                if let Err(e) = handle.signal(libc::SIGTERM) {
                    if let Some((path, _)) = ticket {
                        let _ = fs::remove_file(path);
                    }
                    return Err(e);
                }
                journal.mark(signalled, "stopRequested");
                signalled += 1;
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let waiting = if self.independent {
                    self.handles.iter().any(Process::running)
                } else {
                    !platform::codex_pids(&bin)?.is_empty()
                };
                for (i, handle) in self.handles.iter().enumerate() {
                    if !handle.running()
                        && journal.data.sessions[i].progress.as_deref() == Some("stopRequested")
                    {
                        journal.mark(i, "stopped");
                    }
                }
                busy.retain(|path| crate::fsutil::lock(path, true, false).is_err());
                if !waiting && busy.is_empty() {
                    break;
                }
                ensure!(
                    Instant::now() < deadline,
                    "Codex is still running; no further process was stopped"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
            terminals.connect()?;
            for (s, origin) in self.sessions.iter().zip(&self.origins) {
                s.verify_saved()?;
                origin.program.verify()?;
            }
            ensure!(
                same_owner(&auth::identity(&home)?, &current)
                    && owner_key(&auth::verify(&credential_home, &target.identity)?)? == target_key,
                "account identity changed while stopping Codex; inspect the saved sessions before switching"
            );
            if self.independent {
                drop(store);
            } else {
                account_state::install_global(cli, store, &target, default, StopCodex::Never)?;
                journal.data.global_committed = true;
                journal.save();
            }
            dispatch(
                &self.sessions,
                &mut terminals,
                &root,
                &home,
                &bin,
                &mut journal,
            )?;
            Ok(())
        })();
        if let Err(error) = handoff {
            // A later member can fail its final checks while earlier members
            // are still exiting. Give only the signalled members time to drain.
            if signalled < self.handles.len() {
                let until = Instant::now() + Duration::from_secs(10);
                while self.handles[..signalled].iter().any(Process::running)
                    && Instant::now() < until
                {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            for (handle, ticket) in self.handles.iter().zip(&tickets) {
                if let Some((path, ticket)) = ticket {
                    if handle.running() {
                        ticket.retract(path);
                    }
                }
            }
            if self.handles.iter().all(Process::running) {
                terminals.discard();
                let _ = fs::remove_file(&receipt);
                return Err(error)
                    .context("Original sessions are still running; retry the switch when ready");
            }
            let mut notes = Vec::new();
            for (i, original_args) in fallback.iter().take(signalled).enumerate() {
                let s = &self.sessions[i];
                if self.handles[i].running() {
                    journal.mark(i, "originalRunning");
                    continue;
                }
                if matches!(
                    journal.data.sessions[i].progress.as_deref(),
                    Some("writerVerified" | "reattached")
                ) {
                    continue;
                }
                let recovered = (|| -> Result<()> {
                    let store = Store::open(cli)?;
                    ensure!(
                        store.root == root && store.data.main_home == home,
                        "registry changed"
                    );
                    let origin = &self.origins[i];
                    origin.program.verify()?;
                    let account = store.resolve(&origin.slot.to_string())?;
                    let effective =
                        store.effective_account(&account, store.live_account()?.as_ref());
                    ensure!(
                        effective.share_history
                            && owner_key(&auth::verify(&effective.home, &account.identity)?)?
                                == origin.key,
                        "original login or history unavailable"
                    );
                    s.verify_saved()?;
                    let lock = home
                        .join("thread-writer-locks")
                        .join(format!("{}.lock", s.uuid));
                    crate::fsutil::regular(&lock)?;
                    let writer = crate::fsutil::lock(&lock, true, false)
                        .context("another writer owns the saved thread")?;
                    drop((writer, store));
                    terminals.recover(i, &exe, original_args)?;
                    let deadline = Instant::now() + WRITER_TIMEOUT;
                    while !verified_writer(&mut terminals, i, &root, &home, &bin, s) {
                        ensure!(
                            !terminals.failed(i) && Instant::now() < deadline,
                            "original writer not confirmed"
                        );
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    Ok(())
                })();
                match recovered {
                    Ok(()) => {
                        journal.mark(i, "originalRestored");
                        notes.push(format!(
                            "Restored {} on original slot {}",
                            s.uuid, self.origins[i].slot
                        ));
                    }
                    Err(e) => {
                        journal.mark(i, "manualCheck");
                        notes.push(format!("{} needs manual attention: {e:#}", s.uuid));
                    }
                }
            }
            notes.append(&mut terminals.warnings);
            let recovery = notes.join("\n");
            return Err(error).with_context(|| {
                format!(
                    "{recovery}\nInspect xswap status and the per-session recovery list {receipt:?}; {attach}"
                )
            });
        }
        Ok(format!(
            "Resumed {} session(s) on slot {}. {}",
            self.sessions.len(),
            target.number,
            terminals.destinations(false)
        ))
    }
}
