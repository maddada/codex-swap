//! Disk format for Linux restart recovery lists, including receipts from earlier releases.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SavedSession {
    pub uuid: String,
    pub cwd: PathBuf,
    pub old_pid: u32,
    pub terminal: PathBuf,
    #[serde(default)]
    pub source_slot: Option<u32>,
    #[serde(default)]
    pub progress: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Recovery {
    pub target_slot: u32,
    pub main_home: PathBuf,
    pub sessions: Vec<SavedSession>,
    pub attach: String,
    #[serde(default)]
    pub independent: bool,
    #[serde(default)]
    pub global_committed: bool,
}

pub(crate) fn valid_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == b'-',
            _ => c.is_ascii_digit() || (b'a'..=b'f').contains(&c),
        })
}

impl Recovery {
    pub fn recognizes(bytes: &[u8]) -> bool {
        let Ok(receipt) = serde_json::from_slice::<Self>(bytes) else {
            return false;
        };
        // Receipts are written on Linux but can be encountered in a copied data
        // directory elsewhere. Check their original absolute POSIX paths.
        let linux_path = |path: &Path| path.to_str().is_some_and(|s| s.starts_with('/'));
        receipt.target_slot > 0
            && linux_path(&receipt.main_home)
            && !receipt.attach.is_empty()
            && !receipt.sessions.is_empty()
            && receipt.sessions.iter().all(|s| {
                s.old_pid > 0
                    && valid_uuid(&s.uuid)
                    && linux_path(&s.cwd)
                    && linux_path(&s.terminal)
            })
    }
}
