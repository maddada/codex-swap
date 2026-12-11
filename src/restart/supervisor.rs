//! A foreground launcher keeps the user's original terminal available while
//! Codex exits and reconnects it only for an explicitly confirmed handoff.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Write},
    os::fd::AsRawFd,
    os::unix::{
        fs::{MetadataExt, PermissionsExt},
        process::{CommandExt, ExitStatusExt},
    },
    path::{Path, PathBuf},
    process::Command,
};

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
    Ok(format!(".restart-client-{pid}-{birth}"))
}

/// This protocol is owned by the user-private registry. The live process must
/// still have its unique pid/birth marker directory open at the advertised fd.
/// An atomic upgrade of the xswap executable does not change that proof.
#[derive(Serialize, Deserialize)]
struct Registration {
    protocol: u32,
    directory_fd: i32,
    pane: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Launcher {
    pub(super) pid: u32,
    pub(super) dir: PathBuf,
    pub(super) pane: bool,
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

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Ticket {
    pub(super) child: u32,
    pub(super) socket: PathBuf,
    pub(super) session: String,
    pub(super) tmux: PathBuf,
}

impl Ticket {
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

    fn attach(self) -> Result<()> {
        super::terminals::validate_socket(&self.socket)?;
        ensure!(
            self.session
                .strip_prefix("xswap-original-")
                .is_some_and(|n| n.parse::<usize>().is_ok()),
            "invalid original-terminal attach target"
        );
        ensure!(self.tmux.is_absolute(), "invalid tmux executable path");
        let err = Command::new(&self.tmux)
            .arg("-S")
            .arg(&self.socket)
            .args(["attach-session", "-t", &self.session])
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .exec();
        Err(err).with_context(|| {
            format!(
                "attach to resumed Codex with tmux -S {} attach-session -t {}",
                self.socket.display(),
                self.session
            )
        })
    }
}

pub(crate) fn supervise(
    mut command: Command,
    root: &Path,
    lease: File,
    snapshot_lease: Option<File>,
    pane: bool,
) -> Result<()> {
    let mut original = std::mem::MaybeUninit::uninit();
    ensure!(
        unsafe { libc::tcgetattr(0, original.as_mut_ptr()) } == 0,
        "could not save original terminal settings"
    );
    let original = unsafe { original.assume_init() };
    let dir = tempfile::Builder::new()
        .prefix(&marker_name(std::process::id())?)
        .rand_bytes(0)
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(root)
        .context("create restartable terminal marker")?;
    let directory = File::open(dir.path())?;
    crate::fsutil::create_json(
        &dir.path().join("supervisor.json"),
        &Registration {
            protocol: 1,
            directory_fd: directory.as_raw_fd(),
            pane,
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
    let mut child = command
        .spawn()
        .context("could not start restartable Codex")?;
    let status = child.wait()?;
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
    if let Some(ticket) = ticket {
        ensure!(
            ticket.child == child.id(),
            "terminal restart ticket is stale"
        );
        ensure!(
            foreground,
            "original terminal moved to the background; use the attach command printed by xswap switch"
        );
        drop(dir);
        return ticket.attach();
    }
    drop(dir);
    std::process::exit(
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)),
    )
}
