//! Attribute a foreground Linux Codex TUI to one persisted thread. A filename,
//! process name or recent modification time alone is not a session identity.
mod index;

use super::valid_uuid;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, ErrorKind, Read},
    os::unix::{
        ffi::OsStrExt,
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

#[derive(Debug)]
pub(crate) struct BlockedSessions(pub Vec<String>);

impl std::fmt::Display for BlockedSessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cannot resume every running Codex")?;
        for reason in &self.0 {
            write!(f, "\n{reason}")?;
        }
        Ok(())
    }
}

impl std::error::Error for BlockedSessions {}

/// Display-only hint when the process denies access to its file descriptors.
/// Eligibility still requires full inspection of the executable and terminal.
fn controlling_tty(pid: u32) -> Option<PathBuf> {
    let stat = fs::read(format!("/proc/{pid}/stat")).ok()?;
    let end = stat.iter().rposition(|b| *b == b')')?;
    let device: u32 = std::str::from_utf8(&stat[end + 1..])
        .ok()?
        .split_whitespace()
        .nth(4)?
        .parse()
        .ok()?;
    if device == 0 {
        return None;
    }
    fs::read_dir("/dev/pts").ok()?.flatten().find_map(|entry| {
        let meta = entry.metadata().ok()?;
        (meta.file_type().is_char_device() && meta.rdev() == u64::from(device))
            .then(|| entry.path())
    })
}

pub(super) fn blocker(pid: u32, reason: impl std::fmt::Display) -> String {
    let tty = fs::read_link(format!("/proc/{pid}/fd/0"))
        .ok()
        .or_else(|| controlling_tty(pid));
    let terminal = tty
        .as_deref()
        .and_then(|p| p.strip_prefix("/dev/pts").ok())
        .and_then(Path::to_str)
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    match terminal {
        Some(n) => format!("PID {pid} (/dev/pts/{n}): {reason}"),
        None => format!("PID {pid}: {reason}"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Session {
    pub(super) pid: u32,
    pub(super) uuid: String,
    pub(super) cwd: PathBuf,
    pub(super) tty: PathBuf,
    start_ticks: u64,
    executable_inode: (u64, u64),
    rollout: PathBuf,
    inode: (u64, u64),
    forked_from: Option<String>,
    guardians: BTreeSet<String>,
}

pub(super) struct History {
    main: PathBuf,
    sessions: PathBuf,
    locks: PathBuf,
    sqlite: PathBuf,
}

impl History {
    fn open(main: &Path) -> Result<Self> {
        Ok(Self {
            main: main.canonicalize()?,
            sessions: main
                .join("sessions")
                .canonicalize()
                .context("no accessible shared Codex sessions directory")?,
            locks: main
                .join("thread-writer-locks")
                .canonicalize()
                .context("no accessible shared Codex thread lock directory")?,
            sqlite: crate::sharing::sqlite_home(main)?
                .canonicalize()
                .context("no accessible shared Codex SQLite directory")?,
        })
    }

    pub(super) fn session(&self, pid: u32, configured: &OsStr, root: &Path) -> Result<Session> {
        inspect(pid, self, configured, root)
    }
}

/// Inspect every PID and report each blocker before accepting a batch. During
/// preflight the caller also pins each PID and validates its terminal supervisor.
pub(super) fn inspect_group<T>(
    pids: &[u32],
    main: &Path,
    check: impl Fn(&History, u32) -> Result<(Session, T)>,
) -> Result<Vec<(Session, T)>> {
    if pids.is_empty() {
        return Ok(Vec::new());
    }
    let history = History::open(main).map_err(|e| {
        BlockedSessions(
            pids.iter()
                .map(|&pid| blocker(pid, format_args!("{e:#}")))
                .collect(),
        )
    })?;
    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    let mut blocked = Vec::new();
    for &pid in pids {
        match check(&history, pid) {
            Ok((session, extra)) if seen.insert(session.uuid.clone()) => {
                result.push((session, extra))
            }
            Ok(_) => blocked.push(blocker(pid, "another process reports the same thread")),
            Err(error) => blocked.push(blocker(pid, format_args!("{error:#}"))),
        }
    }
    if !blocked.is_empty() {
        return Err(BlockedSessions(blocked).into());
    }
    result.sort_by_key(|(session, _)| session.pid);
    Ok(result)
}

pub(super) fn discover(
    pids: &[u32],
    main: &Path,
    configured: &OsStr,
    root: &Path,
) -> Result<Vec<Session>> {
    Ok(inspect_group(pids, main, |history, pid| {
        Ok((history.session(pid, configured, root)?, ()))
    })?
    .into_iter()
    .map(|(session, ())| session)
    .collect())
}

fn rollout_id<'a>(name: &'a str, path: &Path, sessions: &Path) -> Result<&'a str> {
    let stem = name
        .strip_prefix("rollout-")
        .and_then(|s| s.strip_suffix(".jsonl"))
        .context("invalid rollout filename")?;
    let (stamp, id) = stem
        .split_at_checked(19)
        .context("invalid rollout filename")?;
    // Newer clients can append a second UUID. Only the first identifies
    // the writer, which must also match the metadata and exclusive lock.
    let ids = id.strip_prefix('-').context("invalid rollout thread ID")?;
    let id = match ids.split_once('_') {
        Some((thread, suffix)) if valid_uuid(suffix) => thread,
        _ => ids,
    };
    ensure!(valid_uuid(id), "invalid rollout thread ID");
    ensure!(
        stamp.is_ascii()
            && chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H-%M-%S").is_ok(),
        "invalid rollout timestamp"
    );
    let directory = sessions
        .join(&stamp[0..4])
        .join(&stamp[5..7])
        .join(&stamp[8..10]);
    ensure!(
        path.parent() == Some(directory.as_path()),
        "rollout is outside its shared session directory"
    );
    Ok(id)
}

/// Only replay an interactive invocation whose account/SQLite settings we
/// understand. Never replay user prompts, exec, fork, --last, profiles or flags
/// that could grant different permissions. Keep arguments out of diagnostics.
fn invocation(args: &[u8], sqlite: &Path) -> Result<Option<String>> {
    let mut words = args.strip_suffix(&[0]).unwrap_or(args).split(|&b| b == 0);
    words.next().context("missing Codex executable")?;
    while let Some(arg) = words.next() {
        match arg {
            b"--no-daemon" => (),
            b"-c" => {
                let setting = words.next().context("missing Codex setting")?;
                if setting == br#"cli_auth_credentials_store="file""# {
                    continue;
                }
                let path: toml::Value = std::str::from_utf8(setting)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .context("unsupported Codex configuration override")?;
                ensure!(
                    path.as_table().is_some_and(|t| t.len() == 1)
                        && path
                            .get("sqlite_home")
                            .and_then(|v| v.as_str())
                            .is_some_and(|s| Path::new(s).is_absolute()
                                && Path::new(s).canonicalize().is_ok_and(|p| p == sqlite)),
                    "unsupported Codex configuration override"
                );
            }
            b"resume" => {
                let id = words
                    .next()
                    .and_then(|s| std::str::from_utf8(s).ok())
                    .filter(|id| valid_uuid(id))
                    .context("resume command has no explicit thread UUID")?;
                ensure!(words.next().is_none(), "resume includes extra arguments");
                return Ok(Some(id.to_owned()));
            }
            b"app-server" => bail!(
                "Codex app-server is managed by its client and cannot be resumed as a terminal"
            ),
            _ => bail!("only plain interactive Codex sessions or resume UUID can be restarted"),
        }
    }
    Ok(None)
}

fn native_executable(name: &OsStr, links: u64, configured: &OsStr) -> bool {
    // Linux appends this suffix to /proc/PID/exe after an upgrade unlinks
    // the running image. A live file with the literal suffix is distinct.
    let name = if links == 0 {
        name.as_bytes()
            .strip_suffix(b" (deleted)")
            .map(OsStr::from_bytes)
            .unwrap_or(name)
    } else {
        name
    };
    name == "codex" || Some(name) == Path::new(configured).file_name()
}

fn inspect(pid: u32, history: &History, configured: &OsStr, root: &Path) -> Result<Session> {
    let History {
        sessions,
        locks,
        sqlite,
        ..
    } = history;
    let proc = PathBuf::from(format!("/proc/{pid}"));
    ensure!(
        fs::metadata(&proc)?.uid() == unsafe { libc::geteuid() },
        "process owner changed"
    );
    let image = proc.join("exe");
    let exe = fs::read_link(&image).context(
        "cannot inspect /proc executable; check access or finish this terminal manually",
    )?;
    let executable = fs::metadata(&image)?;
    let name = exe.file_name().context("unrecognized executable")?;
    ensure!(
        native_executable(name, executable.nlink(), configured),
        "process is not the native Codex TUI"
    );
    let args = fs::read(proc.join("cmdline"))?;
    let requested = invocation(&args, sqlite)?;
    let cwd = proc.join("cwd").canonicalize()?;
    let tty_fd = proc.join("fd/0");
    let tty = fs::read_link(&tty_fd)?;
    let meta = fs::metadata(&tty_fd)?;
    ensure!(
        meta.file_type().is_char_device() && tty.starts_with("/dev/pts"),
        "no restartable terminal"
    );
    for fd in ["fd/1", "fd/2"] {
        ensure!(
            fs::read_link(proc.join(fd))? == tty,
            "terminal output is redirected"
        );
    }
    let stat = fs::read(proc.join("stat"))?;
    let closing = stat
        .iter()
        .rposition(|&b| b == b')')
        .context("invalid process stat")?;
    let fields: Vec<&str> = std::str::from_utf8(&stat[closing + 1..])?
        .split_whitespace()
        .collect();
    let field = |i: usize| fields.get(i).context("incomplete process stat");
    ensure!(
        field(2)? == field(5)? && u64::from(field(4)?.parse::<i32>()? as u32) == meta.rdev(),
        "Codex is not the foreground terminal process group"
    );
    let start_ticks = field(19)?.parse()?;

    let mut writers = BTreeSet::new();
    let mut rollouts = Vec::new();
    let mut state_db = false;
    for entry in fs::read_dir(proc.join("fd"))? {
        let entry = entry?;
        let path = match fs::read_link(entry.path()) {
            Ok(p) => p,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let Some(name) = path.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        if let Some(id) = name.strip_suffix(".lock").filter(|s| valid_uuid(s)) {
            ensure!(
                path.parent() == Some(locks) && path.canonicalize()? == path,
                "thread writer belongs to a different Codex history"
            );
            let info = fs::read_to_string(proc.join("fdinfo").join(entry.file_name()))?;
            let held = info
                .lines()
                .filter_map(|l| l.strip_prefix("lock:"))
                .any(|l| {
                    let w: Vec<_> = l.split_whitespace().collect();
                    w.get(1..4) == Some(&["FLOCK", "ADVISORY", "WRITE"])
                        && w.get(4).and_then(|n| n.parse::<u32>().ok()) == Some(pid)
                });
            ensure!(
                held && same_file(&entry.path(), &path)?,
                "no stable exclusive thread writer"
            );
            ensure!(writers.insert(id.to_owned()), "duplicate thread writer");
        } else if name.starts_with("rollout-") && name.ends_with(".jsonl") {
            let id = rollout_id(name, &path, sessions)?;
            ensure!(
                path.canonicalize()? == path,
                "rollout belongs to a different Codex history"
            );
            let info = fs::read_to_string(proc.join("fdinfo").join(entry.file_name()))?;
            let flags = info
                .lines()
                .find_map(|l| l.strip_prefix("flags:"))
                .and_then(|s| i32::from_str_radix(s.trim(), 8).ok())
                .context("missing rollout open mode")?;
            ensure!(
                flags & libc::O_APPEND != 0 && flags & libc::O_ACCMODE != libc::O_RDONLY,
                "rollout is not open for append"
            );
            rollouts.push((id.to_owned(), path, entry.path()));
        } else if index::state_file(name) {
            ensure!(
                path.parent() == Some(sqlite)
                    && path.canonicalize()? == path
                    && same_file(&entry.path(), &path)?,
                "Codex uses a different SQLite state directory"
            );
            state_db = true;
        }
    }
    let mut primary = None;
    let mut guardians = BTreeSet::new();
    let mut parents = BTreeSet::new();
    for (id, path, fd) in rollouts {
        ensure!(
            writers.remove(&id),
            "open rollout and thread writer do not match"
        );
        let opened = open_regular(&fd)?;
        let m = opened.metadata()?;
        let inode = (m.dev(), m.ino());
        let saved = fs::metadata(&path)?;
        ensure!(
            (saved.dev(), saved.ino()) == inode && same_file(&fd, &path)?,
            "rollout changed during discovery"
        );
        match verify_header(opened, &id, &cwd)? {
            Thread::Cli(forked_from) => ensure!(
                primary.replace((id, path, inode, forked_from)).is_none(),
                "this terminal owns multiple CLI threads; finish or close the other conversations first"
            ),
            Thread::Guardian(parent) => {
                parents.insert(parent);
                guardians.insert(id);
            }
        }
    }
    let (id, path, inode, forked_from) =
        primary.context("no persisted rollout open in this TUI")?;
    ensure!(
        writers.is_empty(),
        "thread writer has no matching open log; save or finish the extra thread before retrying"
    );
    ensure!(
        parents.iter().all(|parent| parent == &id),
        "guardian belongs to another conversation"
    );
    ensure!(
        requested.as_deref().is_none_or(|s| s == id),
        "Codex changed its thread since launch"
    );
    ensure!(
        forked_from.is_none() || requested.is_some(),
        "a forked thread must have been opened with its explicit resume UUID"
    );
    let session = Session {
        pid,
        uuid: id,
        cwd,
        tty,
        start_ticks,
        executable_inode: (executable.dev(), executable.ino()),
        rollout: path,
        inode,
        forked_from,
        guardians,
    };
    // Idle pools may close every database handle. Neither the filename
    // nor a database row alone can establish ownership of a conversation.
    if !state_db {
        ensure!(
            super::supervisor::marker(root, pid)?.is_some(),
            "no open shared SQLite database or registered terminal supervisor"
        );
        index::verify_idle(history, &session, &args)
            .context("cannot confirm idle session in shared SQLite history")?;
    }
    Ok(session)
}

fn same_file(a: &Path, b: &Path) -> Result<bool> {
    let (a, b) = (fs::metadata(a)?, fs::metadata(b)?);
    Ok(a.is_file() && b.is_file() && (a.dev(), a.ino()) == (b.dev(), b.ino()))
}

fn open_regular(path: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    ensure!(f.metadata()?.is_file(), "rollout is not a regular file");
    Ok(f)
}

#[derive(PartialEq)]
enum Thread {
    Cli(Option<String>),
    Guardian(String),
}

fn verify_header(f: File, id: &str, cwd: &Path) -> Result<Thread> {
    #[derive(Deserialize)]
    struct Header {
        #[serde(rename = "type")]
        kind: String,
        payload: Metadata,
    }
    #[derive(Deserialize)]
    struct Metadata {
        id: String,
        session_id: Option<String>,
        parent_thread_id: Option<String>,
        forked_from_id: Option<String>,
        cwd: PathBuf,
        source: serde_json::Value,
    }
    const LIMIT: u64 = 2 * 1024 * 1024;
    let mut first = Vec::new();
    BufReader::new(f)
        .take(LIMIT + 1)
        .read_until(b'\n', &mut first)?;
    ensure!(
        first.len() as u64 <= LIMIT && first.last() == Some(&b'\n'),
        "incomplete rollout metadata"
    );
    let header: Header = serde_json::from_slice(&first)
        .ok()
        .context("invalid rollout metadata")?;
    let guardian = header.payload.source == serde_json::json!({"subagent":{"other":"guardian"}});
    ensure!(
        header.kind == "session_meta"
            && header.payload.id == id
            && header
                .payload
                .forked_from_id
                .as_deref()
                .is_none_or(valid_uuid)
            && (guardian || header.payload.source.as_str() == Some("cli")),
        "rollout is not the expected interactive CLI thread"
    );
    ensure!(
        header.payload.cwd.is_absolute() && header.payload.cwd.canonicalize()? == cwd,
        "rollout working directory differs from its terminal"
    );
    let meta = header.payload;
    if guardian {
        let parent = meta.parent_thread_id.context("missing guardian parent")?;
        ensure!(
            valid_uuid(&parent)
                && parent != id
                && meta.session_id.as_ref() == Some(&parent)
                && meta.forked_from_id.is_none(),
            "invalid guardian lineage"
        );
        Ok(Thread::Guardian(parent))
    } else {
        ensure!(
            meta.session_id.as_deref().is_none_or(|s| s == id),
            "CLI session ID mismatch"
        );
        Ok(Thread::Cli(meta.forked_from_id))
    }
}

impl Session {
    pub(super) fn same_rollout(&self, other: &Self) -> bool {
        self.uuid == other.uuid
            && self.cwd == other.cwd
            && self.rollout == other.rollout
            && self.inode == other.inode
            && self.forked_from == other.forked_from
    }

    pub(super) fn verify_saved(&self) -> Result<()> {
        let f = open_regular(&self.rollout)?;
        let m = f.metadata()?;
        ensure!(
            (m.dev(), m.ino()) == self.inode,
            "saved rollout was replaced"
        );
        ensure!(
            verify_header(f, &self.uuid, &self.cwd)? == Thread::Cli(self.forked_from.clone()),
            "saved thread lineage changed"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, os::unix::fs::symlink};
    const ID: &str = "019abcdef0-0000-7000-8000-1234567890ab";

    #[test]
    fn deleted_executable_suffix_requires_an_unlinked_codex_image() {
        let configured = OsStr::new("/opt/bin/client");
        for (name, links, expected) in [
            ("codex", 1, true),
            ("codex (deleted)", 0, true),
            ("client (deleted)", 0, true),
            ("codex (deleted)", 1, false),
            ("codex (deleted) (deleted)", 0, false),
            ("node (deleted)", 0, false),
        ] {
            assert_eq!(
                native_executable(OsStr::new(name), links, configured),
                expected
            );
        }
    }

    #[test]
    fn allow_only_equivalent_account_and_sqlite_overrides() {
        let root = tempfile::tempdir().unwrap();
        let sqlite = root.path().canonicalize().unwrap();
        let alias = sqlite.join("alias");
        symlink(&sqlite, &alias).unwrap();
        let id = "019abcde-0000-7000-8000-1234567890ab";
        let args = format!(
            "codex\0-c\0cli_auth_credentials_store=\"file\"\0-c\0sqlite_home='{}'\0--no-daemon\0resume\0{id}\0",
            alias.display()
        );
        assert_eq!(
            invocation(args.as_bytes(), &sqlite).unwrap().as_deref(),
            Some(id)
        );
        for words in [
            vec!["exec", "resume", id],
            vec!["--profile", "p", "resume", id],
            vec!["--no-daemon", "-c", "sqlite_home = '/elsewhere'"],
            vec!["-c", "sqlite_home = '.'"],
            vec!["-c", "cli_auth_credentials_store=\"auto\""],
            vec!["resume", "--last"],
            vec!["resume", ID],
            vec!["resume", id, "PRIVATE_PROMPT"],
            vec!["fork", id],
            vec!["app-server"],
        ] {
            let args = format!("codex\0{}", words.join("\0"));
            let error = invocation(args.as_bytes(), &sqlite).unwrap_err();
            assert!(!format!("{error:#}").contains("PRIVATE_PROMPT"));
        }
    }

    #[test]
    fn saved_header_requires_original_file_cwd_and_owner_thread() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap();
        let id = "019abcde-0000-7000-8000-1234567890ab";
        let dir = home.join("2026/11/29");
        fs::create_dir_all(&dir).unwrap();
        let name = format!("rollout-2026-11-29T20-00-00-{id}.jsonl");
        let path = dir.join(&name);
        assert_eq!(rollout_id(&name, &path, &home).unwrap(), id);
        let suffix = "019abcde-0000-7000-8000-1234567890bb";
        let dual = name.replace(".jsonl", &format!("_{suffix}.jsonl"));
        assert_eq!(rollout_id(&dual, &dir.join(&dual), &home).unwrap(), id);
        for tail in ["_bad", "_", "_a_b", &format!("_{suffix}_{suffix}")] {
            let bad = name.replace(".jsonl", &format!("{tail}.jsonl"));
            assert!(rollout_id(&bad, &dir.join(&bad), &home).is_err());
        }
        assert!(rollout_id(&name, &home.join(&name), &home).is_err());
        let mut file = File::create(&path).unwrap();
        let header = serde_json::json!({"type":"session_meta","payload":{"id":id,"cwd":home,"source":"cli"}});
        writeln!(&mut file, "{header}").unwrap();
        let stat = file.metadata().unwrap();
        let s = Session {
            pid: 1,
            uuid: id.into(),
            tty: "/dev/pts/1".into(),
            start_ticks: 0,
            executable_inode: (0, 0),
            cwd: home.clone(),
            rollout: path.clone(),
            inode: (stat.dev(), stat.ino()),
            forked_from: None,
            guardians: BTreeSet::new(),
        };
        s.verify_saved().unwrap();
        for (field, value) in [
            ("source", serde_json::json!({"subagent":"review"})),
            ("id", serde_json::json!(ID)),
            ("cwd", serde_json::json!(&dir)),
            ("session_id", serde_json::json!(ID)),
            (
                "forked_from_id",
                serde_json::json!("019abcde-0000-7000-8000-1234567890bb"),
            ),
        ] {
            let mut bad = header.clone();
            bad["payload"][field] = value;
            fs::write(&path, format!("{bad}\n")).unwrap();
            assert!(s.verify_saved().is_err());
        }
        let replacement = home.join("replacement");
        fs::write(&replacement, format!("{header}\n")).unwrap();
        fs::rename(replacement, &path).unwrap();
        assert!(s.verify_saved().is_err());
    }
}
