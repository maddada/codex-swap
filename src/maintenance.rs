mod history;

use crate::{
    cli::{Cli, Output},
    fsutil,
    store::Store,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
};

fn real_directory(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    #[cfg(windows)]
    let link = {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
    };
    #[cfg(unix)]
    let link = metadata.file_type().is_symlink();
    if link || !metadata.is_dir() {
        bail!(
            "purge requires a real managed directory: {}",
            path.display()
        );
    }
    Ok(())
}

// The registry lock covers the journal, its quarantine and the account tree.
// A prepared purge is reversible. Once committed, the live registry no longer
// references retired homes and cleanup can be retried without restoring them.
const JOURNAL: &str = ".xswap-purge.json";
const PREFIX: &str = ".purge-accounts-";
const REGISTRY_FILES: [&str; 2] = ["accounts.json", "reset-policies.json"];

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PurgeJournal {
    quarantine: String,
    committed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    history: Vec<String>,
}

fn present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn managed_home_names(profiles: &Path) -> Result<BTreeSet<std::ffi::OsString>> {
    let mut names = BTreeSet::new();
    if present(profiles)? {
        real_directory(profiles)?;
        for entry in fs::read_dir(profiles)? {
            let entry = entry?;
            let home = entry.path();
            real_directory(&home)?;
            if home.canonicalize()? != home {
                bail!("purge refused: managed account path is not canonical");
            }
            names.insert(entry.file_name());
        }
    }
    Ok(names)
}

fn sync_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

impl PurgeJournal {
    fn read(root: &Path) -> Result<Option<Self>> {
        let Some(bytes) = fsutil::optional_bytes(&root.join(JOURNAL))? else {
            return Ok(None);
        };
        let entry: Self = serde_json::from_slice(&bytes).context("invalid xswap purge journal")?;
        let suffix = entry.quarantine.strip_prefix(PREFIX).unwrap_or("");
        if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_alphanumeric()) {
            bail!("invalid xswap purge quarantine name");
        }
        for name in &entry.history {
            history::location(root, name)?;
        }
        Ok(Some(entry))
    }

    fn directory(&self, root: &Path) -> Result<PathBuf> {
        let path = root.join(&self.quarantine);
        if present(&path)? {
            // Never follow a replacement directory link or create a missing quarantine.
            real_directory(&path)?;
            fsutil::private_dir(&path)?;
        }
        Ok(path)
    }

    fn forget(&self, root: &Path, directory: &Path) -> Result<()> {
        if present(directory)? {
            fs::remove_dir(directory)?;
        }
        fs::remove_file(root.join(JOURNAL))?;
        sync_directory(root)
    }

    fn clean(&self, root: &Path, protected: &[&Path]) -> Result<()> {
        let directory = self.directory(root)?;
        for home in protected {
            let home = fsutil::absolute(home)?;
            if home.starts_with(&directory) || directory.starts_with(&home) {
                bail!(
                    "the retired directory overlaps a retained home: {}",
                    home.display()
                );
            }
        }
        let profiles = directory.join("accounts");
        if present(&profiles)? {
            real_directory(&profiles)?;
            fs::remove_dir_all(profiles)?;
        }
        for name in REGISTRY_FILES
            .into_iter()
            .chain(self.history.iter().map(String::as_str))
        {
            let path = directory.join(name);
            if present(&path)? {
                fsutil::regular(&path)?;
                fs::remove_file(path)?;
            }
        }
        self.forget(root, &directory)
    }
}

/// Called under registry.lock before Store reads accounts.json. Restore a purge
/// interrupted before commit. A committed tree may safely wait for the next
/// confirmed purge, even when a new registry has already been created.
pub(crate) fn recover_interrupted_purge(root: &Path) -> Result<()> {
    let Some(entry) = PurgeJournal::read(root)? else {
        return Ok(());
    };
    if entry.committed {
        return Ok(());
    }
    let directory = entry.directory(root)?;
    let restore = |name: &str, destination: PathBuf| -> Result<()> {
        let retired = directory.join(name);
        if present(&retired)? {
            real_directory(
                destination
                    .parent()
                    .context("missing purge destination parent")?,
            )?;
            if present(&destination)? {
                bail!(
                    "cannot restore {name} from interrupted purge: the destination already exists; inspect {}",
                    directory.display()
                );
            }
            fs::rename(retired, destination)?;
        }
        Ok(())
    };
    for name in std::iter::once("accounts").chain(REGISTRY_FILES) {
        restore(name, root.join(name))?;
    }
    for name in &entry.history {
        restore(name, history::location(root, name)?)?;
    }
    history::sync_reset(root, &entry.history)?;
    if present(&directory)? {
        sync_directory(&directory)?;
    }
    sync_directory(root)?;
    entry.forget(root, &directory)
}

fn retire_managed(
    root: &Path,
    protected: &[&Path],
    expected_homes: &BTreeSet<std::ffi::OsString>,
    expected_registry: Option<&[u8]>,
    records: &history::History,
) -> Result<()> {
    if let Some(previous) = PurgeJournal::read(root)? {
        anyhow::ensure!(previous.committed, "unfinished purge preparation");
        previous.clean(root, protected).with_context(|| {
            format!(
                "previous purge committed; fix the cleanup error under {} and retry purge",
                root.join(previous.quarantine).display()
            )
        })?;
    }
    if !present(&root.join("accounts"))?
        && !present(&root.join("accounts.json"))?
        && !present(&root.join("reset-policies.json"))?
        && records.remove.is_empty()
    {
        return Ok(());
    }
    let temp = fsutil::private_tempdir(root, PREFIX)?;
    let mut entry = PurgeJournal {
        quarantine: temp
            .path()
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid purge directory name")?
            .to_owned(),
        committed: false,
        history: records.remove.keys().cloned().collect(),
    };
    let journal = root.join(JOURNAL);
    fsutil::create_json(&journal, &entry)?;
    let directory = temp.keep();
    let result: Result<()> = (|| {
        for name in std::iter::once("accounts").chain(REGISTRY_FILES) {
            let source = root.join(name);
            if present(&source)? {
                if name != "accounts" {
                    fsutil::regular(&source)?;
                }
                fs::rename(&source, directory.join(name))
                    .with_context(|| format!("stage {name} for purge"))?;
            }
        }
        for name in &entry.history {
            let source = history::location(root, name)?;
            real_directory(source.parent().context("missing history parent")?)?;
            fs::rename(&source, directory.join(name))
                .with_context(|| format!("stage {name} for purge"))?;
        }
        records.verify_staged(&directory)?;
        history::sync_reset(root, &entry.history)?;
        // The whole tree was moved in one rename. Verify the staged objects
        // before committing so a new folder cannot be swept up during purge.
        anyhow::ensure!(
            managed_home_names(&directory.join("accounts"))? == *expected_homes
                && fsutil::optional_bytes(&directory.join("accounts.json"))?.as_deref()
                    == expected_registry,
            "managed accounts changed during purge; review the accounts and retry"
        );
        sync_directory(&directory)?;
        sync_directory(root)?;
        entry.committed = true;
        fsutil::atomic_json(&journal, &entry)
    })();
    if let Err(error) = result {
        recover_interrupted_purge(root).with_context(|| {
            format!(
                "purge preparation failed ({error:#}); restore the pending purge at {}",
                directory.display()
            )
        })?;
        return Err(error);
    }
    entry.clean(root, protected).with_context(|| {
        format!(
            "purge committed; cleanup remains in {}. Fix the cleanup error and retry purge",
            directory.display()
        )
    })
}

/// CDXC:AgentProviders 2026-09-06 WHY:
/// Removing the registry lock file would allow a concurrent process to lock a new inode while purge still holds the old one.
/// Purge retains lock files and removes the registry, managed account tree and abandoned login homes; shared links are unlinked without following their targets.
pub fn purge(cli: &Cli, yes: bool, output: &Output) -> Result<()> {
    let store = Store::open(cli)?;
    let profiles = store.root.join("accounts");
    let protected: Vec<_> = std::iter::once(&store.data.main_home)
        .chain(
            store
                .data
                .accounts
                .iter()
                .filter(|a| !a.managed)
                .map(|a| &a.home),
        )
        .map(|home| home.as_path())
        .collect();
    for home in &protected {
        let home = fsutil::absolute(home)?;
        let reset_dir = store.root.join("reset");
        if [profiles.as_path(), reset_dir.as_path()]
            .iter()
            .any(|dir| home.starts_with(dir) || dir.starts_with(&home))
        {
            bail!(
                "purge refused: managed data overlaps an original or adopted Codex home ({})",
                home.display()
            );
        }
    }
    let mut homes = BTreeSet::from([store.data.main_home.clone()]);
    let registry = store.root.join("accounts.json");
    let initial_registry = fsutil::optional_bytes(&registry)?;
    let managed_homes = managed_home_names(&profiles)?;
    for account in &store.data.accounts {
        homes.insert(account.home.clone());
        if account.managed && account.home.parent() != Some(profiles.as_path()) {
            bail!("purge refused: managed home is outside the owned account directory");
        }
    }
    homes.extend(managed_homes.iter().map(|name| profiles.join(name)));
    let staging = crate::login_staging::directories(&store, &protected)?;
    homes.extend(staging.iter().map(|directory| directory.path().to_owned()));
    if !yes {
        if !std::io::stdin().is_terminal() {
            bail!(
                "purge requires interactive confirmation; use --yes to confirm deletion of xswap-managed credentials and history"
            );
        }
        eprintln!(
            "Delete the xswap registry, {} managed account home(s) and {} login staging home(s), completed reset history and restart recovery lists under {}? Original/adopted homes and unresolved redemptions will remain.",
            managed_homes.len(),
            staging.len(),
            store.root.display()
        );
        eprint!("Type purge to confirm: ");
        std::io::stderr().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if answer.trim() != "purge" {
            bail!("purge cancelled");
        }
    }
    // Stage output paths before any destructive action. Unix paths may be
    // printable in a terminal but unrepresentable in JSON.
    let retained = if output.json {
        Some((
            serde_json::to_value(&protected)?,
            serde_json::to_value(&store.root)?,
        ))
    } else {
        None
    };
    anyhow::ensure!(
        managed_home_names(&profiles)? == managed_homes
            && fsutil::optional_bytes(&registry)? == initial_registry,
        "managed accounts changed before purge; review the accounts and retry"
    );
    let records = history::History::inspect(&store.root)?;
    // Lock forgotten managed homes and staging too: remove retains data, and login releases Store.
    let _leases: Vec<_> = homes
        .iter()
        .map(|home| store.lease(home, true))
        .collect::<Result<_>>()?;
    // std::fs::remove_dir_all does not follow symbolic links, including shared history/config.
    let mut staging_removed = 0;
    for directory in staging {
        staging_removed += usize::from(directory.remove(&store.root)?);
    }
    retire_managed(
        &store.root,
        &protected,
        &managed_homes,
        initial_registry.as_deref(),
        &records,
    )?;
    if let Some((homes, lock_dir)) = retained {
        serde_json::to_writer_pretty(
            std::io::stdout().lock(),
            &serde_json::json!({
                "schemaVersion": 1,
                "purged": true,
                "managedHomesRemoved": managed_homes.len(),
                "loginStagingHomesRemoved": staging_removed,
                "retainedHomes": homes,
                "retainedLockDirectory": lock_dir,
                "historyFilesRemoved": records.remove.len(),
                "retainedResetJournals": records.pending,
                "unrecognizedHistoryFiles": records.unrecognized
            }),
        )?;
        println!();
    } else {
        println!(
            "Purged xswap registry, {} managed account home(s), {} login staging home(s) and {} history file(s). Original/adopted homes and lock files retained.",
            managed_homes.len(),
            staging_removed,
            records.remove.len(),
        );
        for path in &records.pending {
            println!("Retained unresolved reset journal {path:?}");
        }
        for path in &records.unrecognized {
            println!("Retained unrecognized history file {path:?}");
        }
    }
    Ok(())
}
