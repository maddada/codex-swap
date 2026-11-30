//! Confirm a complete, verifiable Linux session handoff before signalling anything.
mod discover;
mod supervisor;
mod terminals;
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
use terminals::Terminals;

pub fn should_offer(cli: &Cli) -> bool {
    cli.stop_policy() == StopCodex::Ask && io::stdin().is_terminal() && io::stderr().is_terminal()
}

pub fn validate_launch(args: &[OsString]) -> Result<()> {
    ensure!(
        crate::picker::interactive_terminal(),
        "--restartable requires an interactive terminal"
    );
    ensure!(
        args.is_empty()
            || matches!(args, [cmd, id] if cmd == "resume" && id.to_str().is_some_and(valid_uuid)),
        "--restartable supports an interactive launch or -- resume UUID"
    );
    Ok(())
}

/// The pane can start after another xswap invocation. Recheck the owner and
/// the effective global home under the same lock used to prepare the launch.
pub fn resume(cli: &Cli, slot: u32, owner: &str, uuid: &str) -> Result<()> {
    ensure!(valid_uuid(uuid), "invalid saved session UUID");
    let mut store = Store::open(cli)?;
    store.refuse_lease_stops();
    let live = store
        .live_account()?
        .context("main login no longer matches a saved account")?;
    let identity = auth::verify(&store.data.main_home, &live.identity)?;
    ensure!(
        live.number == slot && owner_key(&identity)? == owner,
        "global account changed before resume; check xswap status"
    );
    launch::run_in_store(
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

fn dispatch(
    sessions: &[Session],
    terminals: &mut Terminals,
    root: &Path,
    home: &Path,
    bin: &OsStr,
    slot: u32,
) -> Result<()> {
    let mut failures = Vec::new();
    let mut pending = Vec::new();
    for (i, s) in sessions.iter().enumerate() {
        match terminals.launch(i) {
            Ok(()) => pending.push((i, s)),
            Err(e) => failures.push(format!("{}: {e:#}", s.uuid)),
        }
    }
    let until = Instant::now() + Duration::from_secs(15);
    while !pending.is_empty() && Instant::now() < until {
        pending.retain(|(i, s)| {
            let verified = terminals
                .pane_pid(*i)
                .ok()
                .and_then(|pid| {
                    supervised_child(root, pid)
                        .ok()
                        .map(|child| child.unwrap_or(pid))
                })
                .and_then(|pid| discover::discover(&[pid], home, bin).ok())
                .is_some_and(|found| found.iter().any(|r| r.same_rollout(s)));
            if verified {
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
        "Global account switched to slot {slot}; inspect the resume windows: {}",
        failures.join(", ")
    );
    Ok(())
}

pub struct Plan {
    sessions: Vec<Session>,
    handles: Vec<Process>,
    markers: Vec<Option<supervisor::Launcher>>,
}

impl Plan {
    pub fn inspect(cli: &Cli, store: &Store) -> Result<Option<Self>> {
        let bin = store.codex_bin(cli);
        let pids = platform::codex_pids(&bin)?;
        if pids.is_empty() {
            return Ok(None);
        }
        if cli.stop_policy() == StopCodex::Never {
            return Err(BlockedSessions(
                pids.iter()
                    .map(|&p| discover::blocker(p, "XSWAP_STOP_CODEX=never forbids stopping it"))
                    .collect(),
            )
            .into());
        }
        ensure!(
            io::stdin().is_terminal() && io::stderr().is_terminal(),
            "switch --restart-sessions needs a terminal to confirm the sessions to interrupt"
        );
        let inspected = discover::inspect_group(&pids, &store.data.main_home, |history, pid| {
            let handle = Process::pin(pid)?;
            let session = history.session(pid, &bin)?;
            let marker = supervisor::marker(&store.root, pid)?;
            Ok((session, (handle, marker)))
        })
        .context("Restart preflight failed; no processes stopped")?;
        let (sessions, terminals): (Vec<_>, Vec<_>) = inspected.into_iter().unzip();
        let (handles, markers) = terminals.into_iter().unzip();
        Ok(Some(Self {
            sessions,
            handles,
            markers,
        }))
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
                        "another process holds an account lease; no sessions were stopped"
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
                .map(|s| (s.pid, s.uuid.as_str(), s.cwd.as_path()))
                .collect::<Vec<_>>();
            return crate::dashboard::confirm_restart(
                target.number,
                target.alias.as_deref(),
                &rows,
                prompt,
            );
        }
        let label = target
            .alias
            .as_ref()
            .map(|a| format!(" ({a:?})"))
            .unwrap_or_default();
        eprintln!(
            "Switch to slot {}{label} and restart {} Codex session(s) in tmux?",
            target.number,
            self.sessions.len()
        );
        for s in &self.sessions {
            eprintln!(
                "  PID {}  {}  cwd {:?}  terminal {:?}",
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

    fn save_recovery(&self, root: &Path, home: &Path, attach: &str, slot: u32) -> Result<PathBuf> {
        let mut log = tempfile::Builder::new()
            .prefix("resume-")
            .suffix(".json")
            .tempfile_in(root)?;
        let sessions = self
            .sessions
            .iter()
            .map(|s| SavedSession {
                uuid: s.uuid.clone(),
                cwd: s.cwd.clone(),
                old_pid: s.pid,
                terminal: s.tty.clone(),
            })
            .collect();
        serde_json::to_writer_pretty(
            &mut log,
            &Recovery {
                sessions,
                main_home: home.to_owned(),
                target_slot: slot,
                attach: attach.to_owned(),
            },
        )?;
        log.as_file().sync_all()?;
        let (_, path) = log.keep()?;
        fs::File::open(root)?.sync_all()?;
        Ok(path)
    }

    pub fn switch(
        self,
        cli: &Cli,
        store: Store,
        target: Account,
        default: Option<u32>,
        prompt: Option<crate::dashboard::RestartPrompt>,
    ) -> Result<String> {
        let bin = store.codex_bin(cli);
        let root = store.root.clone();
        let home = store.data.main_home.clone();
        let current = auth::identity(&home)?;
        let launch_default = store.data.default;
        let credential_home = store
            .effective_account(&target, store.live_account()?.as_ref())
            .home;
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
        let program = crate::launcher::resolve_binary(&bin)?;
        let entries = self
            .sessions
            .iter()
            .map(|s| (s.uuid.as_str(), s.cwd.as_path(), s.pid))
            .collect::<Vec<_>>();
        let tmux =
            executable(OsStr::new("tmux")).context("tmux is required to restart sessions")?;
        let mut terminals = Terminals::reserve(&root, &entries)?;
        let attach = terminals.attach_command();
        let exe = std::env::current_exe()?;
        let mut tickets = Vec::new();
        for (i, (s, marker)) in self.sessions.iter().zip(&self.markers).enumerate() {
            let args = [
                OsString::from("--data-dir"),
                root.as_os_str().to_owned(),
                "--codex-home".into(),
                home.as_os_str().to_owned(),
                "--codex-bin".into(),
                program.as_os_str().to_owned(),
                "resume-switched".into(),
                target.number.to_string().into(),
                target_key.clone().into(),
                s.uuid.clone().into(),
            ];
            terminals.stage(i, &exe, &args)?;
            let ticket = match marker {
                Some(marker) if !marker.pane => {
                    let (socket, session) = terminals.client_target(i)?;
                    Some((
                        marker.dir.join("attach.json"),
                        supervisor::Ticket {
                            tmux: tmux.clone(),
                            child: s.pid,
                            socket,
                            session,
                        },
                    ))
                }
                _ => None,
            };
            tickets.push(ticket);
        }
        let pids = platform::codex_pids(&bin)?;
        ensure!(
            discover::discover(&pids, &home, &bin)? == self.sessions,
            "session list changed; no process was stopped"
        );
        for ((s, handle), marker) in self.sessions.iter().zip(&self.handles).zip(&self.markers) {
            ensure!(
                supervisor::marker(&root, s.pid)? == *marker,
                "terminal supervisor changed"
            );
            handle.signal(0)?;
        }
        let mut busy = self.check_leases(&store)?;
        let receipt = self.save_recovery(&root, &home, &attach, target.number)?;
        terminals.preserve();
        eprintln!("Recovery list: {receipt:?}\n{attach}");
        let handoff = (|| -> Result<()> {
            for ((s, handle), ticket) in self.sessions.iter().zip(&self.handles).zip(&tickets) {
                // A still-live process may have changed threads since the batch scan.
                ensure!(
                    discover::discover(&[s.pid], &home, &bin)?.first() == Some(s),
                    "PID {} changed sessions; stopping the batch",
                    s.pid
                );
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
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let waiting = !platform::codex_pids(&bin)?.is_empty();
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
            for s in &self.sessions {
                s.verify_saved()?;
            }
            ensure!(
                same_owner(&auth::identity(&home)?, &current)
                    && owner_key(&auth::verify(&credential_home, &target.identity)?)? == target_key,
                "account identity changed while stopping Codex; inspect the saved sessions before switching"
            );
            account_state::install_global(cli, store, &target, default, StopCodex::Never)?;
            dispatch(
                &self.sessions,
                &mut terminals,
                &root,
                &home,
                &bin,
                target.number,
            )?;
            let originals = tickets.iter().enumerate().filter_map(|(i, ticket)| {
                let (_, ticket) = ticket.as_ref()?;
                let launcher = self.markers[i].as_ref()?;
                Some((i, launcher.pid, &self.sessions[i], ticket.session.as_str()))
            });
            terminals.verify_clients(originals, target.number)?;
            Ok(())
        })();
        if let Err(error) = handoff {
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
            return Err(error).with_context(|| {
                format!(
                    "Inspect xswap status and the per-session recovery list {receipt:?}; {attach}"
                )
            });
        }
        Ok(format!(
            "Resumed {} session(s) on slot {}. {attach}",
            self.sessions.len(),
            target.number
        ))
    }
}
