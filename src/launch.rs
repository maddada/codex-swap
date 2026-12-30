use crate::{auth, cli::Cli, config_assets, fsutil, sharing, store::Store};
#[cfg(unix)]
use anyhow::Context;
use anyhow::{Result, bail};
use fs2::FileExt;
use std::{
    ffi::{OsStr, OsString},
    io::Write,
    path::Path,
    process::Command,
};

fn command(binary: &OsStr, home: &Path, file_auth: bool) -> Result<Command> {
    let mut cmd = crate::platform::codex_command(binary)?;
    cmd.env("CODEX_HOME", home);
    // Shell credentials must not silently outrank the explicitly selected account.
    for name in [
        "OPENAI_API_KEY",
        "CODEX_API_KEY",
        "CODEX_ACCESS_TOKEN",
        "OPENAI_ACCESS_TOKEN",
    ] {
        cmd.env_remove(name);
    }
    cmd.env_remove("CODEX_SQLITE_HOME");
    if file_auth {
        cmd.args(["-c", "cli_auth_credentials_store=\"file\""]);
    }
    Ok(cmd)
}

fn check_overrides(args: &[OsString], shared: bool) -> Result<()> {
    for (i, arg) in args.iter().enumerate() {
        if arg == "--" {
            break;
        }
        let arg = arg.to_string_lossy();
        let value = if arg == "-c" || arg == "--config" {
            args.get(i + 1).map(|a| a.to_string_lossy())
        } else {
            arg.strip_prefix("--config=")
                .or_else(|| arg.strip_prefix("-c"))
                .map(std::borrow::Cow::Borrowed)
        };
        if let Some(value) = value {
            let key = value
                .split('=')
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"')
                .trim_matches('\'');
            if key == "cli_auth_credentials_store" || (shared && key == "sqlite_home") {
                bail!("xswap owns {key} for selected accounts; remove that Codex override");
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Account,
    ShareHistory,
    /// Share, and add the history the account kept to itself to the main home.
    MergeHistory,
    /// Stop sharing: the account keeps its own conversations from here on.
    OwnHistory,
    Restartable,
    #[cfg(unix)]
    Launcher,
}

pub fn run(
    cli: &Cli,
    identifier: Option<&str>,
    pick: bool,
    mode: Mode,
    args: &[OsString],
) -> Result<()> {
    let (store, picked) = if pick {
        let (store, number) = crate::picker::choose(cli)?;
        (store, Some(number.to_string()))
    } else {
        (Store::open(cli)?, None)
    };
    run_in_store(cli, store, picked.as_deref().or(identifier), mode, args)
}

pub fn run_in_store(
    cli: &Cli,
    store: Store,
    identifier: Option<&str>,
    mode: Mode,
    args: &[OsString],
) -> Result<()> {
    prepare_in_store(cli, store, identifier, mode, args)?.execute()
}

/// The command and the two account leases must travel together, including
/// when a foreground supervisor starts the next writer in its own terminal.
pub(crate) struct Prepared {
    pub(crate) cmd: Command,
    pub(crate) lease: std::fs::File,
    pub(crate) snapshot_lease: Option<std::fs::File>,
    #[cfg(target_os = "linux")]
    pub(crate) root: std::path::PathBuf,
    #[cfg(target_os = "linux")]
    supervise: bool,
    #[cfg(target_os = "linux")]
    pane: bool,
}

impl Prepared {
    pub(crate) fn execute(self) -> Result<()> {
        #[cfg(target_os = "linux")]
        if self.supervise {
            let pane = self.pane;
            return crate::restart::supervise(self, pane);
        }
        crate::platform::keep_lease_across_exec(&self.lease)?;
        if let Some(snapshot) = &self.snapshot_lease {
            crate::platform::keep_lease_across_exec(snapshot)?;
        }
        crate::platform::execute(self.cmd, self.lease)
    }
}

pub(crate) fn prepare_in_store(
    cli: &Cli,
    mut store: Store,
    identifier: Option<&str>,
    mode: Mode,
    args: &[OsString],
) -> Result<Prepared> {
    if mode == Mode::Restartable {
        #[cfg(target_os = "linux")]
        crate::restart::validate_launch(args)?;
        #[cfg(not(target_os = "linux"))]
        bail!("restartable sessions require Linux");
    }
    let local_tui = config_assets::local_tui(args);
    let selection =
        if identifier.is_none() && local_tui && !store.data.directory_mappings.is_empty() {
            store.selected_for_run_in(None, &config_assets::launch_directory(args))?
        } else {
            store.selected_for_run(identifier)?
        };
    let selected = selection.account;
    let home = selection.home;
    let share_requested = matches!(
        mode,
        Mode::ShareHistory | Mode::MergeHistory | Mode::Restartable
    );
    let own_requested = mode == Mode::OwnHistory;
    if own_requested {
        match &selected {
            None => bail!("choose a saved account for --no-share-history"),
            Some(account) if home == store.data.main_home => bail!(
                "account {} is the main Codex login, so its conversations are in the main home; xswap switch to another account first, then run --no-share-history",
                account.number
            ),
            Some(_) => (),
        }
    }
    let shared = !own_requested
        && (share_requested
            || selected.as_ref().is_some_and(|a| a.share_history)
            || home == store.data.main_home);
    check_overrides(args, shared)?;
    let enabling = selected
        .as_ref()
        .is_some_and(|a| share_requested && !a.share_history);
    let disabling = match &selected {
        Some(account) if own_requested => {
            account.share_history
                || sharing::check_private_history(&store.data.main_home, &home).is_err()
        }
        _ => false,
    };
    let lease = store.lease(
        &home,
        disabling || enabling && selected.as_ref().is_some_and(|a| a.home == home),
    )?;
    let snapshot_lease = selected
        .as_ref()
        .filter(|a| a.home != home)
        .map(|a| store.lease(&a.home, enabling))
        .transpose()?;
    if let Some(account) = &selected {
        if account.identity.is_none() {
            bail!(
                "account setup is incomplete; run xswap login {}",
                account.number
            );
        }
        auth::verify(&home, &account.identity)?;
        if account.managed && home != store.data.main_home {
            sharing::config(&store.data.main_home, &home)?;
            config_assets::share(&store.data.main_home, &home, args)?;
        }
        if !shared && !disabling {
            sharing::check_private_history(&store.data.main_home, &home)?;
        }
    }
    let mut cmd = command(&store.codex_bin(cli), &home, selected.is_some())?;
    if shared && home != store.data.main_home {
        let sqlite = sharing::sqlite_home(&store.data.main_home)?;
        let path = sqlite
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("shared SQLite directory is not UTF-8"))?;
        let value = toml::Value::String(path.to_owned()).to_string();
        cmd.args(["-c", &format!("sqlite_home={value}")]);
        cmd.env("CODEX_SQLITE_HOME", sqlite);
    }
    if let Some(account) = &selected {
        if enabling {
            crate::account_state::enable_history(
                &mut store,
                account.number,
                mode == Mode::MergeHistory,
            )?;
        } else if disabling {
            crate::account_state::disable_history(&mut store, account.number)?;
            eprintln!(
                "xswap: account {} keeps its own conversations from now on. Earlier ones stay in {}.",
                account.number,
                fsutil::display_path(&store.data.main_home)
            );
        } else if shared && home != store.data.main_home {
            sharing::history(&store.data.main_home, &home)?;
        }
    }
    #[cfg(target_os = "linux")]
    let supervise =
        mode == Mode::Restartable || (shared && crate::restart::validate_launch(args).is_ok());
    #[cfg(unix)]
    let isolated_tui =
        mode == Mode::Launcher || (selected.is_some() && home != store.data.main_home && local_tui);
    #[cfg(not(unix))]
    let isolated_tui = false;
    #[cfg(target_os = "linux")]
    let isolated_tui = isolated_tui || supervise;
    if (mode == Mode::Restartable || isolated_tui)
        && !args
            .iter()
            .take_while(|arg| *arg != "--")
            .any(|arg| arg == "--no-daemon")
    {
        cmd.arg("--no-daemon");
    }
    cmd.args(args);
    if enabling || disabling {
        let exclusive = snapshot_lease.as_ref().unwrap_or(&lease);
        #[cfg(windows)]
        FileExt::unlock(exclusive)?;
        FileExt::lock_shared(exclusive)?;
    }
    #[cfg(target_os = "linux")]
    let resumed_pane = matches!(cli.command, crate::cli::Action::ResumeSwitched { .. });
    Ok(Prepared {
        cmd,
        lease,
        snapshot_lease,
        #[cfg(target_os = "linux")]
        root: store.root.clone(),
        #[cfg(target_os = "linux")]
        supervise: supervise || resumed_pane,
        #[cfg(target_os = "linux")]
        pane: resumed_pane,
    })
}

/// CDXC:AgentProviders 2026-09-06 WHY:
/// Browser SSO can authenticate the wrong account; logging into a fresh home lets us check the registered identity before replacing credentials and keeps the same login command retryable.
///
/// CDXC:AgentProviders 2026-09-28 DECISION:
/// The user rejected login refusing while that account's Codex sessions run ("i dont like this block"). Re-login writes the same verified owner and Codex reloads a changed auth.json before refreshing, so it shares the launch lease and skips the process check. Only replacing a main-home login that belongs to someone else keeps both guards.
pub fn login(cli: &Cli, identifier: &str, device_auth: bool) -> Result<()> {
    let store = Store::open(cli)?;
    let account = store.resolve(identifier)?;
    let effective = store.effective_account(&account, store.observe_live_account().as_ref());
    let main = effective.home == store.data.main_home;
    // Repairing a separate home may tolerate main observation errors, but
    // replacing main credentials still requires recognizing their source.
    let main_identity = main.then(|| auth::identity(&effective.home));
    let concurrent = match &main_identity {
        None => true,
        Some(live) => live
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .zip(account.identity.as_ref())
            .is_some_and(|(live, expected)| expected.same_owner(live)),
    };
    let lease = store.lease(&effective.home, !concurrent)?;
    let snapshot_lease = (effective.home != account.home)
        .then(|| store.lease(&account.home, !concurrent))
        .transpose()?;
    if let Some(live) = main_identity {
        live?;
    }
    if !concurrent {
        crate::platform::ensure_codex_stopped(&store.codex_bin(cli), cli.stop_policy())?;
    }
    let mut paths = vec![effective.home.join("auth.json")];
    if effective.home != account.home {
        paths.push(account.home.join("auth.json"));
    }
    let destination = crate::account_state::LoginDestination {
        account: account.clone(),
        effective_home: effective.home.clone(),
        concurrent,
        previous: paths
            .into_iter()
            .map(|path| {
                let bytes = fsutil::optional_bytes(&path)?;
                Ok((path, bytes))
            })
            .collect::<Result<_>>()?,
    };
    let staging = crate::login_staging::LoginStaging::new(&store, "login-")?;
    config_assets::copy_for_login(
        &effective.home,
        effective.managed.then_some(store.data.main_home.as_path()),
        staging.path(),
    )?;
    let mut cmd = command(&store.codex_bin(cli), staging.path(), true)?;
    let sqlite = toml::Value::String(staging.path().to_string_lossy().into_owned()).to_string();
    cmd.args(["-c", &format!("sqlite_home={sqlite}")]);
    if let Some(expected) = &account.identity {
        eprintln!(
            "Sign in to account {} ({:?}). Choose this account in the browser.",
            account.number,
            expected.email.as_deref().unwrap_or(&expected.account_id)
        );
    } else {
        eprintln!("Sign in to new account {}.", account.number);
    }
    cmd.arg("login");
    // Keep xswap add --json stdout machine-readable, including during native sign-in.
    cmd.stdout(std::io::stderr());
    if device_auth {
        cmd.arg("--device-auth");
    }
    // Other accounts stay available while this browser/terminal login is in progress.
    crate::platform::keep_lease_across_exec(&lease)?;
    if let Some(snapshot) = &snapshot_lease {
        crate::platform::keep_lease_across_exec(snapshot)?;
    }
    drop(store);
    #[cfg(unix)]
    let status = cmd.status().context("could not start Codex login")?;
    #[cfg(windows)]
    let status = crate::platform::status(&mut cmd)?;
    if !status.success() {
        bail!(
            "Codex login did not complete; retry xswap login {}",
            account.number
        );
    }
    let (document, live) = auth::credentials(staging.path())?;
    crate::account_state::commit_login(cli, &destination, &document, live)?;
    drop(lease);
    drop(snapshot_lease);
    eprintln!("Account login saved.");
    Ok(())
}

/// Which account a new login may save.
pub enum ExpectedAccount<'a> {
    /// Only this email; `None` asks for it on the terminal.
    Email(Option<&'a str>),
    /// Whichever account the browser signs in to (`--any-account`).
    Any,
}

/// CDXC:AgentProviders 2026-11-05 DECISION:
/// The Ghostex user asked for Codex accounts to be added without typing the email first, the way Claude accounts are: `--any-account` saves whichever account the browser signs in to. An account that is already saved is still refused (`ensure_unique_identity`). Without the flag a new login keeps the 2026-09-07 rule below.
///
/// CDXC:AgentProviders 2026-09-07 DECISION:
/// New Codex logins must verify the requested email before being saved, just like Claude.
pub fn login_new_profile(
    binary: &OsStr,
    home: &Path,
    device_auth: bool,
    expected: ExpectedAccount<'_>,
) -> Result<(serde_json::Value, auth::Identity)> {
    let email = match expected {
        ExpectedAccount::Any => None,
        ExpectedAccount::Email(Some(email)) => Some(email.trim().to_string()),
        ExpectedAccount::Email(None) => {
            eprint!("Email for the Codex account you want to connect: ");
            std::io::stderr().flush()?;
            let mut email = String::new();
            std::io::stdin().read_line(&mut email)?;
            Some(email.trim().to_string())
        }
    };
    if email
        .as_deref()
        .is_some_and(|email| !email.contains('@') || email.chars().any(char::is_whitespace))
    {
        bail!("enter the email address of the Codex account you want to connect");
    }
    if email.is_some() {
        eprintln!("Choose the requested account in the browser before authorizing.");
    }
    let mut cmd = command(binary, home, true)?;
    let sqlite = toml::Value::String(home.to_string_lossy().into_owned()).to_string();
    cmd.args(["-c", &format!("sqlite_home={sqlite}"), "login"]);
    cmd.stdout(std::io::stderr());
    if device_auth {
        cmd.arg("--device-auth");
    }
    #[cfg(unix)]
    let status = cmd.status().context("could not start Codex login")?;
    #[cfg(windows)]
    let status = crate::platform::status(&mut cmd)?;
    if !status.success() {
        bail!("Codex login did not complete; no account was added");
    }
    let (document, identity) = auth::credentials(home)?;
    if let Some(email) = &email {
        if !identity
            .email
            .as_deref()
            .is_some_and(|actual| actual.eq_ignore_ascii_case(email))
        {
            bail!("the browser signed in to a different email; no account was added");
        }
    }
    Ok((document, identity))
}

pub fn validate_file_store(home: &Path) -> Result<()> {
    let path = home.join("config.toml");
    if !path.exists() {
        return Ok(());
    }
    let value: toml::Value = toml::from_str(&std::fs::read_to_string(path)?)
        .map_err(|_| anyhow::anyhow!("invalid Codex config.toml (contents omitted)"))?;
    if value
        .get("cli_auth_credentials_store")
        .is_some_and(|v| v.as_str() != Some("file"))
    {
        bail!(
            "adopting keyring/auto storage is not supported; use xswap add --login for a dedicated file-based login"
        );
    }
    Ok(())
}

pub fn prepare_main(home: &Path) -> Result<()> {
    if !home.exists() {
        fsutil::private_dir(home)?;
    }
    if !home.is_dir() {
        bail!("main Codex home is not a directory");
    }
    Ok(())
}
