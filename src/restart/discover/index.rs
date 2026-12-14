//! Evidence for an idle, supervised Codex whose SQLite pool has closed.
//! Only reached after validating the foreground writer, log, header and arguments.
use super::{History, Session};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, config::DbConfig};
use std::{
    ffi::OsStr,
    fs,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::Duration,
};

pub(super) fn state_file(name: &str) -> bool {
    name.strip_prefix("state_")
        .and_then(|s| s.strip_suffix(".sqlite"))
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
}

fn index_path(dir: &Path) -> Result<PathBuf> {
    let mut found = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(state_file) {
            ensure!(
                found.is_none(),
                "multiple state databases; retry with an active terminal"
            );
            crate::fsutil::regular(&entry.path())?;
            found = Some(entry.path());
        }
    }
    found.context("shared state database unavailable")
}

fn verify_row(dir: &Path, session: &Session) -> Result<()> {
    let path = index_path(dir)?;
    let db = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(Duration::from_millis(50))?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false)?;
    let (log, cwd): (String, String) = db
        .query_one(
            "SELECT rollout_path, cwd FROM main.threads
             WHERE id=?1 AND source='cli' AND archived=0",
            [&session.uuid],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .context("expected one active CLI record in shared history")?;
    let log = Path::new(&log);
    let cwd = Path::new(&cwd);
    ensure!(
        cwd.is_absolute()
            && cwd.canonicalize()? == session.cwd
            && log.is_absolute()
            && log.canonicalize()? == session.rollout,
        "indexed project or log differs from the running terminal"
    );
    session.verify_saved()
}

pub(super) fn verify_idle(history: &History, session: &Session, args: &[u8]) -> Result<()> {
    let env = fs::read(format!("/proc/{}/environ", session.pid))?;
    let variable = |name: &[u8]| {
        env.split(|b| *b == 0)
            .find_map(|part| part.strip_prefix(name))
            .map(|s| Path::new(OsStr::from_bytes(s)))
    };
    let home = variable(b"CODEX_HOME=").context("missing supervised Codex home")?;
    ensure!(home.is_absolute(), "invalid Codex home");
    let home = home.canonicalize()?;
    let explicit = variable(b"CODEX_SQLITE_HOME=");
    if let Some(path) = explicit {
        ensure!(
            path.is_absolute() && path.canonicalize()? == history.sqlite,
            "different SQLite home"
        );
    }
    // invocation() has already validated the path of every sqlite_home override.
    if home != history.main {
        ensure!(
            explicit.is_some()
                && args
                    .split(|b| *b == 0)
                    .any(|a| a.starts_with(b"sqlite_home=")),
            "missing explicit shared SQLite configuration"
        );
    }
    ensure!(
        home.join("sessions").canonicalize()? == history.sessions
            && home.join("thread-writer-locks").canonicalize()? == history.locks,
        "history links changed"
    );
    verify_row(&history.sqlite, session)
}
