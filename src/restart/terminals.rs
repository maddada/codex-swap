//! Reuse a verified xswap tmux window or reserve a private one before restart.
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs,
    io::Write,
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};
use tempfile::TempDir;

const SESSION: &str = "xswap-resume";
const SOCKET_SUFFIX_LENGTH: usize = 6;
// A failed pane is retained by tmux. This private exit code indicates that bash
// and the exact working directory have already been checked inside the pane.
const READY: &str = "1:79";
const PREPARE: &str = r#"
IFS= read -r -d '' directory < "$1" || exit 125
cd -P -- "$directory" || exit 125
printf 'Waiting for xswap to restart this conversation.\n'
exit 79
"#;
// tmux parses command separators even in an argv assembled without a shell.
// Only fixed code and a private generated filename go through its parser. The
// record uses Unix's NUL-delimited argument representation, including the cwd.
const START: &str = r#"
{
    IFS= read -r -d '' directory || exit 125
    args=()
    while IFS= read -r -d '' arg; do args+=("$arg"); done
} < "$1"
/bin/rm -f -- "$1" || exit 125
(( ${#args[@]} >= 1 )) || exit 125
cd -P -- "$directory" || exit 125
export XSWAP_RESUMED_PANE=1
exec "${args[@]}"
"#;

struct Pane {
    id: String,
    socket: PathBuf,
    cwd: PathBuf,
    state: PaneState,
    // A reuse is allowed only for the existing top-level writer of a window
    // created by this module. Never replace a live process with respawn -k.
    original: Option<(u32, String)>,
    retain_on_exit: bool,
}

#[derive(PartialEq, Eq)]
enum PaneState {
    Reserved,
    Staged,
    Dispatched,
}

pub(super) struct Terminals {
    dir: Option<TempDir>,
    socket: PathBuf,
    panes: Vec<Pane>,
    preserved: bool,
}

/// Both the reconnecting launcher and a later switch must address an owned,
/// private xswap server. The generated path is also safe to print for recovery.
pub(super) fn validate_socket(socket: &Path) -> Result<()> {
    let dir = socket.parent().context("invalid resume socket path")?;
    ensure!(
        dir.parent() == Some(Path::new("/tmp"))
            && dir
                .file_name()
                .and_then(OsStr::to_str)
                .and_then(|s| s.strip_prefix("xswap-resume-"))
                .is_some_and(|s| s.len() == SOCKET_SUFFIX_LENGTH
                    && s.bytes().all(|b| b.is_ascii_alphanumeric()))
            && socket.file_name() == Some(OsStr::new("socket")),
        "unexpected previous resume socket path"
    );
    let private = fs::symlink_metadata(dir)?;
    let sock = fs::symlink_metadata(socket)?;
    let uid = fs::metadata("/proc/self")?.uid();
    ensure!(
        private.is_dir()
            && private.uid() == uid
            && private.permissions().mode() & 0o777 == 0o700
            && sock.file_type().is_socket()
            && sock.uid() == uid,
        "previous resume socket is no longer private"
    );
    Ok(())
}

impl Terminals {
    pub(super) fn reserve(root: &Path, entries: &[(&str, &Path, u32)]) -> Result<Self> {
        ensure!(!entries.is_empty(), "no resume windows to reserve");
        // A fixed short *parent* keeps Unix socket paths below sun_path's limit.
        // The directory and socket are new, private, and distinct per handoff.
        let dir = tempfile::Builder::new()
            .prefix("xswap-resume-")
            .rand_bytes(SOCKET_SUFFIX_LENGTH)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .context("create private tmux socket directory")?;
        let socket = dir.path().join("socket");
        let config = dir.path().join("tmux.conf");
        fs::write(
            &config,
            "set -gw remain-on-exit failed\nset -g default-shell /bin/sh\nset -gw automatic-rename off\nset -g @xswap-interface handoff-v1\n",
        )?;
        let mut terminals = Self {
            dir: Some(dir),
            socket,
            panes: Vec::new(),
            preserved: false,
        };
        let mut fresh_server = true;
        for (i, &(uuid, cwd, pid)) in entries.iter().enumerate() {
            ensure!(
                !uuid.is_empty() && uuid.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-'),
                "invalid resume window name"
            );
            ensure!(cwd.is_absolute(), "resume directory must be absolute");
            let environ = if cfg!(test) && pid == 0 {
                Vec::new()
            } else {
                fs::read(format!("/proc/{pid}/environ"))
                    .context("inspect Codex terminal environment")?
            };
            if let Some((socket, id, owner)) = Self::managed_endpoint(root, pid, uuid, &environ)? {
                terminals.panes.push(Pane {
                    id,
                    socket,
                    cwd: cwd.to_owned(),
                    state: PaneState::Reserved,
                    original: Some((owner, uuid.to_owned())),
                    retain_on_exit: false,
                });
                continue;
            }
            let record = terminals.record(i);
            Self::write_args(&record, &[cwd.as_os_str()])?;
            let mut cmd = Self::tmux(&terminals.socket);
            if fresh_server {
                cmd.arg("-f")
                    .arg(&config)
                    .args(["new-session", "-d", "-s", SESSION]);
                fresh_server = false;
            } else {
                cmd.args(["new-window", "-d", "-t", SESSION]);
            }
            cmd.args([
                "-P",
                "-F",
                "#{pane_id}",
                "-n",
                uuid,
                "--",
                "/bin/bash",
                "-p",
                "-c",
                PREPARE,
                "xswap",
            ])
            .arg(&record);
            let output = Self::checked(&mut cmd, "reserve tmux window")?;
            let pane = String::from_utf8(output.stdout)?.trim().to_owned();
            ensure!(
                pane.strip_prefix('%')
                    .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())),
                "tmux returned an invalid pane ID"
            );
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let state = Self::state(&terminals.socket, &pane)?;
                if state == READY {
                    break;
                }
                ensure!(
                    state.starts_with("0:") && Instant::now() < deadline,
                    "tmux could not prepare resume directory {}",
                    cwd.display().to_string().escape_default()
                );
                std::thread::sleep(Duration::from_millis(25));
            }
            fs::remove_file(&record)?;
            terminals.panes.push(Pane {
                id: pane,
                socket: terminals.socket.clone(),
                cwd: cwd.to_owned(),
                state: PaneState::Reserved,
                original: None,
                retain_on_exit: false,
            });
        }
        fs::remove_file(config)?;
        Ok(terminals)
    }

    fn tmux(socket: &Path) -> Command {
        // A dedicated server must never retain the switching process's
        // environment. Each Codex writer receives its own context over IPC.
        let tmux = super::executable(OsStr::new("tmux")).unwrap_or_else(|_| "tmux".into());
        let mut cmd = Command::new(tmux);
        cmd.arg("-S")
            .arg(socket)
            .stdin(Stdio::null())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8")
            .env("SHELL", "/bin/sh");
        cmd
    }

    fn record(&self, index: usize) -> PathBuf {
        self.socket.with_file_name(format!("argv-{index}"))
    }

    /// A normal tmux, nested command or inherited terminal environment is
    /// insufficient. Check the exact live writer and TTY in our private server.
    fn managed_endpoint(
        root: &Path,
        pid: u32,
        uuid: &str,
        env: &[u8],
    ) -> Result<Option<(PathBuf, String, u32)>> {
        let value = |prefix: &[u8]| env.split(|b| *b == 0).find_map(|e| e.strip_prefix(prefix));
        if value(b"XSWAP_RESUMED_PANE=") != Some(b"1") {
            return Ok(None);
        }
        let socket = value(b"TMUX=")
            .and_then(|tmux| tmux.split(|b| *b == b',').next())
            .map(|p| PathBuf::from(OsStr::from_bytes(p)))
            .context("previous resume window has no tmux socket")?;
        validate_socket(&socket)?;
        let id = value(b"TMUX_PANE=")
            .and_then(|p| std::str::from_utf8(p).ok())
            .filter(|s| {
                s.strip_prefix('%')
                    .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
            })
            .context("invalid previous resume pane ID")?;
        let owner = super::supervisor::marker(root, pid)?
            .filter(|m| m.pane)
            .map_or(pid, |m| m.pid);
        Self::verify_original(&socket, id, owner, uuid)?;
        Ok(Some((socket, id.to_owned(), owner)))
    }

    fn verify_original(socket: &Path, id: &str, pid: u32, uuid: &str) -> Result<()> {
        // Some tmux clients replace control characters in formats on output.
        // Each field below has a known format without a vertical bar.
        let list = Self::checked(
            Self::tmux(socket).args(["list-panes", "-s", "-t", SESSION, "-F",
                "#{@xswap-interface}|#{session_name}|#{pane_id}|#{pane_pid}|#{pane_tty}|#{window_name}|#{pane_dead}"]),
            "verify existing xswap terminal",
        )?;
        let tty = fs::read_link(format!("/proc/{pid}/fd/0"))?;
        let expected = format!("handoff-v1|{SESSION}|{id}|{pid}|{}|{uuid}|0", tty.display());
        ensure!(
            std::str::from_utf8(&list.stdout)?
                .lines()
                .any(|row| row == expected),
            "existing xswap terminal no longer matches PID {pid}, its tty and saved thread"
        );
        Ok(())
    }

    fn retain_window(pane: &Pane, retain: bool) -> Result<()> {
        let args = if retain {
            vec!["set-option", "-w", "-t", &pane.id, "remain-on-exit", "on"]
        } else {
            vec!["set-option", "-wu", "-t", &pane.id, "remain-on-exit"]
        };
        Self::checked(
            Self::tmux(&pane.socket).args(args),
            "set resume window lifetime",
        )?;
        Ok(())
    }

    fn checked(command: &mut Command, operation: &str) -> Result<Output> {
        let output = command
            .output()
            .with_context(|| format!("{operation}: could not run tmux"))?;
        anyhow::ensure!(
            output.status.success(),
            "{operation} failed (tmux {})",
            output.status
        );
        Ok(output)
    }

    fn state(socket: &Path, pane: &str) -> Result<String> {
        let output = Self::checked(
            Self::tmux(socket).args([
                "display-message",
                "-p",
                "-t",
                pane,
                "#{pane_dead}:#{pane_dead_status}",
            ]),
            "check reserved tmux pane",
        )?;
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    /// Make a second view of this one window for its original terminal. When
    /// the conversation exits, its attached client returns to the shell instead
    /// of unexpectedly selecting another resumed thread in the batch.
    pub(super) fn client_target(&self, index: usize) -> Result<(PathBuf, String)> {
        let window = self.panes.get(index).context("unknown reserved terminal")?;
        ensure!(
            window.original.is_none(),
            "existing resume window already has a terminal"
        );
        let pane = &window.id;
        let read_window = |mut cmd: Command, operation: &str| -> Result<String> {
            let output = Self::checked(&mut cmd, operation)?;
            let id = String::from_utf8(output.stdout)?.trim().to_owned();
            ensure!(
                id.strip_prefix('@')
                    .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())),
                "tmux returned an invalid window ID"
            );
            Ok(id)
        };
        let mut query = Self::tmux(&window.socket);
        query.args(["display-message", "-p", "-t", pane, "#{window_id}"]);
        let source = read_window(query, "locate reserved resume window")?;
        let session = format!("xswap-original-{index}");
        let mut create = Self::tmux(&window.socket);
        create.args([
            "new-session",
            "-d",
            "-P",
            "-F",
            "#{window_id}",
            "-s",
            &session,
            "--",
            "/bin/false",
            "xswap",
        ]);
        let empty = read_window(create, "reserve the original terminal's tmux session")?;
        Self::checked(
            Self::tmux(&window.socket).args(["set-option", "-t", &session, "status", "off"]),
            "hide the private single-window status bar",
        )?;
        // Link the original window (same pane, same writer) then discard only
        // the newly-created session's disposable bootstrap window.
        Self::checked(
            Self::tmux(&window.socket).args([
                "link-window",
                "-s",
                &source,
                "-t",
                &format!("{session}:"),
            ]),
            "link the conversation to its original terminal",
        )?;
        Self::checked(
            Self::tmux(&window.socket).args(["kill-window", "-t", &empty]),
            "remove bootstrap window",
        )?;
        let result = Self::checked(
            Self::tmux(&window.socket).args([
                "list-panes",
                "-s",
                "-t",
                &session,
                "-F",
                "#{pane_id}",
            ]),
            "verify the original terminal's window",
        )?;
        ensure!(
            std::str::from_utf8(&result.stdout)?.trim() == pane,
            "unexpected original terminal window"
        );
        Ok((window.socket.clone(), session))
    }

    /// The new terminal's initial process eventually execs the verified Codex
    /// executable. A pane being live is not itself proof that a thread resumed.
    pub(super) fn pane_pid(&self, index: usize) -> Result<u32> {
        let pane = self.panes.get(index).context("unknown resume terminal")?;
        ensure!(
            pane.state == PaneState::Dispatched,
            "resume command not dispatched"
        );
        let output = Self::checked(
            Self::tmux(&pane.socket).args([
                "display-message",
                "-p",
                "-t",
                &pane.id,
                "#{pane_dead}:#{pane_pid}",
            ]),
            "locate new Codex process",
        )?;
        let status = std::str::from_utf8(&output.stdout)?.trim();
        status
            .strip_prefix("0:")
            .and_then(|pid| pid.parse::<u32>().ok())
            .filter(|pid| *pid > 0)
            .context("resume process exited or its terminal is unavailable")
    }

    fn clients(socket: &Path, pane: &str) -> Result<Vec<String>> {
        let clients = Self::checked(
            Self::tmux(socket).args([
                "list-clients",
                "-F",
                "#{client_pid}|#{client_tty}|#{session_name}|#{pane_id}",
            ]),
            "confirm original terminal connection",
        )?;
        Ok(std::str::from_utf8(&clients.stdout)?
            .lines()
            .filter_map(|row| row.strip_suffix(&format!("|{pane}")).map(str::to_owned))
            .collect())
    }

    fn client_attached(&self, i: usize, pid: u32, tty: &Path, session: &str) -> Result<bool> {
        let pane = self.panes.get(i).context("unknown resume terminal")?;
        let expected = format!("{pid}|{}|{session}", tty.display());
        Ok(Self::clients(&pane.socket, &pane.id)?.contains(&expected))
    }

    /// A previous xswap may already have placed the writer behind tmux.
    /// Only the exact original client can identify the outer terminal.
    /// Its inner environment may belong to the shell that initiated the move.
    pub(super) fn original_client(
        root: &Path,
        session: &super::Session,
        env: &[u8],
    ) -> Result<Option<super::in_place::Target>> {
        let Some((socket, pane, _)) =
            Self::managed_endpoint(root, session.pid, &session.uuid, env)?
        else {
            return Ok(None);
        };
        let clients = Self::clients(&socket, &pane)?;
        for row in &clients {
            let fields: Vec<_> = row.split('|').collect();
            let [pid, tty, name] = fields.as_slice() else {
                continue;
            };
            if name
                .strip_prefix("xswap-original-")
                .is_none_or(|n| n.parse::<usize>().is_err())
            {
                continue;
            }
            let pid = pid.parse::<u32>()?;
            let proc = PathBuf::from(format!("/proc/{pid}"));
            let herdr = super::in_place::herdr(&fs::read(proc.join("environ"))?).is_some();
            ensure!(
                clients.len() == 1,
                "multiple viewers of this conversation; detach extra tmux clients first"
            );
            let argv = fs::read(proc.join("cmdline"))?;
            let mut args = argv.split(|b| *b == 0).map(OsStr::from_bytes);
            let bin = Path::new(args.next().context("missing tmux executable")?);
            let actual = fs::metadata(proc.join("exe"))?;
            let expected = fs::metadata(bin)?;
            ensure!(
                bin.is_absolute()
                    && bin.file_name() == Some(OsStr::new("tmux"))
                    && (actual.dev(), actual.ino()) == (expected.dev(), expected.ino())
                    && args.eq([
                        OsStr::new("-S"),
                        socket.as_os_str(),
                        OsStr::new("attach-session"),
                        OsStr::new("-t"),
                        OsStr::new(name),
                        OsStr::new("")
                    ])
                    && fs::read_link(proc.join("fd/0"))? == Path::new(tty),
                "could not verify xswap's original tmux client"
            );
            return Ok(Some(super::in_place::Target {
                pid,
                tty: PathBuf::from(tty),
                client: Some((*name).to_owned()),
                herdr,
            }));
        }
        Ok(None)
    }

    pub(super) fn prepare_bridge(&mut self) -> Result<()> {
        let pane = &mut self.panes[0];
        let output = Self::checked(
            Self::tmux(&pane.socket).args(["list-commands", "detach-client"]),
            "check legacy terminal support",
        )?;
        ensure!(
            std::str::from_utf8(&output.stdout)?.contains("-E "),
            "this older launcher needs tmux detach-client -E for the first move"
        );
        if pane.original.is_some() {
            Self::retain_window(pane, true)?;
            pane.retain_on_exit = true;
        }
        Ok(())
    }

    pub(super) fn replace_client(
        &self,
        pid: u32,
        tty: &Path,
        session: &str,
        command: &str,
    ) -> Result<()> {
        let until = Instant::now() + Duration::from_secs(4);
        while !self.client_attached(0, pid, tty, session)? {
            ensure!(
                Instant::now() < until,
                "the original terminal did not attach"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        let pane = &self.panes[0];
        while !Self::state(&pane.socket, &pane.id)?.starts_with("1:") {
            ensure!(Instant::now() < until, "previous tmux writer still live");
            std::thread::sleep(Duration::from_millis(25));
        }
        let expected = format!("{pid}|{}|{session}", tty.display());
        ensure!(
            Self::clients(&pane.socket, &pane.id)? == [expected],
            "the original client changed"
        );
        Self::checked(
            Self::tmux(&pane.socket)
                .args(["detach-client", "-t"])
                .arg(tty)
                .args(["-E", command]),
            "return control to the original terminal",
        )?;
        if pane.original.is_some() {
            // Retire only this dead window. A live replacement is never killed.
            let _ = Self::retain_window(pane, false);
            let _ = Self::tmux(&pane.socket)
                .args(["respawn-pane", "-t", &pane.id, "--", "/bin/true"])
                .output();
        }
        Ok(())
    }

    fn write_args(path: &Path, args: &[&std::ffi::OsStr]) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        for value in args {
            let bytes = value.as_bytes();
            ensure!(!bytes.contains(&0), "unexpected NUL in launch argument");
            file.write_all(bytes)?;
            file.write_all(&[0])?;
        }
        file.sync_all().context("persist terminal arguments")?;
        fs::File::open(path.parent().context("missing terminal directory")?)?
            .sync_all()
            .context("persist terminal argument file")
    }

    /// From this point onward the user may need the terminals for recovery,
    /// even when switching or only a subset of the resume launches succeeds.
    pub(super) fn preserve(&mut self) {
        self.preserved = true;
    }

    pub(super) fn discard(&mut self) {
        self.preserved = false;
    }

    pub(super) fn attach_command(&self) -> String {
        // socket has only the fixed /tmp prefix and tempfile's safe suffix.
        self.panes
            .iter()
            .map(|p| &p.socket)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|s| format!("tmux -S {} attach-session -t {SESSION}", s.display()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Prepare every launch record while the source processes are still live.
    pub(super) fn stage(&mut self, i: usize, program: &Path, args: &[OsString]) -> Result<()> {
        ensure!(program.is_absolute(), "resume executable must be absolute");
        let executable = program.metadata().context("check resume executable")?;
        ensure!(
            executable.is_file() && executable.permissions().mode() & 0o111 != 0,
            "resume executable is not an executable file"
        );
        let window = self.panes.get(i).context("unknown reserved terminal")?;
        ensure!(
            window.state == PaneState::Reserved,
            "resume command already prepared"
        );
        let pane = &window.id;
        if let Some((pid, uuid)) = &window.original {
            Self::verify_original(&window.socket, pane, *pid, uuid)?;
        } else {
            ensure!(
                Self::state(&window.socket, pane)? == READY,
                "reserved terminal {pane} has changed"
            );
        }
        let record = self.record(i);
        let mut values = vec![window.cwd.as_os_str()];
        values.push(program.as_os_str());
        values.extend(args.iter().map(|s| s.as_os_str()));
        Self::write_args(&record, &values)?;
        // Both the original and the replacement may exit successfully before
        // we have a writer. Keep even a new pane available for recovery.
        Self::retain_window(window, true)?;
        self.panes[i].retain_on_exit = true;
        self.panes[i].state = PaneState::Staged;
        Ok(())
    }

    /// Never replace a live pane, even after a writer verification timeout.
    pub(super) fn recover(&mut self, i: usize, program: &Path, args: &[OsString]) -> Result<()> {
        let pane = &self.panes[i];
        ensure!(
            Self::state(&pane.socket, &pane.id)?.starts_with("1:"),
            "pane still live; refusing a duplicate launch"
        );
        let record = self.record(i);
        if record.try_exists()? {
            fs::remove_file(&record)?;
        }
        let mut values = vec![pane.cwd.as_os_str()];
        values.push(program.as_os_str());
        values.extend(args.iter().map(OsString::as_os_str));
        Self::write_args(&record, &values)?;
        self.panes[i].state = PaneState::Staged;
        self.spawn_staged(i)
    }

    /// Successful dispatch means tmux accepted the prepared command in its
    /// reserved terminal. A failure afterwards stays visible in the failed pane.
    pub(super) fn launch(&mut self, i: usize) -> Result<()> {
        let window = self.panes.get(i).context("unknown reserved terminal")?;
        ensure!(
            window.state == PaneState::Staged,
            "resume command is not pending dispatch"
        );
        let pane = &window.id;
        if window.original.is_some() {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !Self::state(&window.socket, pane)?.starts_with("1:") {
                ensure!(
                    Instant::now() < deadline,
                    "existing resume terminal {pane} is still live"
                );
                std::thread::sleep(Duration::from_millis(25));
            }
        } else {
            ensure!(
                Self::state(&window.socket, pane)? == READY,
                "reserved terminal {pane} has changed"
            );
        }
        self.spawn_staged(i)
    }

    fn spawn_staged(&mut self, i: usize) -> Result<()> {
        let window = &self.panes[i];
        let pane = &window.id;
        // No -k: if anyone reactivates this pane between checking and spawning,
        // tmux refuses to replace that live process.
        Self::checked(
            Self::tmux(&window.socket)
                .args([
                    "respawn-pane",
                    "-t",
                    pane,
                    "--",
                    "/bin/bash",
                    "-p",
                    "-c",
                    START,
                    "xswap",
                ])
                .arg(self.record(i)),
            "dispatch Codex resume",
        )?;
        self.panes[i].state = PaneState::Dispatched;
        Ok(())
    }

    pub(super) fn exited(&self, i: usize) -> bool {
        let pane = &self.panes[i];
        pane.state == PaneState::Dispatched
            && Self::state(&pane.socket, &pane.id).is_ok_and(|state| state.starts_with("1:"))
    }

    pub(super) fn writer_verified(&mut self, i: usize) -> Result<()> {
        let pane = &mut self.panes[i];
        if pane.retain_on_exit {
            Self::retain_window(pane, false)?;
            pane.retain_on_exit = false;
        }
        Ok(())
    }
}

impl Drop for Terminals {
    fn drop(&mut self) {
        for pane in self.panes.iter().filter(|p| p.retain_on_exit) {
            if !self.preserved
                || pane.state == PaneState::Dispatched
                || pane.original.as_ref().is_some_and(|(pid, uuid)| {
                    Self::verify_original(&pane.socket, &pane.id, *pid, uuid).is_ok()
                })
            {
                let _ = Self::retain_window(pane, false);
            }
        }
        if self.preserved {
            if let Some(dir) = self.dir.take() {
                if self.socket.exists() || (0..self.panes.len()).any(|i| self.record(i).exists()) {
                    let _ = dir.keep();
                }
            }
        } else {
            // This socket was exclusively allocated by the current handoff.
            if self.socket.exists() {
                let _ = Self::tmux(&self.socket).arg("kill-server").output();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::{OsStr, OsString};
    use std::os::unix::{ffi::OsStringExt, fs::PermissionsExt};

    #[test]
    fn bootstrap_executes_literal_unix_arguments_in_the_expected_directory() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cwd = root.path().canonicalize()?.join("' #() $(unlikely) ;\n");
        fs::create_dir(&cwd)?;
        let probe = cwd.join("test command;'\n");
        fs::write(
            &probe,
            "#!/bin/sh\nprintf '%s\\0' \"$PWD\" \"$@\" > observed\n",
        )?;
        fs::set_permissions(&probe, fs::Permissions::from_mode(0o700))?;
        let record = root.path().join("args");
        let values = [
            OsString::from(""),
            OsString::from("a b\n'$(example);"),
            OsString::from(";"),
            OsString::from_vec(vec![0xff]),
        ];
        let mut args = vec![cwd.as_os_str(), probe.as_os_str()];
        args.extend(values.iter().map(OsString::as_os_str));
        Terminals::write_args(&record, &args)?;
        let status = Command::new("/bin/bash")
            .args(["-p", "-c", START, "xswap"])
            .arg(&record)
            .status()?;
        assert!(status.success());
        let contents = fs::read(cwd.join("observed"))?;
        let expected: Vec<&OsStr> = std::iter::once(cwd.as_os_str())
            .chain(values.iter().map(OsString::as_os_str))
            .collect();
        assert_eq!(
            contents
                .strip_suffix(&[0])
                .unwrap()
                .split(|b| *b == 0)
                .map(OsStr::from_bytes)
                .collect::<Vec<_>>(),
            expected
        );
        assert!(!record.exists());
        Ok(())
    }

    #[test]
    #[ignore = "requires tmux and permission to create a local Unix socket"]
    fn private_tmux_reserves_dispatches_and_keeps_failure_visible() -> Result<()> {
        let root = tempfile::tempdir()?;
        let cwd = root.path().join("space #() ' ;");
        fs::create_dir(&cwd)?;
        let mut terms = Terminals::reserve(
            root.path(),
            &[("00112233", &cwd, 0), ("aabbccdd", root.path(), 0)],
        )?;
        let (socket, first) = terms.client_target(0)?;
        let (_, second) = terms.client_target(1)?;
        assert_eq!(socket, terms.socket);
        for (target, expected) in [(first, &terms.panes[0].id), (second, &terms.panes[1].id)] {
            let view = Terminals::checked(
                Terminals::tmux(&terms.socket).args([
                    "list-panes",
                    "-s",
                    "-t",
                    &target,
                    "-F",
                    "#{pane_id}",
                ]),
                "verify single-pane client",
            )?;
            assert_eq!(std::str::from_utf8(&view.stdout)?.trim(), expected);
        }
        let mode = terms
            .socket
            .parent()
            .unwrap()
            .metadata()?
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0);
        assert!(
            terms
                .attach_command()
                .contains("attach-session -t xswap-resume")
        );
        for pane in &terms.panes {
            assert_eq!(Terminals::state(&terms.socket, &pane.id)?, READY);
        }
        let my_socket = terms.socket.clone();
        assert!(terms.launch(1).is_err());
        terms.stage(
            0,
            Path::new("/bin/sh"),
            &[
                "-c".into(),
                "printf '%s' \"$1\" > data; exit 17".into(),
                "fixture".into(),
                "' ; exit;".into(),
            ],
        )?;
        assert!(terms.stage(0, Path::new("/bin/true"), &[]).is_err());
        terms.stage(
            1,
            Path::new("/bin/sh"),
            &[
                "-c".into(),
                "touch ready; while [ ! -f release ]; do sleep 0.05; done".into(),
            ],
        )?;
        assert!(terms.record(0).is_file() && terms.record(1).is_file());
        terms.launch(0)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Terminals::state(&terms.socket, &terms.panes[0].id)? != "1:17" {
            ensure!(Instant::now() < deadline, "probe did not finish");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(fs::read(cwd.join("data"))?, b"' ; exit;");
        assert!(terms.launch(0).is_err());
        assert!(!terms.record(0).exists());
        assert_eq!(Terminals::state(&terms.socket, &terms.panes[1].id)?, READY);
        terms.launch(1)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while !root.path().join("ready").is_file() {
            ensure!(Instant::now() < deadline, "live probe did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        let pid = terms.pane_pid(1)?;
        assert!(Path::new("/proc").join(pid.to_string()).is_dir());
        assert!(terms.pane_pid(0).is_err());
        let repeat = [("aabbccdd", root.path(), pid), ("ccbbaa", &cwd, 0)];
        {
            let mut cancelled = Terminals::reserve(root.path(), &repeat)?;
            cancelled.stage(0, Path::new("/bin/true"), &[])?;
        }
        assert_eq!(terms.pane_pid(1)?, pid);
        let mut next = Terminals::reserve(root.path(), &repeat)?;
        assert_eq!(next.panes[0].socket, terms.socket);
        assert_eq!(next.panes[0].id, terms.panes[1].id);
        assert_ne!(next.panes[0].socket, next.panes[1].socket);
        assert_eq!(next.attach_command().lines().count(), 2);
        next.stage(0, Path::new("/bin/sh"), &["-c".into(), "exit 39".into()])?;
        fs::write(root.path().join("release"), [])?;
        next.launch(0)?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Terminals::state(&terms.socket, &terms.panes[1].id)? != "1:39" {
            ensure!(Instant::now() < deadline, "reused pane did not finish");
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(next);
        terms.preserve();
        drop(terms);
        // Only clean our explicitly reserved private socket and its directory.
        let status = Command::new("tmux")
            .arg("-S")
            .arg(&my_socket)
            .arg("kill-server")
            .status()?;
        assert!(status.success());
        fs::remove_dir_all(my_socket.parent().unwrap())?;
        Ok(())
    }
}
