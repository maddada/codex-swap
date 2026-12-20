use crate::{
    auth::Identity,
    cli::{Cli, StopCodex},
    fsutil,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs::File,
    path::{Path, PathBuf},
};

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Account {
    pub number: u32,
    pub alias: Option<String>,
    pub home: PathBuf,
    pub managed: bool,
    pub share_history: bool,
    pub identity: Option<Identity>,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
}

pub fn require_registered_identity(number: u32, identity: &Option<Identity>) -> Result<&Identity> {
    identity
        .as_ref()
        .filter(|identity| identity.has_owner())
        .with_context(|| format!("account {number} setup is incomplete; use xswap login {number} for new setup, or xswap add --login --email <owner> --slot <unused-slot> for an unresolved legacy owner"))
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Preferences {
    pub codex_bin: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Registry {
    pub schema_version: u32,
    pub main_home: PathBuf,
    pub next_number: u32,
    pub default: Option<u32>,
    pub accounts: Vec<Account>,
    #[serde(default)]
    pub original_account: Option<u32>,
    #[serde(default)]
    pub directory_mappings: BTreeMap<PathBuf, u32>,
    #[serde(default)]
    pub preferences: Preferences,
}

fn enabled_by_default() -> bool {
    true
}

pub struct RunSelection {
    pub account: Option<Account>,
    pub live: Option<Account>,
    pub home: PathBuf,
    pub source: &'static str,
    pub mapped_directory: Option<PathBuf>,
}

pub struct Store {
    pub root: PathBuf,
    pub data: Registry,
    // Released before exec; account leases use separate lock files.
    _lock: File,
    stop_codex: StopCodex,
    configured_codex: OsString,
}

impl Store {
    pub fn open(cli: &Cli) -> Result<Self> {
        Self::open_with_wait(cli, true)
    }

    pub(crate) fn open_with_wait(cli: &Cli, wait: bool) -> Result<Self> {
        let user_home = fsutil::user_home()?;
        let root = match &cli.data_dir {
            Some(root) => root.clone(),
            None => fsutil::default_data_dir(&user_home)?,
        };
        // Validate before canonicalizing so a planted store-root symlink is refused.
        fsutil::private_dir(&root)?;
        let root = root.canonicalize()?;
        let lock = fsutil::lock(&root.join("registry.lock"), true, wait)?;
        crate::maintenance::recover_interrupted_purge(&root)?;
        let saved = fsutil::optional_bytes(&root.join("accounts.json"))?;
        let mut data = if let Some(bytes) = saved {
            let registry: Registry =
                serde_json::from_slice(&bytes).context("invalid xswap registry")?;
            if registry.schema_version != 1 {
                bail!("unsupported xswap registry version");
            }
            registry
        } else {
            let home = cli
                .codex_home
                .clone()
                .or_else(|| std::env::var_os("CODEX_HOME").map(PathBuf::from))
                .unwrap_or_else(|| user_home.join(".codex"));
            Registry {
                schema_version: 1,
                main_home: fsutil::absolute(&home)?,
                next_number: 1,
                default: None,
                accounts: vec![],
                original_account: None,
                directory_mappings: BTreeMap::new(),
                preferences: Preferences::default(),
            }
        };
        if !data.main_home.is_absolute() || data.next_number == 0 {
            bail!("invalid xswap registry paths or numbering");
        }
        let mut seen = std::collections::HashSet::new();
        for account in &data.accounts {
            if account.number == 0 || !seen.insert(account.number) || !account.home.is_absolute() {
                bail!("invalid or duplicate account in xswap registry");
            }
        }
        // Home aliases must share destination comparisons and leases with their
        // physical home, including the strict guards for main-home replacement.
        data.main_home = fsutil::absolute(&data.main_home)?;
        for account in &mut data.accounts {
            account.home = fsutil::absolute(&account.home)?;
        }
        if let Some(home) = &cli.codex_home {
            if fsutil::absolute(home)? != data.main_home {
                bail!(
                    "this registry already uses a different main Codex home; use a separate --data-dir"
                );
            }
        }
        if data.original_account.is_some_and(|n| !seen.contains(&n)) {
            bail!("original account is missing from registry");
        }
        if data.default.is_some_and(|n| !seen.contains(&n)) {
            bail!("default account is missing from registry");
        }
        for (directory, number) in &data.directory_mappings {
            if !directory.is_absolute() || !seen.contains(number) {
                bail!("invalid directory mapping in xswap registry");
            }
        }
        if data
            .preferences
            .codex_bin
            .as_ref()
            .is_some_and(|bin| bin.trim().is_empty() || bin.contains('\0'))
        {
            bail!("invalid configured Codex executable");
        }
        for account in &mut data.accounts {
            if account.home != data.main_home {
                crate::auth::enrich_legacy_identity(&account.home, &mut account.identity);
            }
        }
        let configured_codex = cli
            .codex_bin
            .clone()
            .or_else(|| data.preferences.codex_bin.as_ref().map(OsString::from))
            .unwrap_or_else(|| OsString::from("codex"));
        Ok(Self {
            root,
            data,
            _lock: lock,
            stop_codex: cli.stop_policy(),
            configured_codex,
        })
    }

    pub fn save(&self) -> Result<()> {
        fsutil::atomic_json(&self.root.join("accounts.json"), &self.data)
    }

    pub fn resolve(&self, identifier: &str) -> Result<Account> {
        let matches: Vec<_> = self
            .data
            .accounts
            .iter()
            .filter(|a| {
                a.number.to_string() == identifier
                    || a.alias
                        .as_deref()
                        .is_some_and(|s| s.eq_ignore_ascii_case(identifier))
                    || a.identity
                        .as_ref()
                        .and_then(|i| i.email.as_deref())
                        .is_some_and(|s| s.eq_ignore_ascii_case(identifier))
            })
            .collect();
        match matches.as_slice() {
            [a] => Ok((*a).clone()),
            [] => bail!("unknown account; run xswap list"),
            _ => bail!("ambiguous account identifier; select its slot number from xswap list"),
        }
    }

    pub fn selected(&self, identifier: Option<&str>) -> Result<Option<Account>> {
        match identifier {
            Some("default") => Ok(self.main_account()),
            Some(s) => self.resolve(s).map(Some),
            None => {
                let account = match self.data.default {
                    Some(n) => Some(self.resolve(&n.to_string())?),
                    None => self.main_account(),
                };
                if let Some(account) = &account {
                    Self::require_enabled(account)?;
                }
                Ok(account)
            }
        }
    }

    /// CDXC:AgentProviders 2026-09-06 DECISION:
    /// The user requested directory-to-account mappings inherited by subfolders.
    /// Explicit launches win; otherwise the nearest canonical ancestor mapping wins before the saved global default.
    pub fn selected_for_run(&self, identifier: Option<&str>) -> Result<RunSelection> {
        self.selected_for_run_in(identifier, Path::new("."))
    }

    pub(crate) fn selected_for_run_in(
        &self,
        identifier: Option<&str>,
        directory: &Path,
    ) -> Result<RunSelection> {
        let mapping = if identifier.is_none() {
            directory
                .canonicalize()
                .context("resolve Codex working directory for account selection")?
                .ancestors()
                .find_map(|p| self.data.directory_mappings.get_key_value(p))
        } else {
            None
        };
        let (account, source) = if let Some((_, number)) = mapping {
            let account = self.resolve(&number.to_string())?;
            Self::require_enabled(&account)?;
            (Some(account), "directoryMapping")
        } else {
            let account = self.selected(identifier)?;
            let source = if identifier.is_some() {
                "explicit"
            } else if self.data.default.is_some() {
                "launchDefault"
            } else if account.is_some() {
                "originalAccount"
            } else {
                "mainHome"
            };
            (account, source)
        };
        let live = self.observe_live_account();
        let home = account.as_ref().map_or_else(
            || self.data.main_home.clone(),
            |a| self.effective_account(a, live.as_ref()).home,
        );
        Ok(RunSelection {
            account,
            live,
            home,
            source,
            mapped_directory: mapping.map(|(path, _)| path.clone()),
        })
    }

    pub fn codex_bin(&self, cli: &Cli) -> OsString {
        cli.codex_bin
            .clone()
            .or_else(|| self.data.preferences.codex_bin.as_ref().map(OsString::from))
            .unwrap_or_else(|| OsString::from("codex"))
    }

    pub fn require_enabled(account: &Account) -> Result<()> {
        if !account.enabled {
            bail!(
                "account {} is disabled; enable it or select an account explicitly",
                account.number
            );
        }
        Ok(())
    }

    pub fn main_account(&self) -> Option<Account> {
        self.data
            .accounts
            .iter()
            .find(|a| {
                self.data.original_account == Some(a.number)
                    || (self.data.original_account.is_none() && a.home == self.data.main_home)
            })
            .cloned()
    }

    pub fn live_account(&self) -> Result<Option<Account>> {
        let Some(identity) = crate::auth::identity(&self.data.main_home)? else {
            return Ok(None);
        };
        self.account_for_identity(&identity)
    }

    pub fn account_for_identity(&self, identity: &Identity) -> Result<Option<Account>> {
        Self::account_for_identity_in(&self.data.accounts, identity)
    }

    pub fn account_for_identity_in(
        accounts: &[Account],
        identity: &Identity,
    ) -> Result<Option<Account>> {
        let matches: Vec<_> = accounts
            .iter()
            .filter(|a| {
                a.identity
                    .as_ref()
                    .is_some_and(|saved| saved.same_owner(identity))
            })
            .collect();
        match matches.as_slice() {
            [account] => Ok(Some((*account).clone())),
            [] => Ok(None),
            _ => bail!(
                "ambiguous saved account identity; resolve conflicting registrations explicitly before retrying (xswap remove retains their credential homes)"
            ),
        }
    }

    /// Observing an unrelated main login must not prevent using a saved home.
    /// Global credential replacement continues to use strict `live_account()`.
    pub fn observe_live_account(&self) -> Option<Account> {
        match self.live_account() {
            Ok(account) => account,
            Err(_) => {
                eprintln!(
                    "xswap: the main Codex login could not be resolved to a saved account; saved accounts use their own homes. Check the main login with xswap status."
                );
                None
            }
        }
    }

    /// CDXC:AgentProviders 2026-12-12 WHY:
    /// An account whose owner is also the main login runs in the main home, so one login is never refreshed from two copies. Adding that owner again (`xswap add --login`) saves a new login in the account's own home and leaves the main home's older copy, which the owner's new sign-in can leave spent: every run then started Codex on the spent copy and each turn failed with "refresh token was already used" while the account's own home held a working login, and signing in again from the account did not help. The copy refreshed last is the live one, so the account's own home wins when it holds a newer login of the same owner.
    pub fn effective_account(&self, account: &Account, live: Option<&Account>) -> Account {
        let mut effective = account.clone();
        if live.is_some_and(|live| live.number == account.number)
            && !self.own_home_is_newer(account)
        {
            effective.home = self.data.main_home.clone();
            effective.managed = false;
            effective.share_history = true;
        }
        effective
    }

    pub(crate) fn own_home_is_newer(&self, account: &Account) -> bool {
        if account.home == self.data.main_home {
            return false;
        }
        let Some((own, own_identity)) = crate::auth::refreshed_login(&account.home) else {
            return false;
        };
        let Some((main, main_identity)) = crate::auth::refreshed_login(&self.data.main_home) else {
            return false;
        };
        own > main && own_identity.same_owner(&main_identity)
    }

    pub fn validate_alias(&self, alias: &Option<String>) -> Result<()> {
        self.validate_alias_except(alias, None)
    }

    pub fn validate_alias_except(&self, alias: &Option<String>, except: Option<u32>) -> Result<()> {
        if let Some(alias) = alias {
            if alias.is_empty()
                || alias.len() > 64
                || alias.starts_with('-')
                || alias.eq_ignore_ascii_case("default")
                || alias.parse::<u32>().is_ok()
                || !alias
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
            {
                bail!(
                    "alias must be 1-64 letters, digits, dots, hyphens or underscores, cannot start with a hyphen, and cannot be a number or 'default'"
                );
            }
            if self.data.accounts.iter().any(|a| {
                Some(a.number) != except
                    && a.alias
                        .as_deref()
                        .is_some_and(|s| s.eq_ignore_ascii_case(alias))
            }) {
                bail!("alias is already in use");
            }
        }
        Ok(())
    }

    pub(crate) fn refuse_lease_stops(&mut self) {
        self.stop_codex = StopCodex::Never;
    }

    pub(crate) fn lease_path(&self, home: &Path) -> Result<PathBuf> {
        let dir = self.root.join("locks");
        fsutil::private_dir(&dir)?;
        let hash = format!("{:x}", Sha256::digest(home.as_os_str().as_encoded_bytes()));
        Ok(dir.join(format!("{hash}.lock")))
    }

    /// Usage is observational: report a busy home immediately without stopping its owner.
    pub fn usage_lease(&self, home: &Path) -> Result<File> {
        fsutil::lock(&self.lease_path(home)?, false, false)
    }

    pub fn lease(&self, home: &Path, exclusive: bool) -> Result<File> {
        let path = self.lease_path(home)?;
        let error = match fsutil::lock(&path, exclusive, false) {
            Ok(file) => return Ok(file),
            Err(error) if fsutil::contended(&error) => error,
            Err(error) => return Err(error),
        };
        let blocking_pids = || {
            let holders = crate::platform::lease_holders(&path);
            #[cfg(target_os = "linux")]
            let holders: Vec<_> = holders
                .into_iter()
                .map(|pid| {
                    crate::restart::supervised_child(&self.root, pid)
                        .ok()
                        .flatten()
                        .unwrap_or(pid)
                })
                .collect();
            holders
        };
        let holders = blocking_pids();
        if holders.is_empty() {
            return Err(error);
        }
        let verified = |holders: &[u32]| -> Result<bool> {
            let codex = crate::platform::codex_pids(&self.configured_codex)?;
            Ok(holders.iter().all(|pid| codex.contains(pid)))
        };
        // A descriptor can also belong to an xswap query or another process.
        // A request to stop Codex does not authorize stopping those holders.
        if !verified(&holders)? {
            return Err(error);
        }
        crate::platform::clear_codex_blockers(
            &holders,
            self.stop_codex,
            "is using an account this command changes",
            || {
                let current = blocking_pids();
                if !current.is_empty() && !verified(&current)? {
                    bail!("account lease is busy; wait for its current operation to finish");
                }
                Ok(current)
            },
        )?;
        fsutil::lock(&path, exclusive, true)
    }

    pub fn ensure_unique_identity(&self, identity: &Identity, except: u32) -> Result<()> {
        if self.data.accounts.iter().any(|a| {
            a.number != except
                && a.identity
                    .as_ref()
                    .is_some_and(|saved| saved.same_owner(identity))
        }) {
            bail!(
                "this account is already registered; use its existing slot so refreshed credentials have one home"
            );
        }
        Ok(())
    }

    pub fn replace(&mut self, account: Account) -> Result<()> {
        let entry = self
            .data
            .accounts
            .iter_mut()
            .find(|a| a.number == account.number)
            .context("account was removed")?;
        *entry = account;
        self.save()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Action, Output};

    #[test]
    fn alias_validation_preserves_selectable_names_and_uniqueness() {
        let directory = tempfile::tempdir().unwrap();
        let cli = Cli {
            data_dir: Some(directory.path().join("data")),
            codex_home: Some(directory.path().join("main")),
            codex_bin: None,
            stop_codex: false,
            command: Action::List(Output { json: false }),
        };
        let mut store = Store::open(&cli).unwrap();
        assert!(store.validate_alias(&None).is_ok());
        for alias in ["work-team", "_work", "work.team", "WORK", &"a".repeat(64)] {
            assert!(store.validate_alias(&Some(alias.into())).is_ok(), "{alias}");
        }
        for alias in [
            "-work",
            "--work",
            "-",
            "",
            "default",
            "DEFAULT",
            "123",
            "work team",
            "wörk",
            &"a".repeat(65),
        ] {
            assert!(
                store.validate_alias(&Some(alias.into())).is_err(),
                "{alias}"
            );
        }
        store.data.accounts.push(Account {
            number: 1,
            alias: Some("work-team".into()),
            home: directory.path().join("account-1"),
            managed: true,
            share_history: false,
            identity: None,
            enabled: true,
        });
        assert!(store.validate_alias(&Some("WORK-TEAM".into())).is_err());
    }
}
