//! A foreground launcher keeps the user's original terminal available while
//! Codex exits and reconnects it only for an explicitly confirmed handoff.
use anyhow::{Context, Result, ensure};
use fs2::FileExt as _;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Write},
    os::fd::AsRawFd,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, PermissionsExt},
        process::{CommandExt, ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};

const MARKER: &str = ".restart-client-";

/// Clears the markers of launchers that were killed, which could not remove them.
///
/// A launcher holds its marker locked, so one whose number means nothing here (another container
/// sharing this data folder) keeps it. One from before the lock is known by its live process.
fn clear_abandoned(root: &Path) {
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| name.starts_with(MARKER)) else {
            continue;
        };
        let pid = name[MARKER.len()..]
            .split('-')
            .next()
            .and_then(|pid| pid.parse().ok());
        let Some(pid) = pid else { continue };
        if marker_name(pid).is_ok_and(|live| live == name) {
            continue;
        }
        let path = entry.path();
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        if File::open(&path).is_ok_and(|dir| dir.try_lock_exclusive().is_ok()) {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

fn marker_name(pid: u32) -> Result<String> {
    let stat = fs::read(format!("/proc/{pid}/stat"))?;
    let end = stat
        .iter()
        .rposition(|b| *b == b')')
        .context("invalid process stat")?;
    let birth: u64 = std::str::from_utf8(&stat[end + 1..])?
        .split_whitespace()
        .nth(19)
        .context("missing process start time")?
        .parse()?;
    Ok(format!("{MARKER}{pid}-{birth}"))
}

/// This protocol is owned by the user-private registry. The live process must
/// still have its unique pid/birth marker directory open at the advertised fd.
/// An atomic upgrade of the xswap executable does not change that proof.
#[derive(Serialize, Deserialize)]
struct Registration {
    protocol: u32,
    directory_fd: i32,
    pane: bool,
    #[serde(default)]
    in_place: bool,
    // Version 1's original in_place capability was limited to Herdr.
    #[serde(default)]
    native_terminal: bool,
    #[serde(default)]
    program: Option<Vec<u8>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Launcher {
    pub(super) pid: u32,
    pub(super) dir: PathBuf,
    pub(super) pane: bool,
    pub(super) in_place: bool,
    pub(super) native_terminal: bool,
    pub(super) program: Option<PathBuf>,
}

fn registered(root: &Path, pid: u32) -> Result<Option<Launcher>> {
    let dir = root.join(marker_name(pid)?);
    let meta = match fs::symlink_metadata(&dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "invalid restartable launch marker"
    );
    let registration: Registration =
        serde_json::from_slice(&fs::read(dir.join("supervisor.json")).context(
            "this running supervisor predates the handoff protocol; finish it before switching",
        )?)?;
    ensure!(
        registration.protocol == 1,
        "unsupported running supervisor protocol"
    );
    let held = fs::metadata(format!("/proc/{pid}/fd/{}", registration.directory_fd))?;
    ensure!(
        (held.dev(), held.ino()) == (meta.dev(), meta.ino()),
        "stale terminal supervisor registration"
    );
    Ok(Some(Launcher {
        pid,
        dir,
        pane: registration.pane,
        in_place: registration.in_place,
        native_terminal: registration.native_terminal,
        program: registration
            .program
            .map(std::ffi::OsString::from_vec)
            .map(PathBuf::from),
    }))
}

pub(crate) fn supervised_child(root: &Path, pid: u32) -> Result<Option<u32>> {
    if registered(root, pid)?.is_none() {
        return Ok(None);
    }
    let children = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))?;
    let mut pids = children.split_whitespace();
    let child = pids
        .next()
        .context("supervisor is not waiting on Codex")?
        .parse()?;
    ensure!(pids.next().is_none(), "ambiguous supervisor children");
    Ok(Some(child))
}

pub(super) fn marker(root: &Path, child: u32) -> Result<Option<Launcher>> {
    if unsafe { libc::getsid(child as i32) } == child as i32 {
        return Ok(None);
    }
    let status = fs::read_to_string(format!("/proc/{child}/status"))?;
    let parent: u32 = status
        .lines()
        .find_map(|s| s.strip_prefix("PPid:"))
        .context("missing terminal parent")?
        .trim()
        .parse()?;
    registered(root, parent)?.map(Some).with_context(|| format!(
        "PID {child} has no restartable terminal supervisor; launch it using xswap run --restartable"
    ))
}

// Keep the original JSON shape for already-running tmux-only supervisors.
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Ticket {
    Tmux {
        child: u32,
        socket: PathBuf,
        session: String,
        tmux: PathBuf,
    },
    InPlace {
        child: u32,
        directory: PathBuf,
    },
}

impl Ticket {
    fn recovery_hint(&self) -> &'static str {
        match self {
            Self::InPlace { .. } => super::MANUAL_RESUME,
            Self::Tmux { .. } => "Use the attach command printed by xswap switch.",
        }
    }

    /// A delayed child exit must not consume the ticket of an aborted switch.
    /// Leave another transaction's ticket (and an exited child's ticket) alone.
    pub(super) fn retract(&self, path: &Path) {
        if fs::read(path)
            .ok()
            .and_then(|v| serde_json::from_slice::<Self>(&v).ok())
            .as_ref()
            == Some(self)
        {
            let _ = fs::remove_file(path);
        }
    }

    fn attach(self, expected: u32) -> Result<Outcome> {
        let (child, socket, session, tmux) = match self {
            Self::InPlace { child, directory } => {
                ensure!(child == expected, "terminal restart ticket is stale");
                return Ok(Outcome::Restart(directory));
            }
            Self::Tmux {
                child,
                socket,
                session,
                tmux,
            } => (child, socket, session, tmux),
        };
        ensure!(child == expected, "terminal restart ticket is stale");
        super::terminals::validate_socket(&socket)?;
        ensure!(
            session
                .strip_prefix("xswap-original-")
                .is_some_and(|n| n.parse::<usize>().is_ok()),
            "invalid original-terminal attach target"
        );
        ensure!(tmux.is_absolute(), "invalid tmux executable path");
        let err = Command::new(&tmux)
            .arg("-S")
            .arg(&socket)
            .args(["attach-session", "-t", &session])
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .exec();
        Err(err).with_context(|| {
            format!(
                "attach to resumed Codex with tmux -S {} attach-session -t {}",
                socket.display(),
                session
            )
        })
    }
}

pub(super) enum Outcome {
    Restart(PathBuf),
    Exited(ExitStatus),
}

pub(super) fn exit(status: ExitStatus) -> ! {
    std::process::exit(
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)),
    )
}

pub(crate) fn supervise(prepared: crate::launch::Prepared, pane: bool) -> Result<()> {
    match run_once(prepared, pane)? {
        Outcome::Restart(dir) => super::in_place::resume_terminal(dir),
        Outcome::Exited(status) => exit(status),
    }
}

pub(super) fn run_once(prepared: crate::launch::Prepared, pane: bool) -> Result<Outcome> {
    let crate::launch::Prepared {
        cmd: mut command,
        root,
        lease,
        snapshot_lease,
        ..
    } = prepared;
    let mut original = std::mem::MaybeUninit::uninit();
    ensure!(
        unsafe { libc::tcgetattr(0, original.as_mut_ptr()) } == 0,
        "could not save original terminal settings"
    );
    let original = unsafe { original.assume_init() };
    clear_abandoned(&root);
    let dir = tempfile::Builder::new()
        .prefix(&marker_name(std::process::id())?)
        .rand_bytes(0)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(root)
        .context("create restartable terminal marker")?;
    let directory = File::open(dir.path())?;
    // Only keeps `clear_abandoned` away; a file system without locks loses nothing else.
    let _ = directory.try_lock_exclusive();
    crate::fsutil::create_json(
        &dir.path().join("supervisor.json"),
        &Registration {
            protocol: 1,
            directory_fd: directory.as_raw_fd(),
            pane,
            in_place: !pane,
            native_terminal: !pane,
            program: Some(command.get_program().as_bytes().to_owned()),
        },
    )?;
    let parent = unsafe { libc::getpid() };
    // The supervisor owns the CLOEXEC leases while the native process runs.
    // If the supervisor itself dies, an unguarded native session must not survive.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    let signals = super::signals::Held::new()?;
    let mut child = command
        .spawn()
        .context("could not start restartable Codex")?;
    let status = signals.wait(&mut child)?;
    drop(signals);
    drop((lease, snapshot_lease));
    let foreground = unsafe { libc::tcgetpgrp(0) == libc::getpgrp() };
    // Codex may handle TERM and return an ordinary exit status. A ticket
    // names this specific child and only exists after the confirmed handoff.
    let ticket: Option<Ticket> = match fs::read(dir.path().join("attach.json")) {
        Ok(bytes) => Some(serde_json::from_slice(&bytes)?),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if (status.signal().is_some() || ticket.is_some()) && foreground {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &original) };
        let mut out = io::stderr().lock();
        let _ = out.write_all(b"\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?2004l\x1b[?1049l\x1b[0m\x1b[?25h");
        let _ = out.flush();
    }
    if super::signals::asked_to_end() {
        // A ticket is not taken then: the switch finds no launcher and names the saved chat.
        drop(dir);
        exit(status);
    }
    if let Some(ticket) = ticket {
        ensure!(
            foreground,
            "Original terminal moved to the background. {}",
            ticket.recovery_hint()
        );
        drop(dir);
        return ticket.attach(child.id());
    }
    drop(dir);
    Ok(Outcome::Exited(status))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_registration_and_tmux_ticket_remain_compatible() -> Result<()> {
        let old: Registration =
            serde_json::from_str(r#"{"protocol":1,"directory_fd":5,"pane":false}"#)?;
        assert!(!old.in_place);
        let wire = serde_json::json!({"child":8,"socket":"/tmp/socket",
                "session":"xswap-original-1","tmux":"/usr/bin/tmux"});
        let ticket: Ticket = serde_json::from_value(wire.clone())?;
        assert!(matches!(ticket, Ticket::Tmux { child: 8, .. }));
        assert!(ticket.recovery_hint().contains("attach command"));
        assert_eq!(serde_json::to_value(ticket)?, wire);
        Ok(())
    }

    #[test]
    fn only_abandoned_markers_are_cleared() -> Result<()> {
        let root = tempfile::tempdir()?;
        let marker = |name: &str| -> Result<PathBuf> {
            let dir = root.path().join(name);
            fs::create_dir(&dir)?;
            fs::write(dir.join("supervisor.json"), "{}")?;
            Ok(dir)
        };
        let live = marker(&marker_name(std::process::id())?)?;
        // This process's number, but one that started at another time.
        let ended = marker(&format!("{MARKER}{}-1", std::process::id()))?;
        let elsewhere = marker(&format!("{MARKER}4194303-1"))?;
        let held = File::open(&elsewhere)?;
        held.try_lock_exclusive()?;
        let other = marker("accounts")?;
        clear_abandoned(root.path());
        assert!(live.is_dir() && elsewhere.is_dir() && other.is_dir());
        assert!(!ended.exists());
        drop(held);
        // A process another test starts at this moment holds the same lock until it runs its program.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while elsewhere.exists() && std::time::Instant::now() < until {
            clear_abandoned(root.path());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!elsewhere.exists() && live.is_dir());
        Ok(())
    }

    #[test]
    fn in_place_ticket_is_for_one_child_only() -> Result<()> {
        let ticket = Ticket::InPlace {
            child: 42,
            directory: PathBuf::from("/tmp/example"),
        };
        let mut wire = serde_json::to_value(&ticket)?;
        assert!(ticket.recovery_hint().contains("resume UUID"));
        assert!(!ticket.recovery_hint().contains("attach command"));
        assert!(ticket.attach(43).is_err());
        wire["session"] = "xswap-original-0".into();
        assert!(serde_json::from_value::<Ticket>(wire).is_err());
        Ok(())
    }
}
