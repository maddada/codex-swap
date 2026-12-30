use crate::{
    auth,
    cli::Cli,
    fsutil, launch, sharing,
    store::{Account, Store},
};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::path::{Path, PathBuf};

#[cfg(test)]
mod tests;

struct Transaction {
    previous: Vec<(PathBuf, Option<Vec<u8>>)>,
    directories: Vec<tempfile::TempDir>,
    history: sharing::HistoryLinks,
    reset_locks: Vec<crate::reset::OwnerLock>,
}

impl Transaction {
    fn new() -> Self {
        Self {
            previous: Vec::new(),
            directories: Vec::new(),
            history: sharing::HistoryLinks::default(),
            reset_locks: Vec::new(),
        }
    }

    fn write(&mut self, path: &Path, value: &impl serde::Serialize) -> Result<()> {
        if !self.previous.iter().any(|(saved, _)| saved == path) {
            let old = fsutil::optional_bytes(path)?;
            self.previous.push((path.to_owned(), old));
        }
        fsutil::atomic_json(path, value)
    }

    /// Retain a verified registration's settings when xswap updates its home
    /// or refreshes its owner labels. Both files share this transaction.
    fn replace_account(
        &mut self,
        store: &mut Store,
        old_number: u32,
        account: Account,
    ) -> Result<()> {
        let index = store
            .data
            .accounts
            .iter()
            .position(|a| a.number == old_number)
            .context("account was removed")?;
        if let Some(migration) =
            crate::reset::migrated_journal(store, &store.data.accounts[index], &account)?
        {
            self.reset_locks.extend(migration.locks);
            if let Some((path, record)) = migration.copy {
                self.write(&path, &record)?;
            }
        }
        if let Some((path, policies)) =
            crate::reset::migrated_policies(store, &store.data.accounts[index], &account)?
        {
            self.write(&path, &policies)?;
        }
        store.data.accounts[index] = account;
        Ok(())
    }

    fn restore(path: &Path, previous: Option<Vec<u8>>) -> Result<()> {
        match previous {
            Some(bytes) => fsutil::atomic_bytes(path, &bytes),
            None => {
                #[cfg(test)]
                fsutil::test_faults::check(path, fsutil::test_faults::Point::RollbackRemove)?;
                match std::fs::remove_file(path) {
                    Ok(()) => {
                        #[cfg(unix)]
                        {
                            // Make removal durable before staged homes can be deleted.
                            #[cfg(test)]
                            fsutil::test_faults::check(
                                path,
                                fsutil::test_faults::Point::RollbackSync,
                            )?;
                            let parent = path
                                .parent()
                                .filter(|p| !p.as_os_str().is_empty())
                                .unwrap_or(Path::new("."));
                            std::fs::File::open(parent)?.sync_all()?;
                        }
                        Ok(())
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(error) => Err(error.into()),
                }
            }
        }
    }

    fn finish(mut self, result: Result<()>) -> Result<()> {
        match result {
            Ok(()) => {
                for directory in self.directories {
                    let _ = directory.keep();
                }
                Ok(())
            }
            Err(error) => {
                let mut failures = Vec::new();
                for (path, previous) in self.previous.drain(..).rev() {
                    if self
                        .directories
                        .iter()
                        .any(|directory| path.starts_with(directory.path()))
                    {
                        // TempDir removes these only after every existing file was restored.
                        continue;
                    }
                    if let Err(restore) = Self::restore(&path, previous) {
                        failures.push(format!("{}: {restore:#}", path.display()));
                    }
                }
                if let Err(e) = self.history.rollback() {
                    failures.push(format!("{e:#}"));
                }
                if failures.is_empty() {
                    Err(error)
                } else {
                    // A failed registry restore may still refer to newly created homes.
                    // Retain them for recovery rather than deleting their credentials.
                    let homes: Vec<_> = self
                        .directories
                        .into_iter()
                        .map(|directory| directory.keep().display().to_string())
                        .collect();
                    Err(error.context(format!(
                        "account rollback also failed; retained new account homes for recovery: [{}]; restore errors: {}",
                        homes.join(", "),
                        failures.join("; ")
                    )))
                }
            }
        }
    }
}

/// Persist the account's explicit opt-in together with its saved-home links. An account
/// with history of its own is refused, so a command that always passes `--share-history` never makes
/// it visible to the others. `merge` (`--merge-history`) brings it along; an adopted home is the
/// user's to merge.
pub(crate) fn enable_history(store: &mut Store, number: u32, merge: bool) -> Result<()> {
    let mut transaction = Transaction::new();
    let mut set_aside = crate::own_history::SetAside::default();
    let result = (|| {
        let account = store
            .data
            .accounts
            .iter_mut()
            .find(|a| a.number == number)
            .context("account was removed")?;
        if merge {
            anyhow::ensure!(
                account.managed,
                "--merge-history works for accounts xswap keeps itself; merge the history of {} by hand",
                account.home.display()
            );
            set_aside.apply(&store.data.main_home, &account.home)?;
        }
        transaction
            .history
            .apply(&store.data.main_home, &account.home)?;
        account.share_history = true;
        transaction.write(&store.root.join("accounts.json"), &store.data)
    })();
    let failed = result.is_err();
    let result = transaction.finish(result);
    if failed {
        // The links are gone again by now, so the names are free.
        if let Err(e) = set_aside.undo() {
            return result.context(format!("account history is in a set-aside folder: {e:#}"));
        }
    } else if let Some(folder) = set_aside.folder() {
        eprintln!(
            "xswap: this account's conversations are in the shared history again. Its own folders are kept in {}.",
            folder.display()
        );
    }
    result
}

/// CDXC:AgentProviders 2026-12-30 DECISION:
/// GitHub maddada/codex-swap#34, promised by the user: `--no-share-history` takes out only the links xswap made, remembers the choice, and refuses while Codex runs on that account (the caller holds its exclusive lease). Conversations from before stay in the main home.
/// The links go first: stopped halfway, the account still counts as shared and the next run makes them again.
pub(crate) fn disable_history(store: &mut Store, number: u32) -> Result<()> {
    crate::own_history::check_database_is_own(&store.data.main_home)?;
    let mut links = crate::own_history::RemovedLinks::default();
    let mut transaction = Transaction::new();
    let result = (|| {
        let account = store
            .data
            .accounts
            .iter_mut()
            .find(|a| a.number == number)
            .context("account was removed")?;
        links.take_out(&store.data.main_home, &account.home)?;
        account.share_history = false;
        transaction.write(&store.root.join("accounts.json"), &store.data)
    })();
    let failed = result.is_err();
    let result = transaction.finish(result);
    if failed {
        if let Err(e) = links.put_back() {
            return result.context(format!("shared links could not be put back: {e:#}"));
        }
    }
    result
}

/// Keep staged credentials owned until the registry commit or its rollback is resolved.
pub(crate) fn commit_new_accounts(
    store: &Store,
    directories: Vec<tempfile::TempDir>,
) -> Result<()> {
    let mut transaction = Transaction::new();
    transaction.directories = directories;
    let result = transaction.write(&store.root.join("accounts.json"), &store.data);
    transaction.finish(result)
}

fn profile(
    store: &Store,
    transaction: &mut Transaction,
    number: u32,
    shared: bool,
) -> Result<PathBuf> {
    launch::prepare_main(&store.data.main_home)?;
    let profiles = store.root.join("accounts");
    fsutil::private_dir(&profiles)?;
    let directory = fsutil::private_tempdir(&profiles, &format!("{number}-"))?;
    sharing::config(&store.data.main_home, directory.path())?;
    if shared {
        sharing::history(&store.data.main_home, directory.path())?;
    }
    let path = directory.path().to_owned();
    transaction.directories.push(directory);
    Ok(path)
}

pub(crate) struct LoginDestination {
    pub account: Account,
    pub effective_home: PathBuf,
    /// Running launches may share this account, so their token refreshes can change its credentials during login.
    pub concurrent: bool,
    pub previous: Vec<(PathBuf, Option<Vec<u8>>)>,
}

pub(crate) fn commit_login(
    cli: &Cli,
    destination: &LoginDestination,
    document: &Value,
    identity: auth::Identity,
) -> Result<()> {
    let mut store = Store::open(cli)?;
    // Slots may be moved or swapped while the browser login is open; the home names the account.
    let mut account = store
        .data
        .accounts
        .iter()
        .find(|a| a.home == destination.account.home)
        .cloned()
        .with_context(|| {
            format!(
                "account selection changed during login; retry xswap login {}",
                destination.account.number
            )
        })?;
    if account.identity != destination.account.identity
        || store
            .effective_account(&account, store.observe_live_account().as_ref())
            .home
            != destination.effective_home
    {
        bail!(
            "account selection changed during login; retry xswap login {}",
            account.number
        );
    }
    if account
        .identity
        .as_ref()
        .is_some_and(|expected| !expected.same_owner(&identity))
    {
        bail!(
            "Codex signed into a different account or its saved owner is unresolved; saved credentials were unchanged. Retry xswap login {} for a known owner. An unresolved legacy owner needs xswap add --login --email <owner> --slot <unused-slot>",
            account.number
        );
    }
    store.ensure_unique_identity(&identity, account.number)?;
    if !destination.concurrent {
        crate::platform::ensure_codex_stopped(&store.codex_bin(cli), cli.stop_policy())?;
    }
    for (path, previous) in &destination.previous {
        if fsutil::optional_bytes(path)? != *previous
            && !(destination.concurrent && refreshed_by_owner(path, &identity)?)
        {
            bail!(
                "account credentials changed during login; saved credentials were unchanged. Retry xswap login {}",
                account.number
            );
        }
    }
    let mut transaction = Transaction::new();
    let result = (|| {
        for (path, _) in &destination.previous {
            transaction.write(path, document)?;
        }
        account.identity = Some(identity);
        transaction.replace_account(&mut store, account.number, account)?;
        transaction.write(&store.root.join("accounts.json"), &store.data)
    })();
    transaction.finish(result)
}

/// A running launch of the same owner may refresh its tokens while the login is open; any other change is still a conflict.
fn refreshed_by_owner(path: &Path, identity: &auth::Identity) -> Result<bool> {
    let home = path.parent().context("credential path has no parent")?;
    Ok(auth::identity(home)
        .ok()
        .flatten()
        .is_some_and(|current| identity.same_owner(&current)))
}

struct OriginalProjection {
    account: Account,
    credentials: Option<Value>,
    needs_login: bool,
}

fn project_original(store: &Store) -> Result<Option<OriginalProjection>> {
    let Some(legacy) = store
        .data
        .accounts
        .iter()
        .find(|a| a.home == store.data.main_home)
        .cloned()
    else {
        return Ok(None);
    };
    let mut projection = OriginalProjection {
        account: legacy,
        credentials: None,
        needs_login: false,
    };
    if let Some((document, live)) = auth::optional_credentials(&store.data.main_home)? {
        if projection
            .account
            .identity
            .as_ref()
            .is_some_and(|saved| saved.same_owner(&live))
        {
            projection.account.identity = Some(live);
            projection.credentials = Some(document);
        } else {
            projection.needs_login = true;
        }
    }
    Ok(Some(projection))
}

/// CDXC:AgentProviders 2026-09-06 WHY:
/// Older registries registered the mutable original home in place, so its login must be preserved before global activation replaces that file.
/// A legacy identity already overwritten outside xswap cannot be recovered; retain its slot as requiring login instead of assigning another account's credentials.
fn migrate_original(store: &mut Store, transaction: &mut Transaction) -> Result<()> {
    let Some(mut original) = project_original(store)? else {
        return Ok(());
    };
    let home = profile(store, transaction, original.account.number, true)?;
    let verified = original.credentials.is_some();
    if let Some(document) = original.credentials {
        transaction.write(&home.join("auth.json"), &document)?;
    }
    if original.needs_login {
        eprintln!(
            "Original slot {} needs sign-in again: its saved owner could not be matched to the current login. Use xswap login for a known owner; an unknown legacy owner needs xswap add --login --email <owner> --slot <unused-slot>.",
            original.account.number
        );
    }
    original.account.home = home;
    original.account.managed = true;
    original.account.share_history = true;
    let number = original.account.number;
    if verified {
        transaction.replace_account(store, number, original.account)?;
    } else {
        *store
            .data
            .accounts
            .iter_mut()
            .find(|a| a.number == number)
            .unwrap() = original.account;
    }
    store.data.original_account.get_or_insert(number);
    Ok(())
}

fn remap(store: &mut Store, from: u32, to: u32) {
    for number in [&mut store.data.default, &mut store.data.original_account]
        .into_iter()
        .flatten()
    {
        if *number == from {
            *number = to;
        }
    }
    for number in store.data.directory_mappings.values_mut() {
        if *number == from {
            *number = to;
        }
    }
}

fn capture(
    store: &mut Store,
    transaction: &mut Transaction,
    source: &Path,
    alias: Option<String>,
    slot: Option<u32>,
    shared: bool,
) -> Result<Account> {
    let (document, identity) = auth::credentials(source)?;
    let existing = store.account_for_identity(&identity)?;
    let number = slot
        .or_else(|| existing.as_ref().map(|a| a.number))
        .unwrap_or(store.data.next_number);
    if number == 0 || number == u32::MAX {
        bail!("slot must be positive and less than {}", u32::MAX);
    }
    if store
        .data
        .accounts
        .iter()
        .any(|a| a.number == number && existing.as_ref().is_none_or(|old| old.number != a.number))
    {
        bail!(
            "slot {number} belongs to another account; use an empty slot or move accounts explicitly"
        );
    }
    let account = if let Some(mut account) = existing {
        if let Some(alias) = alias {
            store.validate_alias_except(&Some(alias.clone()), Some(account.number))?;
            account.alias = Some(alias);
        }
        if !account.managed {
            account.home = profile(store, transaction, number, account.share_history)?;
            account.managed = true;
        }
        if account.home != source {
            transaction.write(&account.home.join("auth.json"), &document)?;
        }
        let old_number = account.number;
        account.number = number;
        account.identity = Some(identity);
        if shared && !account.share_history {
            transaction
                .history
                .apply(&store.data.main_home, &account.home)?;
            account.share_history = true;
        }
        transaction.replace_account(store, old_number, account.clone())?;
        remap(store, old_number, number);
        account
    } else {
        store.validate_alias(&alias)?;
        let shared = shared || source == store.data.main_home;
        let home = profile(store, transaction, number, shared)?;
        transaction.write(&home.join("auth.json"), &document)?;
        let account = Account {
            number,
            alias,
            home,
            managed: true,
            share_history: shared,
            identity: Some(identity),
            enabled: true,
        };
        store.data.accounts.push(account.clone());
        account
    };
    store.data.next_number = store.data.next_number.max(number + 1);
    if source == store.data.main_home && store.data.original_account.is_none() {
        store.data.original_account = Some(number);
    }
    Ok(account)
}

fn validate_snapshot_alias(store: &Store, source: &Path, alias: &Option<String>) -> Result<()> {
    let identity = auth::require(source)?;
    let mut accounts = store.data.accounts.clone();
    if let Some(original) = project_original(store)? {
        let number = original.account.number;
        *accounts.iter_mut().find(|a| a.number == number).unwrap() = original.account;
    }
    let existing = Store::account_for_identity_in(&accounts, &identity)?.map(|a| a.number);
    store.validate_alias_except(alias, existing)
}

/// CDXC:AgentProviders 2026-09-06 DECISION:
/// The user requested claude-swap registration and global switching: add snapshots the current login, and switch activates credentials for bare Codex launches.
/// Re-registering the same identity refreshes its existing slot and preserves its alias unless an alias is supplied.
pub fn snapshot(
    cli: &Cli,
    source: Option<&Path>,
    alias: Option<String>,
    slot: Option<u32>,
    shared: bool,
) -> Result<u32> {
    let mut store = Store::open(cli)?;
    let source = fsutil::absolute(source.unwrap_or(&store.data.main_home))?;
    launch::validate_file_store(&source)?;
    validate_snapshot_alias(&store, &source, &alias)?;
    crate::platform::ensure_codex_stopped(&store.codex_bin(cli), cli.stop_policy())?;
    let mut homes: std::collections::BTreeSet<_> =
        store.data.accounts.iter().map(|a| a.home.clone()).collect();
    homes.insert(store.data.main_home.clone());
    homes.insert(source.clone());
    let _leases: Vec<_> = homes
        .iter()
        .map(|home| store.lease(home, true))
        .collect::<Result<_>>()?;
    let source_before = fsutil::optional_bytes(&source.join("auth.json"))?;
    let main_before = fsutil::optional_bytes(&store.data.main_home.join("auth.json"))?;
    let mut transaction = Transaction::new();
    let mut number = 0;
    let result = (|| {
        migrate_original(&mut store, &mut transaction)?;
        number = capture(&mut store, &mut transaction, &source, alias, slot, shared)?.number;
        if source == store.data.main_home {
            store.data.default = Some(number);
        }
        crate::platform::ensure_codex_stopped(&store.codex_bin(cli), cli.stop_policy())?;
        if fsutil::optional_bytes(&source.join("auth.json"))? != source_before
            || fsutil::optional_bytes(&store.data.main_home.join("auth.json"))? != main_before
        {
            bail!("Codex credentials changed while saving the account; stop Codex and retry");
        }
        store.data.accounts.sort_by_key(|a| a.number);
        transaction.write(&store.root.join("accounts.json"), &store.data)
    })();
    transaction.finish(result)?;
    Ok(number)
}

pub fn select_global(cli: &Cli, identifier: Option<&str>) -> Result<()> {
    if let Some(message) = select_global_in_store(cli, Store::open(cli)?, identifier, None)? {
        eprintln!("{message}");
    }
    Ok(())
}

/// A launch default selects a home for the next client. Existing clients can
/// continue refreshing their own credentials while the registry is updated.
pub(crate) fn set_launch_default(store: &mut Store, selected: &Account) -> Result<String> {
    Store::require_enabled(selected)?;
    let effective = store.effective_account(selected, store.observe_live_account().as_ref());
    auth::verify(&effective.home, &selected.identity)?;
    store.data.default = Some(selected.number);
    store.save()?;
    Ok(format!(
        "New launches default to slot {}. Main login and running sessions unchanged.",
        selected.number
    ))
}

#[cfg(target_os = "linux")]
fn choose_after_blocked(
    cli: &Cli,
    store: Store,
    selected: &Account,
    prompt: crate::dashboard::RestartPrompt,
    blocked: &crate::restart::BlockedSessions,
) -> Result<String> {
    let root = store.root.clone();
    let main = store.data.main_home.clone();
    let previous_default = store.data.default;
    drop(store);
    let details = blocked.0.join("\n");
    if !crate::dashboard::show_blocked(prompt, &blocked.0, selected)? {
        return Ok(format!(
            "Switch cancelled. All sessions are still running.\n{details}"
        ));
    }
    let mut store = Store::open(cli)?;
    anyhow::ensure!(
        store.root == root
            && store.data.main_home == main
            && store.data.default == previous_default
            && store.resolve(&selected.number.to_string())? == *selected,
        "account selection changed; select the account and confirm again"
    );
    let message = set_launch_default(&mut store, selected)?;
    Ok(format!("{message}\nManual attention:\n{details}"))
}

pub fn select_global_in_store(
    cli: &Cli,
    mut store: Store,
    identifier: Option<&str>,
    prompt: Option<crate::dashboard::RestartPrompt>,
) -> Result<Option<String>> {
    let restart_requested = matches!(
        cli.command,
        crate::cli::Action::Switch {
            restart_sessions: true,
            ..
        }
    );
    if restart_requested && !cfg!(target_os = "linux") {
        bail!("automatic restart requires Linux");
    }
    launch::validate_file_store(&store.data.main_home)?;
    let live = store.live_account()?;
    let selected = match identifier {
        Some("default") => store
            .main_account()
            .context("no original account snapshot; save the current login with xswap add first")?,
        Some(value) => store.resolve(value)?,
        _ => {
            let mut eligible: Vec<_> = store
                .data
                .accounts
                .iter()
                .filter(|a| a.enabled && a.identity.is_some())
                .filter(|a| {
                    auth::verify(&a.home, &a.identity).is_ok()
                        || live
                            .as_ref()
                            .is_some_and(|active| active.number == a.number)
                })
                .cloned()
                .collect();
            eligible.sort_by_key(|a| a.number);
            let current = live.as_ref().map(|a| a.number);
            eligible
                .iter()
                .find(|a| match current {
                    Some(number) => a.number > number,
                    None => store.data.default == Some(a.number),
                })
                .or_else(|| eligible.first())
                .cloned()
                .context("no enabled, logged-in accounts to switch to")?
        }
    };
    let default = if identifier == Some("default") {
        None
    } else {
        Some(selected.number)
    };
    let same_login = live
        .as_ref()
        .is_some_and(|account| account.number == selected.number);
    // A different saved home can have live sessions even when the main login
    // already matches the destination. An explicit handoff must inspect them.
    let keep_main = same_login && !store.own_home_is_newer(&selected);
    if keep_main && !restart_requested && prompt.is_none() {
        store.data.default = default;
        store.save()?;
        return Ok(None);
    }
    if selected.identity.is_none() {
        bail!(
            "account setup is incomplete; run xswap login {}",
            selected.number
        );
    }
    // Every global-switch entry point uses the same process policy. Validate the
    // destination before any prompt/lease can stop Codex, and again at commit.
    if !same_login {
        auth::verify(&selected.home, &selected.identity)?;
    }
    // A scope selection in the dashboard never authorizes a close-only action.
    let stop = if prompt.is_some() {
        crate::cli::StopCodex::Never
    } else {
        cli.stop_policy()
    };
    #[cfg(target_os = "linux")]
    let offered_only = prompt.is_none() && !restart_requested;
    #[cfg(target_os = "linux")]
    let stop = if prompt.is_some() || restart_requested || crate::restart::should_offer(cli) {
        match crate::restart::Plan::inspect(cli, &store) {
            Ok(Some(plan)) => return plan.switch(cli, store, selected, default, prompt).map(Some),
            Err(error) => {
                if let (Some(prompt), Some(blocked)) = (
                    prompt,
                    error.downcast_ref::<crate::restart::BlockedSessions>(),
                ) {
                    return choose_after_blocked(cli, store, &selected, prompt, blocked).map(Some);
                }
                // A plain interactive switch only offers a restart. When some sessions cannot be
                // resumed it keeps the ordinary "End these Codex processes and continue? [y/N]".
                if !(offered_only
                    && error
                        .downcast_ref::<crate::restart::BlockedSessions>()
                        .is_some())
                {
                    return Err(error);
                }
                stop
            }
            // The verified set was empty. Never stop a newly arrived process.
            Ok(None) => crate::cli::StopCodex::Never,
        }
    } else {
        stop
    };
    if keep_main {
        store.data.default = default;
        store.save()?;
    } else {
        if stop == crate::cli::StopCodex::Never {
            store.refuse_lease_stops();
        }
        install_global(cli, store, &selected, default, stop)?;
    }
    Ok(None)
}

pub(crate) fn install_global(
    cli: &Cli,
    mut store: Store,
    selected: &Account,
    default: Option<u32>,
    stop: crate::cli::StopCodex,
) -> Result<()> {
    crate::platform::ensure_codex_stopped(&store.codex_bin(cli), stop)?;
    let mut homes: std::collections::BTreeSet<_> =
        store.data.accounts.iter().map(|a| a.home.clone()).collect();
    homes.insert(store.data.main_home.clone());
    let _leases: Vec<_> = homes
        .iter()
        .map(|home| store.lease(home, true))
        .collect::<Result<_>>()?;
    let original_live = fsutil::optional_bytes(&store.data.main_home.join("auth.json"))?;
    let mut transaction = Transaction::new();
    let result = (|| {
        migrate_original(&mut store, &mut transaction)?;
        // Re-evaluate freshness under the exclusive leases. Capturing a stale
        // main login would overwrite a newer rotation in the saved home.
        if auth::identity(&store.data.main_home)?.is_some()
            && !store
                .live_account()?
                .as_ref()
                .is_some_and(|a| store.own_home_is_newer(a))
        {
            let main = store.data.main_home.clone();
            capture(&mut store, &mut transaction, &main, None, None, false)?;
        }
        let mut selected = store.resolve(&selected.number.to_string())?;
        let (document, identity) = auth::verified_credentials(&selected.home, &selected.identity)?;
        crate::platform::ensure_codex_stopped(&store.codex_bin(cli), stop)?;
        if fsutil::optional_bytes(&store.data.main_home.join("auth.json"))? != original_live {
            bail!("the current Codex login changed during switching; stop Codex and retry");
        }
        transaction.write(&store.data.main_home.join("auth.json"), &document)?;
        selected.identity = Some(identity);
        transaction.replace_account(&mut store, selected.number, selected)?;
        store.data.default = default;
        store.data.accounts.sort_by_key(|a| a.number);
        transaction.write(&store.root.join("accounts.json"), &store.data)
    })();
    transaction.finish(result)
}

#[cfg(test)]
#[path = "identity_tests.rs"]
mod identity_tests;

#[cfg(test)]
mod alias_tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::json;

    fn shared_workspace_login(uid: &str) -> Value {
        let payload = URL_SAFE_NO_PAD.encode(format!(
            r#"{{"email":"shared@example.invalid","https://api.openai.com/auth":{{"chatgpt_user_id":"{uid}"}}}}"#,
        ));
        json!({"auth_mode": "chatgpt", "tokens": {
            "account_id": "synthetic-shared-workspace", "access_token": "synthetic-access",
            "refresh_token": "synthetic-refresh", "id_token": format!("e30.{payload}.synthetic")
        }})
    }

    fn legacy_fixture(saved_source: bool) -> (tempfile::TempDir, Store, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let cli = Cli {
            data_dir: Some(directory.path().join("data")),
            codex_home: Some(directory.path().join("main")),
            codex_bin: None,
            stop_codex: false,
            command: crate::cli::Action::List(crate::cli::Output { json: false }),
        };
        let source = directory.path().join("source");
        fsutil::private_dir(&source).unwrap();
        let mut store = Store::open(&cli).unwrap();
        fsutil::private_dir(&store.data.main_home).unwrap();
        fsutil::atomic_json(
            &store.data.main_home.join("auth.json"),
            &shared_workspace_login("synthetic-user-1"),
        )
        .unwrap();
        fsutil::atomic_json(
            &source.join("auth.json"),
            &shared_workspace_login("synthetic-user-2"),
        )
        .unwrap();
        let mut legacy_identity = auth::require(&store.data.main_home).unwrap();
        legacy_identity.user_id = None;
        store.data.accounts.push(Account {
            number: 1,
            alias: Some("work".into()),
            home: store.data.main_home.clone(),
            managed: false,
            share_history: false,
            identity: Some(legacy_identity),
            enabled: true,
        });
        if saved_source {
            store.data.accounts.push(Account {
                number: 2,
                alias: Some("personal".into()),
                home: source.clone(),
                managed: false,
                share_history: false,
                identity: Some(auth::require(&source).unwrap()),
                enabled: true,
            });
        }
        store.data.next_number = if saved_source { 3 } else { 2 };
        store.save().unwrap();
        drop(store);
        (directory, Store::open(&cli).unwrap(), source)
    }

    #[test]
    fn legacy_alias_collision_is_rejected_before_migration() {
        let (_directory, store, source) = legacy_fixture(false);
        let paths = [
            store.root.join("accounts.json"),
            store.data.main_home.join("auth.json"),
            source.join("auth.json"),
        ];
        let before: Vec<_> = paths
            .iter()
            .map(|path| std::fs::read(path).unwrap())
            .collect();
        let error = validate_snapshot_alias(&store, &source, &Some("work".into())).unwrap_err();
        assert!(error.to_string().contains("alias is already in use"));
        for (path, bytes) in paths.iter().zip(before) {
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
        assert_eq!(std::fs::read_dir(&store.data.main_home).unwrap().count(), 1);
        assert!(!store.root.join("accounts").exists());
        assert!(
            store.data.accounts[0]
                .identity
                .as_ref()
                .unwrap()
                .user_id
                .is_none()
        );
    }

    #[test]
    fn legacy_migration_commits_or_rolls_back_reset_consent_and_pending_request() {
        for fail in [false, true] {
            let (_dir, mut store, _) = legacy_fixture(false);
            let old = &store.data.accounts[0];
            let old_key = auth::owner_key(old.identity.as_ref().unwrap()).unwrap();
            let new_key = auth::owner_key(&auth::require(&old.home).unwrap()).unwrap();
            assert_ne!(old_key, new_key);
            let policies = store.root.join("reset-policies.json");
            let policy = json!({"mode":"auto", "low":true, "expiring":false, "threshold":0});
            let previous = json!({&old_key: {"home": old.home, "policy": policy}});
            fsutil::atomic_json(&policies, &previous).unwrap();
            let reset = store.root.join("reset");
            fsutil::private_dir(&reset).unwrap();
            let journal = json!({"pending":{"credit_id":"fixture-credit", "request":"original-request",
                "expires_at":null,"depleted":[]}, "lastCredit":null, "depleted":[]});
            fsutil::atomic_json(&reset.join(format!("{old_key}.json")), &journal).unwrap();

            let mut transaction = Transaction::new();
            migrate_original(&mut store, &mut transaction).unwrap();
            let path = store.root.join("accounts.json");
            let _fault = fail.then(|| {
                fsutil::test_faults::inject(&path, &[fsutil::test_faults::Point::BeforeCommit])
            });
            let commit = transaction.write(&path, &store.data);
            assert_eq!(transaction.finish(commit).is_err(), fail);
            let saved: Value = serde_json::from_slice(&std::fs::read(policies).unwrap()).unwrap();
            let recovered = reset.join(format!("{new_key}.json"));
            if fail {
                assert_eq!(saved, previous);
                assert!(!recovered.exists());
            } else {
                assert_eq!(
                    saved,
                    json!({&new_key: {"home": store.data.accounts[0].home, "policy": policy}})
                );
                assert_eq!(
                    serde_json::from_slice::<Value>(&std::fs::read(recovered).unwrap()).unwrap(),
                    journal
                );
            }
        }
    }

    #[test]
    fn legacy_alias_refresh_matches_the_projected_owner() {
        let (_directory, mut store, source) = legacy_fixture(true);
        let alias = Some("personal".to_string());
        validate_snapshot_alias(&store, &source, &alias).unwrap();
        assert!(
            store.data.accounts[0]
                .identity
                .as_ref()
                .unwrap()
                .user_id
                .is_none()
        );
        let mut transaction = Transaction::new();
        migrate_original(&mut store, &mut transaction).unwrap();
        let captured = capture(&mut store, &mut transaction, &source, alias, None, false).unwrap();
        transaction.finish(Ok(())).unwrap();
        assert_eq!(captured.number, 2);
        assert_eq!(captured.alias.as_deref(), Some("personal"));
        assert_eq!(store.data.accounts.len(), 2);
        assert_eq!(store.data.next_number, 3);
        assert_eq!(
            store.data.accounts[0]
                .identity
                .as_ref()
                .unwrap()
                .user_id
                .as_deref(),
            Some("synthetic-user-1")
        );
        assert_eq!(
            captured.identity.as_ref().unwrap().user_id.as_deref(),
            Some("synthetic-user-2")
        );
    }

    #[test]
    fn snapshot_alias_preflight_preserves_own_slot_refreshes() {
        let directory = tempfile::tempdir().unwrap();
        let cli = Cli {
            data_dir: Some(directory.path().join("data")),
            codex_home: Some(directory.path().join("main")),
            codex_bin: None,
            stop_codex: false,
            command: crate::cli::Action::List(crate::cli::Output { json: false }),
        };
        let mut store = Store::open(&cli).unwrap();
        let source = store.data.main_home.clone();
        let saved_home = store.root.join("saved-home");
        fsutil::private_dir(&source).unwrap();
        fsutil::private_dir(&saved_home).unwrap();
        let payload = URL_SAFE_NO_PAD.encode(
            r#"{"email":"user@example.invalid","https://api.openai.com/auth":{"chatgpt_user_id":"synthetic-user-1"}}"#,
        );
        let document = json!({"auth_mode": "chatgpt", "tokens": {
            "account_id": "synthetic-workspace", "access_token": "synthetic-refreshed",
            "refresh_token": "synthetic-refresh", "id_token": format!("e30.{payload}.synthetic")
        }});
        fsutil::atomic_json(&source.join("auth.json"), &document).unwrap();
        let mut previous = document.clone();
        previous["tokens"]["access_token"] = json!("synthetic-previous");
        fsutil::atomic_json(&saved_home.join("auth.json"), &previous).unwrap();
        store.data.accounts.push(Account {
            number: 1,
            alias: Some("work-team".into()),
            home: saved_home.clone(),
            managed: true,
            share_history: false,
            identity: Some(auth::require(&source).unwrap()),
            enabled: true,
        });
        store.data.accounts.push(Account {
            number: 2,
            alias: Some("personal".into()),
            home: store.root.join("other-home"),
            managed: true,
            share_history: false,
            identity: None,
            enabled: true,
        });
        store.data.next_number = 3;
        for alias in [None, Some("WORK-TEAM"), Some("work.team"), Some("_work")] {
            validate_snapshot_alias(&store, &source, &alias.map(String::from)).unwrap();
        }
        assert!(validate_snapshot_alias(&store, &source, &Some("-work".into())).is_err());
        assert!(validate_snapshot_alias(&store, &source, &Some("PERSONAL".into())).is_err());

        let mut transaction = Transaction::new();
        let account = capture(
            &mut store,
            &mut transaction,
            &source,
            Some("WORK-TEAM".into()),
            None,
            false,
        )
        .unwrap();
        transaction.finish(Ok(())).unwrap();
        assert_eq!(account.number, 1);
        assert_eq!(account.alias.as_deref(), Some("WORK-TEAM"));
        assert_eq!(account.home, saved_home);
        assert_eq!(store.data.accounts.len(), 2);
        assert_eq!(store.data.next_number, 3);
        assert_eq!(auth::credentials(&saved_home).unwrap().0, document);
        store.data.accounts[0].identity.as_mut().unwrap().user_id = Some("synthetic-user-2".into());
        assert!(
            validate_snapshot_alias(&store, &source, &Some("WORK-TEAM".into()))
                .unwrap_err()
                .to_string()
                .contains("alias is already in use")
        );
        validate_snapshot_alias(&store, &source, &Some("another-team".into())).unwrap();

        store.data.accounts[0].identity.as_mut().unwrap().user_id = None;
        store.data.accounts[1].identity = store.data.accounts[0].identity.clone();
        for alias in [None, Some("WORK-TEAM"), Some("another-team")] {
            assert!(
                validate_snapshot_alias(&store, &source, &alias.map(String::from))
                    .unwrap_err()
                    .to_string()
                    .contains("ambiguous saved account identity")
            );
        }
    }
}
