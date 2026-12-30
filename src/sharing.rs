use anyhow::{Context, Result, bail};
use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

#[cfg(unix)]
fn symlink(source: &Path, dest: &Path, _directory: bool) -> std::io::Result<()> {
    std::os::unix::fs::symlink(source, dest)
}

#[cfg(windows)]
fn symlink(source: &Path, dest: &Path, directory: bool) -> Result<()> {
    // Hardlinks detach after atomic replacement, which would split shared settings/history.
    let result = if directory {
        std::os::windows::fs::symlink_dir(source, dest)
    } else {
        std::os::windows::fs::symlink_file(source, dest)
    };
    result.with_context(|| format!("create shared link {}: Windows sharing requires Developer Mode (Settings > System > For developers) or the Create symbolic links privilege", dest.display()))
}

fn append_file(path: &Path) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path)?;
    Ok(())
}

const CONFIG_ITEMS: &[&str] = &[
    "config.toml",
    "AGENTS.md",
    "AGENTS.override.md",
    "skills",
    "hooks",
    "hooks.json",
    "rules",
    "agents",
];
pub(crate) const HISTORY_DIRS: &[&str] = &["sessions", "archived_sessions", "thread-writer-locks"];
pub(crate) const HISTORY_FILES: &[&str] = &["history.jsonl", "session_index.jsonl"];

fn link(source: &Path, dest: &Path) -> Result<()> {
    link_with_kind(source, dest, source.is_dir())
}

pub(crate) fn link_with_kind(source: &Path, dest: &Path, directory: bool) -> Result<()> {
    if !check_link(source, dest)? {
        symlink(source, dest, directory)?;
    }
    Ok(())
}

/// Validate an existing shared link without creating it or replacing private data.
pub(crate) fn check_link(source: &Path, dest: &Path) -> Result<bool> {
    match fs::symlink_metadata(dest) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let target = fs::read_link(dest)?;
            // Resolve relative links, including existing links from hand-made profiles.
            let target = if target.is_absolute() {
                target
            } else {
                dest.parent().context("link parent")?.join(target)
            };
            if crate::fsutil::absolute(&target)? != crate::fsutil::absolute(source)? {
                bail!(
                    "{} already links elsewhere; refusing to replace it",
                    dest.display()
                );
            }
            Ok(true)
        }
        Ok(_) => bail!(
            "{} contains private data; sharing requires an empty destination. Preserve/merge it into {} first",
            dest.display(),
            source.display()
        ),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

pub fn config(main: &Path, home: &Path) -> Result<()> {
    // Establish these links before Codex can create independent defaults in a new home.
    append_file(&main.join("config.toml"))?;
    for name in ["skills", "hooks", "rules", "agents"] {
        fs::create_dir_all(main.join(name))?;
    }
    for item in CONFIG_ITEMS {
        let source = main.join(item);
        if source.exists() {
            link(&source, &home.join(item))?;
        }
    }
    // Named Codex configuration profiles are files next to config.toml.
    for entry in fs::read_dir(main)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.ends_with(".config.toml"))
        {
            link(&entry.path(), &home.join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// CDXC:AgentProviders 2026-09-05 DECISION:
/// Accounts share conversations so the user can resume or fork the same Codex session under another login, matching their cswap --share-history wrappers.
/// SQLite uses one canonical directory via the launch override, not individual database symlinks, so WAL and SHM files stay together.
/// Codex's thread-writer-locks directory is shared too, preventing two account homes from independently owning the same conversation writer.
#[derive(Default)]
pub(crate) struct HistoryLinks {
    // Only record links this operation created. Main-home transcripts may be in use.
    created: Vec<(PathBuf, PathBuf, bool)>,
}

/// Removes the link itself, never what it leads to.
pub(crate) fn remove_link(path: &Path, _directory: bool) -> std::io::Result<()> {
    #[cfg(windows)]
    if _directory {
        return fs::remove_dir(path);
    }
    fs::remove_file(path)
}

/// Whether `dest` is a link that leads to `source`.
pub(crate) fn links_to(source: &Path, dest: &Path) -> Result<bool> {
    match fs::symlink_metadata(dest) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let target = dest
                .parent()
                .context("link parent")?
                .join(fs::read_link(dest)?);
            Ok(crate::fsutil::absolute(&target)? == crate::fsutil::absolute(source)?)
        }
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
        _ => Ok(false),
    }
}

pub(crate) fn history_items() -> impl Iterator<Item = (&'static str, bool)> {
    HISTORY_DIRS
        .iter()
        .map(|&n| (n, true))
        .chain(HISTORY_FILES.iter().map(|&n| (n, false)))
}

impl HistoryLinks {
    pub(crate) fn apply(&mut self, main: &Path, home: &Path) -> Result<()> {
        // Check the SQLite anchor even when preparing a dormant account snapshot.
        sqlite_home(main)?;
        if main == home {
            return Ok(());
        }
        let mut missing = Vec::new();
        for (name, directory) in history_items() {
            let source = main.join(name);
            let dest = home.join(name);
            match fs::metadata(&source) {
                Ok(meta) if (directory && !meta.is_dir()) || (!directory && !meta.is_file()) => {
                    bail!(
                        "unexpected file type for shared history at {}",
                        source.display()
                    )
                }
                Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
                _ => (),
            }
            if !check_link(&source, &dest).context("cannot share private history")? {
                missing.push((dest, source, directory));
            }
        }
        // Prepare every source before exposing any new link in the account home.
        for (name, directory) in history_items() {
            let source = main.join(name);
            if directory {
                fs::create_dir_all(source)?;
            } else {
                append_file(&source)?;
            }
        }
        for (dest, source, directory) in missing {
            symlink(&source, &dest, directory)?;
            self.created.push((dest, source, directory));
        }
        Ok(())
    }

    pub(crate) fn rollback(&mut self) -> Result<()> {
        let mut errors = Vec::new();
        for (dest, source, directory) in self.created.drain(..).rev() {
            let remove = || -> Result<()> {
                match fs::read_link(&dest) {
                    Ok(target) if target == source => (),
                    Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                    _ => bail!("link changed since creation"),
                }
                Ok(remove_link(&dest, directory)?)
            };
            if let Err(e) = remove() {
                errors.push(format!("{}: {e:#}", dest.display()));
            }
        }
        anyhow::ensure!(
            errors.is_empty(),
            "could not roll back shared history: {}",
            errors.join(", ")
        );
        Ok(())
    }
}

pub fn history(main: &Path, home: &Path) -> Result<()> {
    let mut links = HistoryLinks::default();
    if let Err(e) = links.apply(main, home) {
        links
            .rollback()
            .with_context(|| format!("history setup failed ({e:#})"))?;
        return Err(e);
    }
    Ok(())
}

/// A crashed or older enable operation could leave links without a saved
/// preference. A private launch must never combine those links with private SQLite.
pub(crate) fn check_private_history(main: &Path, home: &Path) -> Result<()> {
    for (name, _) in history_items() {
        let dest = home.join(name);
        if links_to(&main.join(name), &dest)? {
            bail!(
                "{} links to shared history while sharing is disabled; run with --share-history to finish setup or --no-share-history to take the links out",
                dest.display()
            );
        }
    }
    Ok(())
}

pub fn sqlite_home(main: &Path) -> Result<std::path::PathBuf> {
    let config = main.join("config.toml");
    let text = match fs::read_to_string(&config) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let config: toml::Value = toml::from_str(&text)
        .map_err(|_| anyhow::anyhow!("invalid main Codex config.toml (contents omitted)"))?;
    if let Some(value) = config.get("sqlite_home") {
        let path = Path::new(
            value
                .as_str()
                .context("sqlite_home must be a path string")?,
        );
        let resolved =
            crate::fsutil::resolve_config_path(path, main, &crate::fsutil::config_user_home()?);
        match fs::metadata(&resolved) {
            Ok(meta) if !meta.is_dir() => bail!("sqlite_home must refer to a directory"),
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
            _ => (),
        }
        return Ok(resolved);
    }
    Ok(main.to_owned())
}
