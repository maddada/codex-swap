//! An account that keeps its own conversations again (`xswap run ACCOUNT --no-share-history`), and
//! the way back, which brings what it wrote meanwhile into the shared history.

use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashSet,
    fs,
    io::{ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use crate::sharing::{self, HISTORY_DIRS, HISTORY_FILES};

/// Folders whose files are conversations. The writer locks only matter while Codex runs.
const CONVERSATION_DIRS: &[&str] = &["sessions", "archived_sessions"];

/// The shared-history links taken out of an account home, so a failed change can put them back.
#[derive(Default)]
pub(crate) struct RemovedLinks {
    removed: Vec<(PathBuf, PathBuf, bool)>,
}

impl RemovedLinks {
    /// Takes out the links to `main`'s history and nothing else. A real file or folder and a link
    /// that leads elsewhere stay, and nothing in `main` is touched.
    pub(crate) fn take_out(&mut self, main: &Path, home: &Path) -> Result<()> {
        ensure!(main != home, "the main Codex home has no shared links");
        for (name, directory) in sharing::history_items() {
            let source = main.join(name);
            let dest = home.join(name);
            if sharing::links_to(&source, &dest)? {
                sharing::remove_link(&dest, directory)
                    .with_context(|| format!("remove shared link {}", dest.display()))?;
                self.removed.push((dest, source, directory));
            }
        }
        Ok(())
    }

    pub(crate) fn put_back(&mut self) -> Result<()> {
        for (dest, source, directory) in self.removed.drain(..).rev() {
            sharing::link_with_kind(&source, &dest, directory)?;
        }
        Ok(())
    }
}

/// The private history of an account that shares again: every conversation gets a second name in
/// the main home, then the account's own folders are set aside under one name. Nothing is deleted.
#[derive(Default)]
pub(crate) struct SetAside {
    moved: Vec<(PathBuf, PathBuf)>,
    folder: Option<PathBuf>,
}

impl SetAside {
    pub(crate) fn folder(&self) -> Option<&Path> {
        self.folder.as_deref()
    }

    pub(crate) fn apply(&mut self, main: &Path, home: &Path) -> Result<()> {
        let mut own = Vec::new();
        for (name, directory) in sharing::history_items() {
            match fs::symlink_metadata(home.join(name)) {
                Ok(meta) if meta.file_type().is_symlink() => (),
                Ok(meta) if meta.is_dir() == directory => own.push(name),
                Ok(_) => bail!(
                    "unexpected file type for account history at {}",
                    home.join(name).display()
                ),
                Err(e) if e.kind() == ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        if own.is_empty() {
            return Ok(());
        }
        // Everything is read before anything is written.
        let mut conversations = Vec::new();
        for name in own.iter().filter(|name| CONVERSATION_DIRS.contains(name)) {
            files_below(&home.join(name), &mut conversations)?;
        }
        for file in &conversations {
            bring(file, &main.join(file.strip_prefix(home)?))?;
        }
        for name in own.iter().filter(|name| HISTORY_FILES.contains(name)) {
            append_missing_lines(&home.join(name), &main.join(name))?;
        }
        let folder = unused_folder(home)?;
        crate::fsutil::private_dir(&folder)?;
        self.folder = Some(folder.clone());
        for name in own {
            let (from, to) = (home.join(name), folder.join(name));
            fs::rename(&from, &to)
                .with_context(|| format!("set aside account history {}", from.display()))?;
            self.moved.push((from, to));
        }
        Ok(())
    }

    /// Gives the account its folders back. The second names in the main home stay: they are the
    /// same conversations.
    pub(crate) fn undo(&mut self) -> Result<()> {
        for (from, to) in self.moved.drain(..).rev() {
            fs::rename(&to, &from)
                .with_context(|| format!("restore account history {}", from.display()))?;
        }
        if let Some(folder) = self.folder.take() {
            fs::remove_dir(folder)?;
        }
        Ok(())
    }
}

fn unused_folder(home: &Path) -> Result<PathBuf> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    (0..1000)
        .map(|n| home.join(format!("own-history-{}", now + n)))
        .find(|path| fs::symlink_metadata(path).is_err())
        .context("no unused name to set the account history aside")
}

fn files_below(folder: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            files_below(&entry.path(), files)?;
        } else if kind.is_file() {
            files.push(entry.path());
        } else {
            bail!(
                "{} is neither a file nor a folder; move it out of the account history first",
                entry.path().display()
            );
        }
    }
    Ok(())
}

/// Makes the conversation `own` readable at `shared`. Where both homes have the file, the longer
/// one wins when it only goes on from the other. Two that went different ways both stay: the main
/// home keeps its own, and the account's is in the folder set aside.
fn bring(own: &Path, shared: &Path) -> Result<()> {
    match fs::symlink_metadata(shared) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            create_private_parents(shared)?;
            second_name(own, shared)
        }
        Err(e) => Err(e.into()),
        Ok(_) => match goes_on_from(own, shared)? {
            Some(from) => append_rest(own, from, shared),
            None => Ok(()),
        },
    }
}

/// Adds what `own` has after byte `from`. The shared file is never replaced: a Codex of another
/// account may have it open.
fn append_rest(own: &Path, from: u64, shared: &Path) -> Result<()> {
    let mut rest = fs::File::open(own)?;
    rest.seek(SeekFrom::Start(from))?;
    let mut file = fs::OpenOptions::new().append(true).open(shared)?;
    std::io::copy(&mut rest, &mut file)
        .and_then(|_| file.sync_all())
        .with_context(|| format!("bring conversation to {}", shared.display()))
}

fn create_private_parents(path: &Path) -> Result<()> {
    let parent = path.parent().context("conversation has no folder")?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(parent)
        .with_context(|| format!("create {}", parent.display()))
}

/// A hard link, or a copy where the main home is on another disk.
fn second_name(source: &Path, dest: &Path) -> Result<()> {
    if fs::hard_link(source, dest).is_ok() {
        return Ok(());
    }
    let mut from = fs::File::open(source)?;
    let mut to = fs::OpenOptions::new();
    to.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut to, 0o600);
    let mut to = to.open(dest)?;
    let copied = std::io::copy(&mut from, &mut to).and_then(|_| to.sync_all());
    if copied.is_err() {
        let _ = fs::remove_file(dest);
    }
    copied.with_context(|| format!("copy conversation to {}", dest.display()))
}

/// Where `longer` goes on, when it holds everything in `shorter` and more after it.
fn goes_on_from(longer: &Path, shorter: &Path) -> Result<Option<u64>> {
    let (mut long, mut short) = (fs::File::open(longer)?, fs::File::open(shorter)?);
    let length = short.metadata()?.len();
    if long.metadata()?.len() <= length {
        return Ok(None);
    }
    let (mut a, mut b) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    let mut left = length;
    while left > 0 {
        let count = usize::try_from(left.min(a.len() as u64))?;
        long.read_exact(&mut a[..count])?;
        short.read_exact(&mut b[..count])?;
        if a[..count] != b[..count] {
            return Ok(None);
        }
        left -= count as u64;
    }
    Ok(Some(length))
}

fn append_missing_lines(own: &Path, shared: &Path) -> Result<()> {
    let before = crate::fsutil::optional_bytes(shared)?.unwrap_or_default();
    let mut seen: HashSet<&[u8]> = before.split(|b| *b == b'\n').collect();
    let text = fs::read(own)?;
    let mut added = Vec::new();
    for line in text.split(|b| *b == b'\n') {
        if !line.is_empty() && seen.insert(line) {
            added.extend_from_slice(line);
            added.push(b'\n');
        }
    }
    if added.is_empty() {
        return Ok(());
    }
    if before.last().is_some_and(|last| *last != b'\n') {
        added.insert(0, b'\n');
    }
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(shared)?;
    file.write_all(&added)?;
    file.sync_all()?;
    Ok(())
}

/// Every account's Codex reads a `sqlite_home` in the shared config, so an account kept apart
/// would still list its conversations in the shared database.
pub(crate) fn check_database_is_own(main: &Path) -> Result<()> {
    ensure!(
        sharing::sqlite_home(main)? == main,
        "the main config.toml sets sqlite_home, which every account uses; remove it before keeping an account's history apart"
    );
    Ok(())
}

const _: () = assert!(HISTORY_DIRS.len() == CONVERSATION_DIRS.len() + 1);
