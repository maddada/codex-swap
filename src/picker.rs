use crate::{
    auth::{self, Identity},
    cli::{Add, Cli},
    dashboard,
    dashboard_usage::Quotas,
    store::{Account, Store},
};
use anyhow::{Context, Result, bail};
use std::{
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
};

/// Return the reopened, still-locked registry so the caller launches the owner the
/// user saw, even when another xswap changed the registry while the prompt was open.
pub fn choose(cli: &Cli) -> Result<(Store, u32)> {
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        bail!("run --pick requires a terminal; pass an account to xswap run ACCOUNT");
    }
    let store = Store::open(cli)?;
    let mut choices: Vec<_> = store
        .data
        .accounts
        .iter()
        .filter(|a| a.enabled && a.identity.as_ref().is_some_and(|id| id.has_owner()))
        .cloned()
        .collect();
    if choices.is_empty() {
        bail!("no enabled, registered accounts to choose; check xswap list");
    }
    choices.sort_by_key(|a| a.number);
    for a in &choices {
        let identity = a.identity.as_ref().expect("filtered to registered owners");
        eprintln!(
            "  {}  {}  {}  workspace={}  user={}",
            a.number,
            a.alias.as_deref().unwrap_or("").escape_default(),
            identity.email.as_deref().unwrap_or("").escape_default(),
            identity.account_id.escape_default(),
            identity.user_id.as_deref().unwrap_or("?").escape_default(),
        );
    }
    drop(store);

    eprint!("Account slot for this launch (Enter to cancel): ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    if line.trim().is_empty() {
        bail!("launch cancelled");
    }
    let number: u32 = line.trim().parse().context("enter a listed slot number")?;
    let previous = choices
        .iter()
        .find(|a| a.number == number)
        .context("choose a listed slot number")?;
    Ok((reopen_choice(cli, previous, false)?.0, number))
}

fn reopen_choice(
    cli: &Cli,
    previous: &Account,
    allow_incomplete: bool,
) -> Result<(Store, Account)> {
    let store = Store::open(cli)?;
    let current = store.resolve(&previous.number.to_string())?;
    // Registry-only actions can target an incomplete registration when the
    // entire record is still exactly the one the user confirmed.
    if allow_incomplete && current == *previous {
        return Ok((store, current));
    }
    if current.enabled != previous.enabled
        || current.home != previous.home
        || !previous
            .identity
            .as_ref()
            .zip(current.identity.as_ref())
            .is_some_and(|(a, b)| a.same_owner(b))
    {
        bail!("account selection changed; reopen the account picker and try again");
    }
    Ok((store, current))
}

pub fn interactive_terminal() -> bool {
    std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal()
}

fn modified(path: &Path) -> Option<std::time::SystemTime> {
    path.metadata().ok()?.modified().ok()
}

// Two in-place writes can share the same timestamp on coarse filesystems.
// Keep only a short-lived digest, never the credential bytes themselves.
type Version = (Option<std::time::SystemTime>, Option<[u8; 32]>);

fn version(path: &Path) -> Version {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let digest = (|| {
        crate::fsutil::regular(path).ok()?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options.open(path).ok()?;
        let mut hash = Sha256::new();
        std::io::copy(&mut file.take(1024 * 1024), &mut hash).ok()?;
        Some(hash.finalize().into())
    })();
    (modified(path), digest)
}

struct DashboardAccounts {
    files: [PathBuf; 2],
    timestamps: [Version; 2],
    accounts: Vec<Account>,
    main_home: PathBuf,
    main_login: Result<Option<Identity>>,
    global: Option<u32>,
    default: Option<u32>,
}

impl DashboardAccounts {
    fn load(cli: &Cli) -> Result<Self> {
        Ok(Self::from_store(Store::open(cli)?))
    }

    fn from_store(store: Store) -> Self {
        let main_home = store.data.main_home.clone();
        let files = [
            store.root.join("accounts.json"),
            main_home.join("auth.json"),
        ];
        let timestamps = files.each_ref().map(|path| version(path));
        let main_login = auth::identity(&main_home);
        let global = main_login
            .as_ref()
            .ok()
            .and_then(|login| login.as_ref())
            .and_then(|login| store.account_for_identity(login).ok().flatten())
            .map(|a| a.number);
        let mut accounts = store.data.accounts;
        accounts.sort_by_key(|a| a.number);
        Self {
            files,
            timestamps,
            accounts,
            main_home,
            main_login,
            global,
            default: store.data.default,
        }
    }

    fn check_global(&self, store: &Store) -> Result<()> {
        let current = auth::identity(&self.main_home)?;
        // Two unregistered logins both have no slot. Also compare owners so that
        // a Codex token refresh is allowed but a replacement login requires confirmation.
        let same_owner = match (&self.main_login, &current) {
            (Ok(None), None) => true,
            (Ok(Some(previous)), Some(now)) => previous.same_owner(now),
            _ => false,
        };
        let current_slot = current
            .as_ref()
            .map(|id| store.account_for_identity(id))
            .transpose()?
            .flatten()
            .map(|a| a.number);
        if !same_owner || current_slot != self.global || store.data.default != self.default {
            bail!("Global login or launch default changed. Select the account and confirm again.");
        }
        Ok(())
    }

    fn perform(&self, cli: &Cli, action: dashboard::Action) -> Result<String> {
        use dashboard::Action;
        let index = match action {
            #[cfg(target_os = "linux")]
            Action::MoveSession(index, _) => index,
            Action::Run { index, .. }
            | Action::Switch { index, .. }
            | Action::LaunchDefault(index)
            | Action::Toggle(index)
            | Action::Remove(index) => index,
            Action::Add | Action::Save => {
                crate::commands::add(
                    cli,
                    &Add {
                        login: matches!(action, Action::Add),
                        ..Default::default()
                    },
                )?;
                return Ok("Account saved.".into());
            }
        };
        let account = self.accounts.get(index).context("No account selected.")?;
        let (mut store, current) = reopen_choice(
            cli,
            account,
            matches!(action, Action::Remove(_) | Action::Toggle(_)),
        )?;
        if store.data.main_home != self.main_home {
            bail!("Main Codex home changed. Review the account list and try again.");
        }
        let slot = account.number.to_string();
        match action {
            Action::Run { restartable, .. } => {
                Store::require_enabled(&current)?;
                let mode = if restartable {
                    crate::launch::Mode::Restartable
                } else {
                    crate::launch::Mode::Account
                };
                crate::launch::run_in_store(cli, store, Some(&slot), mode, &[])?;
                Ok("Codex finished.".into())
            }
            #[cfg(target_os = "linux")]
            Action::MoveSession(_, prompt) => {
                Store::require_enabled(&current)?;
                crate::restart::pick(cli, store, current, prompt)
            }
            Action::Switch { prompt, .. } => {
                Store::require_enabled(&current)?;
                self.check_global(&store)?;
                if let Some(message) = crate::account_state::select_global_in_store(
                    cli,
                    store,
                    Some(&slot),
                    Some(prompt),
                )? {
                    return Ok(message);
                }
                Ok(format!(
                    "Global login and launch default set to slot {slot}."
                ))
            }
            Action::LaunchDefault(_) => {
                if store.data.default != self.default {
                    bail!("Launch default changed. Select the account and confirm again.");
                }
                crate::account_state::set_launch_default(&mut store, &current)
            }
            Action::Toggle(_) => {
                let enabled = !current.enabled;
                crate::commands::set_enabled_in_store(&mut store, current, enabled)?;
                Ok(format!(
                    "Slot {slot} {}.",
                    if enabled { "enabled" } else { "disabled" }
                ))
            }
            Action::Remove(_) => {
                crate::commands::remove_from_store(&mut store, &current)?;
                Ok(format!(
                    "Removed slot {slot}. Retained home: {}",
                    current.home.display()
                ))
            }
            Action::Add | Action::Save => unreachable!(),
        }
    }
}

pub fn dashboard(cli: &Cli, snapshot: Option<&Path>) -> Result<()> {
    if !interactive_terminal() {
        bail!("xswap tui requires a terminal; use xswap list or xswap usage --all --compact");
    }
    let mut roster = DashboardAccounts::load(cli)?;
    let mut quotas = Quotas::new(cli, &roster.accounts, snapshot)?;
    let mut state = dashboard::State::default();
    let mut loaded_at = chrono::Utc::now();
    let mut snapshot_time = snapshot.and_then(modified);
    let mut failed = None;
    let stale = |at: chrono::DateTime<chrono::Utc>, error: &anyhow::Error| {
        format!(
            "Stale as of {}. Press R to retry. {error:#}",
            at.with_timezone(&chrono_tz::America::Los_Angeles)
                .format("%H:%M:%S %Z")
        )
    };
    let mut notice = None;
    let mut screen = dashboard::Screen::open()?;
    while let Some(input) = dashboard::choose(
        &roster.accounts,
        roster.global,
        roster.default,
        &mut quotas,
        &mut state,
        notice.as_deref(),
        || {
            let current = (
                roster.files.each_ref().map(|path| version(path)),
                snapshot.and_then(modified),
            );
            if let Some((bad, since)) = failed {
                current != bad
                    || std::time::Instant::now().duration_since(since)
                        >= std::time::Duration::from_secs(30)
            } else {
                current != (roster.timestamps, snapshot_time)
            }
        },
    )? {
        let automatic = matches!(input, dashboard::Input::RosterChanged);
        let refresh = match input {
            dashboard::Input::Reset(index) => {
                quotas.suspend();
                let account = roster.accounts.get(index).context("No account selected.")?;
                if !dashboard::show_reset(cli, account, &quotas, state.tide())? {
                    screen.restore()?;
                    return Ok(());
                }
                // The reset may already have changed a row fetched before the
                // page opened. Restart even an unfinished quota-reading pass.
                quotas.reload();
                false
            }
            dashboard::Input::Details => {
                if let Some(message) = notice.as_deref() {
                    screen.restore()?;
                    dashboard::show_details(message)?;
                    screen = dashboard::Screen::open()?;
                }
                false
            }
            dashboard::Input::RosterChanged => false,
            dashboard::Input::Refresh => {
                notice = None;
                true
            }
            dashboard::Input::Execute(action) => {
                quotas.suspend();
                screen.restore()?;
                notice = Some(match roster.perform(cli, action) {
                    Ok(message) => message,
                    Err(error) => format!("{error:#}"),
                });
                screen = dashboard::Screen::open()?;
                false
            }
        };
        let attempted = (
            roster.files.each_ref().map(|path| version(path)),
            snapshot.and_then(modified),
        );
        let loaded = Store::open_with_wait(cli, !automatic).map(DashboardAccounts::from_store);
        let next = match loaded {
            Ok(next) => next,
            Err(error) if automatic && crate::fsutil::contended(&error) => continue,
            Err(error) => {
                failed = Some((attempted, std::time::Instant::now()));
                state.reload_error = Some(stale(loaded_at, &error));
                continue;
            }
        };
        state.reload_error = None;
        if automatic && (next.global != roster.global || next.default != roster.default) {
            notice = None;
        }
        if next.accounts != roster.accounts
            || next.global != roster.global
            || next.main_home != roster.main_home
            || (snapshot.is_some() && (refresh || attempted.1 != snapshot_time || failed.is_some()))
        {
            // Replace the roster, its readings and its selection together.
            let next_quotas = match Quotas::new(cli, &next.accounts, snapshot) {
                Ok(next) => next,
                Err(error) => {
                    failed = Some((attempted, std::time::Instant::now()));
                    state.reload_error = Some(stale(loaded_at, &error));
                    continue;
                }
            };
            // Follow the same owner if another terminal moved their slot.
            state.selected_slot = state
                .selected_slot
                .and_then(|n| roster.accounts.iter().find(|a| a.number == n))
                .and_then(|previous| {
                    next.accounts.iter().find(|a| {
                        a.home == previous.home
                            && a.identity
                                .as_ref()
                                .zip(previous.identity.as_ref())
                                .is_some_and(|(a, b)| a.same_owner(b))
                    })
                })
                .map(|a| a.number);
            quotas = next_quotas;
        } else if refresh {
            quotas.reload();
        }
        failed = None;
        snapshot_time = attempted.1;
        loaded_at = chrono::Utc::now();
        roster = next;
    }
    screen.restore()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggling_or_removing_incomplete_registration_requires_the_same_record() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("incomplete");
        std::fs::create_dir(&home)?;
        let retained = home.join("history.jsonl");
        std::fs::write(&retained, b"keep me")?;
        let cli = Cli {
            data_dir: Some(dir.path().join("registry")),
            codex_home: Some(dir.path().join("main")),
            codex_bin: None,
            stop_codex: false,
            command: crate::cli::Action::Tui { from_json: None },
        };
        let mut store = Store::open(&cli)?;
        store.data.accounts.push(Account {
            number: 1,
            alias: None,
            home,
            managed: false,
            share_history: false,
            identity: None,
            enabled: false,
        });
        store.data.default = Some(1);
        store.data.original_account = Some(1);
        store
            .data
            .directory_mappings
            .insert(dir.path().to_owned(), 1);
        store.data.next_number = 2;
        store.save()?;
        drop(store);

        let old = DashboardAccounts::load(&cli)?;
        let mut store = Store::open(&cli)?;
        store.data.accounts[0].alias = Some("repaired".into());
        store.save()?;
        drop(store);

        assert!(old.perform(&cli, dashboard::Action::Toggle(0)).is_err());
        assert!(old.perform(&cli, dashboard::Action::Remove(0)).is_err());
        let current = DashboardAccounts::load(&cli)?;
        assert_eq!(current.accounts[0].alias.as_deref(), Some("repaired"));
        current.perform(&cli, dashboard::Action::Toggle(0))?;
        let current = DashboardAccounts::load(&cli)?;
        assert!(current.accounts[0].enabled);
        current.perform(&cli, dashboard::Action::Remove(0))?;
        let store = Store::open(&cli)?;
        assert!(store.data.accounts.is_empty());
        assert!(store.data.directory_mappings.is_empty());
        assert!(store.data.default.is_none() && store.data.original_account.is_none());
        assert_eq!(std::fs::read(retained)?, b"keep me");
        Ok(())
    }
}
