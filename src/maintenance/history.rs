//! Identify reset records and restart receipts before staging a purge.
use super::{present, real_directory};
use crate::{fsutil, reset, restart_receipt::Recovery};
use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    path::{Path, PathBuf},
};

fn owner_key(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn receipt_name(name: &str) -> bool {
    name.strip_prefix("resume-")
        .and_then(|s| s.strip_suffix(".json"))
        .is_some_and(|s| s.len() == 6 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// The manifest contains basenames only. Derive the live parent from the kind;
/// a damaged manifest must never select an arbitrary path for deletion or restore.
pub(super) fn location(root: &Path, name: &str) -> Result<PathBuf> {
    if name == "last-check.json" || name.strip_suffix(".json").is_some_and(owner_key) {
        Ok(root.join("reset").join(name))
    } else if receipt_name(name) {
        Ok(root.join(name))
    } else {
        anyhow::bail!("invalid history filename in purge journal")
    }
}

// Older status records can omit slots and warning. Future records with extra
// fields may represent state this release doesn't know how to retire.
fn known_watch_status(bytes: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return false;
    };
    let Some(fields) = value.as_object() else {
        return false;
    };
    fields.contains_key("last_check")
        && fields
            .keys()
            .all(|k| matches!(k.as_str(), "last_check" | "decisions" | "slots" | "warning"))
        && serde_json::from_value::<reset::WatchStatus>(value).is_ok()
}

#[derive(Default)]
pub(super) struct History {
    pub remove: BTreeMap<String, [u8; 32]>,
    pub pending: Vec<PathBuf>,
    pub unrecognized: Vec<PathBuf>,
    // Held from inspection until staging and commit finish. A watcher may update status
    // without holding registry.lock, and a dispatched redemption can still update its journal.
    locks: Vec<File>,
}

impl History {
    pub fn inspect(root: &Path) -> Result<Self> {
        let mut history = Self::default();
        let dir = root.join("reset");
        fsutil::private_dir(&dir)?;
        history.locks.push(
            fsutil::lock(&dir.join("watch.lock"), true, false)
                .context("purge requires a stopped reset monitor; stop it and retry")?,
        );

        let mut owners = BTreeSet::new();
        for entry in fs::read_dir(&dir)? {
            let name = entry?.file_name();
            if let Some(key) = name
                .to_str()
                .and_then(|s| s.strip_suffix(".lock").or_else(|| s.strip_suffix(".json")))
                .filter(|s| owner_key(s))
            {
                owners.insert(key.to_owned());
            }
        }
        for key in owners {
            history.locks.push(
                fsutil::lock(&dir.join(format!("{key}.lock")), true, false)
                    .context("purge requires finished reset operations; wait and retry")?,
            );
            let name = format!("{key}.json");
            if present(&dir.join(&name))? {
                history.inspect_file(root, &name)?;
            }
        }
        if present(&dir.join("last-check.json"))? {
            history.inspect_file(root, "last-check.json")?;
        }
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str().filter(|name| receipt_name(name)) {
                history.inspect_file(root, name)?;
            }
        }
        Ok(history)
    }

    fn inspect_file(&mut self, root: &Path, name: &str) -> Result<()> {
        let path = location(root, name)?;
        if fsutil::regular(&path).is_err() {
            self.unrecognized.push(path);
            return Ok(());
        }
        let bytes = fs::read(&path)?;
        let unresolved = if name == "last-check.json" {
            known_watch_status(&bytes).then_some(false)
        } else if receipt_name(name) {
            Recovery::recognizes(&bytes).then_some(false)
        } else {
            reset::journal_unresolved(&bytes).ok()
        };
        match unresolved {
            Some(false) => {
                self.remove
                    .insert(name.to_owned(), Sha256::digest(bytes).into());
            }
            Some(true) => self.pending.push(path),
            None => self.unrecognized.push(path),
        }
        Ok(())
    }

    pub fn verify_staged(&self, directory: &Path) -> Result<()> {
        for (name, digest) in &self.remove {
            let path = directory.join(name);
            fsutil::regular(&path)?;
            let actual: [u8; 32] = Sha256::digest(fs::read(path)?).into();
            anyhow::ensure!(
                &actual == digest,
                "history file changed during purge; retry"
            );
        }
        Ok(())
    }
}

pub(super) fn sync_reset(root: &Path, names: &[String]) -> Result<()> {
    if names.iter().any(|name| !receipt_name(name)) {
        let dir = root.join("reset");
        real_directory(&dir)?;
        super::sync_directory(&dir)?;
    }
    Ok(())
}
