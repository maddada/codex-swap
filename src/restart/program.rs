//! Bind a restart to the program used by this terminal. The shell issuing
//! the switch can have a different PATH, npm prefix or --codex-bin.
use super::supervisor::Launcher;
use anyhow::{Context, Result, ensure};
use std::{
    ffi::{CString, OsStr},
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Program {
    pub path: PathBuf,
    identity: (u64, u64, u64, i64, i64),
}

impl Program {
    pub fn inspect(pid: u32, launcher: Option<&Launcher>, env: &[u8]) -> Result<Self> {
        let recorded = match launcher {
            Some(l) if l.program.is_some() => l.program.clone(),
            Some(l) if !l.pane => legacy_override(l.pid)?,
            _ => None,
        };
        let path = match recorded {
            Some(path) => path,
            None => legacy_path(pid, env)?,
        };
        Self::at(path)
    }

    fn at(path: PathBuf) -> Result<Self> {
        ensure!(path.is_absolute(), "original Codex program is not absolute");
        let path = crate::launcher::resolve_binary(path.as_os_str())
            .context("original Codex executable is unavailable; restore that installation before moving this session")?;
        let name = CString::new(path.as_os_str().as_bytes())?;
        ensure!(
            unsafe { libc::faccessat(libc::AT_FDCWD, name.as_ptr(), libc::X_OK, libc::AT_EACCESS) }
                == 0,
            "original Codex program is not executable by this user"
        );
        let m = fs::metadata(&path)?;
        Ok(Self {
            path,
            identity: (m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec()),
        })
    }

    pub(super) fn verify(&self) -> Result<()> {
        ensure!(
            &Self::at(self.path.clone())? == self,
            "original Codex installation changed"
        );
        Ok(())
    }
}

// Before the program was recorded, an explicitly configured wrapper
// could still be identified on the registered launcher. Never resolve a
// bare command through the switching shell's PATH.
fn legacy_override(pid: u32) -> Result<Option<PathBuf>> {
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let argv = fs::read(proc.join("cmdline"))?;
    let mut words = argv.split(|b| *b == 0).skip(1).take_while(|w| *w != b"--");
    let mut explicit = None;
    while let Some(word) = words.next() {
        if word == b"--codex-bin" {
            explicit = words.next();
            break;
        }
        if let Some(v) = word.strip_prefix(b"--codex-bin=") {
            explicit = Some(v);
            break;
        }
    }
    let env = fs::read(proc.join("environ"))?;
    let path = explicit.or_else(|| {
        env.split(|b| *b == 0)
            .find_map(|v| v.strip_prefix(b"XSWAP_CODEX_BIN="))
    });
    let Some(path) = path.filter(|p| p.contains(&b'/')) else {
        return Ok(None);
    };
    Ok(Some(
        fs::canonicalize(proc.join("cwd"))?.join(OsStr::from_bytes(path)),
    ))
}

// Older launchers and standalone sessions have no saved entry point.
// Node execs the native image, adding npm installation metadata. A package
// upgrade can move the running image under a temporary .codex-* path before
// unlinking it, while the original package's bin/codex.js stays available.
fn legacy_path(pid: u32, env: &[u8]) -> Result<PathBuf> {
    let exe = format!("/proc/{pid}/exe");
    let mut image = fs::read_link(&exe)?;
    let deleted = fs::metadata(&exe)?.nlink() == 0;
    if deleted {
        if let Some(raw) = image.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
            image = PathBuf::from(OsStr::from_bytes(raw));
        }
    }
    if let Some(root) = env
        .split(|b| *b == 0)
        .find_map(|s| s.strip_prefix(b"CODEX_MANAGED_PACKAGE_ROOT="))
        .map(|b| Path::new(OsStr::from_bytes(b)))
    {
        if let Some(path) = npm_entry(root, &image, deleted) {
            return Ok(path);
        }
    }
    Ok(image)
}

fn npm_entry(root: &Path, image: &Path, deleted: bool) -> Option<PathBuf> {
    let scope = root.parent()?;
    if !root.is_absolute() || !root.ends_with("@openai/codex") || !image.ends_with("bin/codex") {
        return None;
    }
    let package = image
        .strip_prefix(scope)
        .ok()?
        .components()
        .next()?
        .as_os_str()
        .to_str()?;
    let matches = image.starts_with(root)
        || package.starts_with("codex-linux-")
        || (deleted && package.starts_with(".codex-"));
    let path = root.join("bin/codex.js");
    (matches && path.is_file()).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_npm_entry_is_bound_to_the_original_installation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let scope = dir.path().join("@openai");
        let root = scope.join("codex");
        let entry = root.join("bin/codex.js");
        fs::create_dir_all(entry.parent().unwrap())?;
        fs::write(&entry, "")?;
        let vendor = "node_modules/@openai/codex-linux-x64/vendor/arch/bin/codex";
        let old = scope.join(".codex-upgrade").join(vendor);
        assert_eq!(
            npm_entry(&root, &root.join(vendor), false),
            Some(entry.clone())
        );
        assert_eq!(npm_entry(&root, &old, true), Some(entry));
        assert!(npm_entry(&root, &old, false).is_none());
        assert!(npm_entry(&root, Path::new("/other/bin/codex"), true).is_none());
        Ok(())
    }
}
