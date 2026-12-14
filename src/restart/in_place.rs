//! Keep each foreground supervisor on its own PTY, in its original working
//! directory and launch environment. Only a checked resume request crosses
//! the private channel. Do not copy a process environment into a file.
mod herdr;
use super::{Session, prepare_resume, supervisor, terminals::Terminals};
use crate::cli::{Action, Cli};
use anyhow::{Context, Result, bail, ensure};
use clap::Parser;
use serde::{Deserialize, Serialize};
use std::{
    ffi::{OsStr, OsString},
    fs,
    io::{self, BufReader, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::{FileTypeExt, MetadataExt, PermissionsExt, symlink},
            net::{UnixListener, UnixStream},
        },
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tempfile::TempDir;

const PREFIX: &str = "xswap-inplace-";
const SUFFIX: usize = 12;
const FAILED: u8 = b'F';

pub(super) fn herdr(env: &[u8]) -> Option<&[u8]> {
    let mut vars = env.split(|b| *b == 0);
    if !vars.clone().any(|v| v == b"HERDR_ENV=1") {
        return None;
    }
    vars.find_map(|v| v.strip_prefix(b"HERDR_PANE_ID="))
        .filter(|s| !s.is_empty())
}

fn peer(stream: &UnixStream) -> Result<u32> {
    let mut info = std::mem::MaybeUninit::<libc::ucred>::uninit();
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            info.as_mut_ptr().cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error().into());
    }
    ensure!(
        len as usize == std::mem::size_of::<libc::ucred>(),
        "missing terminal peer identity"
    );
    let info = unsafe { info.assume_init() };
    ensure!(
        info.uid == unsafe { libc::geteuid() } && info.pid > 0,
        "invalid terminal peer"
    );
    Ok(info.pid as u32)
}

fn validate_directory(dir: &Path) -> Result<()> {
    let name = dir
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|s| s.strip_prefix(PREFIX))
        .context("invalid terminal handoff name")?;
    ensure!(
        dir.parent() == Some(Path::new("/tmp"))
            && name.len() == SUFFIX
            && name.bytes().all(|b| b.is_ascii_alphanumeric())
            && dir.as_os_str()
                == Path::new("/tmp")
                    .join(format!("{PREFIX}{name}"))
                    .as_os_str(),
        "invalid terminal handoff path"
    );
    let meta = fs::symlink_metadata(dir)?;
    let sock = fs::symlink_metadata(dir.join("socket"))?;
    let uid = unsafe { libc::geteuid() };
    ensure!(
        meta.is_dir()
            && meta.uid() == uid
            && meta.mode() & 0o777 == 0o700
            && sock.file_type().is_socket()
            && sock.uid() == uid,
        "terminal handoff is no longer private"
    );
    Ok(())
}

// Old supervisors must exec a temporary tmux client, which clears the
// user's surrounding TMUX and lets /bin/sh change SHELL, PWD and SHLVL.
// Correct those names on the replacement child and on later moves. Send
// only these named settings, never the full environment or credentials.
const SHELL_KEYS: &[&str] = &[
    "SHELL",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "TMUX",
    "TMUX_PANE",
    "TMUX_TMPDIR",
    "TERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "_",
];

#[derive(Serialize, Deserialize)]
struct ShellContext(Vec<Option<Vec<u8>>>);

impl ShellContext {
    fn from_env(env: &[u8]) -> Self {
        Self(
            SHELL_KEYS
                .iter()
                .map(|name| {
                    let key = format!("{name}=");
                    env.split(|b| *b == 0)
                        .find_map(|v| v.strip_prefix(key.as_bytes()))
                        .map(<[u8]>::to_vec)
                })
                .collect(),
        )
    }

    fn apply(&self, cmd: &mut std::process::Command) -> Result<()> {
        ensure!(
            self.0.len() == SHELL_KEYS.len(),
            "unexpected launch environment"
        );
        for (key, value) in SHELL_KEYS.iter().zip(&self.0) {
            if let Some(value) = value {
                cmd.env(key, OsStr::from_bytes(value));
            } else {
                cmd.env_remove(key);
            }
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    pid: u32,
    tty: PathBuf,
    cwd: PathBuf,
    pane: Option<Vec<u8>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    shell: Option<ShellContext>,
    args: Vec<Vec<u8>>,
}

impl Request {
    fn prepare(self, original_shell: Option<&ShellContext>) -> Result<crate::launch::Prepared> {
        ensure!(
            self.pid == std::process::id()
                && unsafe { libc::tcgetpgrp(0) == libc::getpgrp() }
                && fs::read_link("/proc/self/fd/0")? == self.tty
                && std::env::current_dir()? == self.cwd
                && herdr(&fs::read("/proc/self/environ")?) == self.pane.as_deref(),
            "terminal, pane or working directory changed"
        );
        let cli = Cli::try_parse_from(
            std::iter::once(OsString::from("xswap"))
                .chain(self.args.into_iter().map(OsString::from_vec)),
        )?;
        let Action::ResumeSwitched {
            slot,
            ref owner,
            ref uuid,
            independent,
        } = cli.command
        else {
            bail!("expected a checked Codex resume request");
        };
        let mut launch = prepare_resume(&cli, slot, owner, uuid, independent)?;
        if let Some(shell) = original_shell {
            shell.apply(&mut launch.cmd)?;
        }
        Ok(launch)
    }
}

/// The supervisor remains the foreground job across any number of moves.
/// Once a writer is verified the coordinator closes its end. A failed start
/// before that point can accept one recovery request on the same terminal.
pub(crate) fn resume_terminal(mut directory: PathBuf) -> Result<()> {
    // Only an upgrade bridge can change the original launcher's environment.
    // Retain its correction across moves, without replaying any changes a
    // project wrapper made to the native child.
    let mut original_shell = None;
    'next: loop {
        let stream = Channel::connect(&directory)?;
        stream.set_read_timeout(Some(Duration::from_secs(180)))?;
        let mut requests =
            serde_json::Deserializer::from_reader(BufReader::new(&stream)).into_iter::<Request>();
        for attempt in 0..2 {
            let mut request = requests
                .next()
                .context("terminal handoff was cancelled")??;
            if let Some(shell) = request.shell.take() {
                original_shell = Some(shell);
            }
            match request
                .prepare(original_shell.as_ref())
                .and_then(|p| supervisor::run_once(p, false))
            {
                Ok(supervisor::Outcome::Restart(next)) => {
                    directory = next;
                    continue 'next;
                }
                Ok(supervisor::Outcome::Exited(status)) => {
                    if (&stream).write_all(&[FAILED]).is_err() || attempt != 0 {
                        supervisor::exit(status);
                    }
                }
                Err(error) => {
                    if (&stream).write_all(&[FAILED]).is_err() || attempt != 0 {
                        return Err(error);
                    }
                    eprintln!("Could not resume Codex in this pane: {error:#}");
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub pid: u32,
    pub tty: PathBuf,
    pub client: Option<String>,
    pub herdr: bool,
}

impl Target {
    pub(super) fn direct(&self, launcher: &supervisor::Launcher) -> bool {
        self.client.is_none() && (launcher.native_terminal || (self.herdr && launcher.in_place))
    }
}

pub(super) struct Channel {
    dir: TempDir,
    listener: UnixListener,
}

impl Channel {
    pub(super) fn new() -> Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix(PREFIX)
            .rand_bytes(SUFFIX)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let listener = UnixListener::bind(dir.path().join("socket"))?;
        listener.set_nonblocking(true)?;
        validate_directory(dir.path())?;
        Ok(Self { dir, listener })
    }

    pub(super) fn directory(&self) -> &Path {
        self.dir.path()
    }

    pub(super) fn connect(directory: &Path) -> Result<UnixStream> {
        validate_directory(directory)?;
        let stream = UnixStream::connect(directory.join("socket"))?;
        peer(&stream)?;
        Ok(stream)
    }

    pub(super) fn accept(&self, pid: u32) -> Result<UnixStream> {
        let until = Instant::now() + Duration::from_secs(4);
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    ensure!(peer(&stream)? == pid, "terminal supervisor PID changed");
                    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
                    return Ok(stream);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    ensure!(
                        Instant::now() < until,
                        "terminal supervisor did not reconnect"
                    );
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
}

// The order of environ is not significant. Compare privately so a change
// made by an external wrapper cannot silently pass as an exact restoration.
// Account overrides and npm's generated package metadata are launch-specific.
fn fingerprint(env: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut pairs: Vec<_> = env
        .split(|b| *b == 0)
        .filter(|entry| {
            let key = entry.split(|b| *b == b'=').next().unwrap_or_default();
            !matches!(
                key,
                b"" | b"CODEX_HOME"
                    | b"CODEX_SQLITE_HOME"
                    | b"OPENAI_API_KEY"
                    | b"CODEX_API_KEY"
                    | b"CODEX_ACCESS_TOKEN"
                    | b"OPENAI_ACCESS_TOKEN"
                    | b"CODEX_MANAGED_PACKAGE_ROOT"
            ) && !key.starts_with(b"CODEX_MANAGED_BY_")
        })
        .collect();
    pairs.sort_unstable();
    let mut digest = Sha256::new();
    for pair in pairs {
        digest.update(pair);
        digest.update([0]);
    }
    digest.finalize().into()
}

pub(super) struct Terminal {
    environment: [u8; 32],
    channel: Channel,
    request: Request,
    bridge: Option<(Terminals, String)>,
    stream: Option<UnixStream>,
    dispatched: bool,
    failed: bool,
}

impl Terminal {
    pub(super) fn reserve(
        root: &Path,
        session: &Session,
        launcher: &supervisor::Launcher,
        target: &Target,
        exe: &Path,
        args: &[OsString],
    ) -> Result<(Self, Option<supervisor::Ticket>)> {
        let pid = target.pid;
        let env = fs::read(format!("/proc/{pid}/environ"))?;
        let pane = herdr(&env);
        ensure!(
            pane.is_some() == target.herdr,
            "original terminal context changed"
        );
        ensure!(
            fs::read_link(format!("/proc/{pid}/fd/0"))? == target.tty
                && fs::canonicalize(format!("/proc/{pid}/cwd"))? == session.cwd,
            "the original terminal or project changed"
        );
        let direct = target.direct(launcher);
        let environment = if target.client.is_none() {
            let child_env = fs::read(format!("/proc/{}/environ", session.pid))?;
            ensure!(
                herdr(&child_env) == pane
                    && unsafe { libc::getpgid(pid as i32) == libc::getpgid(session.pid as i32) },
                "Codex and its supervisor do not share the same terminal"
            );
            fingerprint(&child_env)
        } else {
            fingerprint(&env)
        };
        let shell = (!direct).then(|| ShellContext::from_env(&env));
        let channel = Channel::new()?;
        let dir = &channel.dir;
        let child = session.pid;
        let (bridge, ticket) = if direct {
            (
                None,
                Some(supervisor::Ticket::InPlace {
                    child,
                    directory: dir.path().to_owned(),
                }),
            )
        } else {
            // Protocol 1 clients only know how to attach. Use a disposable
            // private tmux view, then replace that exact client on its PTY.
            let tmux = super::executable(OsStr::new("tmux"))
                .context("this older launcher needs tmux for the first move")?;
            let mut terms = Terminals::reserve(root, &[(&session.uuid, &session.cwd, child)])?;
            let (name, ticket) = if let Some(name) = &target.client {
                (name.clone(), None)
            } else {
                let (socket, name) = terms.client_target(0)?;
                let ticket = supervisor::Ticket::Tmux {
                    child,
                    socket,
                    session: name.clone(),
                    tmux,
                };
                (name, Some(ticket))
            };
            terms.prepare_bridge()?;
            symlink(exe, dir.path().join("xswap"))?;
            (Some((terms, name)), ticket)
        };
        let request = Request {
            pid,
            tty: target.tty.clone(),
            cwd: session.cwd.clone(),
            pane: pane.map(<[u8]>::to_vec),
            shell,
            args: encode(args),
        };
        Ok((
            Self {
                environment,
                channel,
                request,
                bridge,
                stream: None,
                dispatched: false,
                failed: false,
            },
            ticket,
        ))
    }

    pub(super) fn pid(&self) -> u32 {
        self.request.pid
    }

    pub(super) fn tty(&self) -> &Path {
        &self.request.tty
    }

    pub(super) fn connect(&mut self) -> Result<()> {
        if self.stream.is_some() {
            return Ok(());
        }
        if let Some((terms, name)) = &self.bridge {
            validate_directory(self.channel.dir.path())?;
            let dir = self.channel.dir.path().display();
            // Only the generated, private ASCII path reaches the shell.
            terms.replace_client(
                self.pid(),
                &self.request.tty,
                name,
                &format!("exec {dir}/xswap resume-terminal {dir}"),
            )?;
            self.bridge = None;
        }
        let stream = self.channel.accept(self.pid())?;
        stream.set_nonblocking(true)?;
        self.stream = Some(stream);
        Ok(())
    }

    pub(super) fn launch(&mut self) -> Result<()> {
        self.connect()?;
        ensure!(!self.dispatched, "terminal launch already dispatched");
        let stream = self
            .stream
            .as_mut()
            .context("missing terminal connection")?;
        self.dispatched = true;
        stream.set_nonblocking(false)?;
        let result = stream.write_all(&serde_json::to_vec(&self.request)?);
        stream.set_nonblocking(true)?;
        result.context("send terminal resume request")
    }

    pub(super) fn failed(&mut self) -> bool {
        if !self.failed && self.dispatched {
            let mut byte = [0u8];
            if let Some(stream) = self.stream.as_mut() {
                self.failed = matches!(stream.read(&mut byte), Ok(1) if byte[0] == FAILED);
            }
        }
        self.failed
    }

    pub(super) fn recover(&mut self, args: &[OsString]) -> Result<()> {
        ensure!(
            !self.dispatched || self.failed(),
            "terminal process still live or unconfirmed; refusing a duplicate launch"
        );
        self.request.args = encode(args);
        self.dispatched = false;
        self.failed = false;
        self.launch()
    }

    pub(super) fn verified(&mut self, pid: u32, uuid: &str, env: &[u8]) -> Result<()> {
        self.stream = None;
        if let Some(pane) = self.request.pane.as_deref() {
            ensure!(herdr(env) == Some(pane), "resumed pane changed");
            herdr::link(env, pane, pid, uuid)?;
        }
        Ok(())
    }

    pub(super) fn matches_environment(&self, env: &[u8]) -> bool {
        fingerprint(env) == self.environment
    }
}

fn encode(args: &[OsString]) -> Vec<Vec<u8>> {
    args.iter().map(|s| s.as_bytes().to_vec()).collect()
}
