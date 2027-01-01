use crate::{
    auth,
    cli::{Add, Cli, Output},
    fsutil, launch, sharing,
    store::{Account, Store, require_registered_identity},
};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::json;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountView {
    number: u32,
    alias: Option<String>,
    email: Option<String>,
    account_id: Option<String>,
    user_id: Option<String>,
    usage_key: Option<String>,
    plan: Option<String>,
    home: std::path::PathBuf,
    saved_home: std::path::PathBuf,
    managed: bool,
    share_history: bool,
    // Keep isDefault for schema v1 consumers.
    is_default: bool,
    is_main_login: bool,
    is_launch_default: bool,
    login_status: &'static str,
    enabled: bool,
}

fn view(store: &Store, account: &Account, live: Option<&Account>) -> AccountView {
    let effective = store.effective_account(account, live);
    let (identity, login_status) = match (
        require_registered_identity(account.number, &account.identity),
        auth::identity(&effective.home),
    ) {
        (Err(_), _) => (None, "login_required"),
        (Ok(saved), Ok(Some(live))) if !saved.same_owner(&live) => {
            (account.identity.clone(), "identity_changed")
        }
        (_, Ok(Some(live))) => (Some(live), "present"),
        (_, Ok(None)) => (account.identity.clone(), "login_required"),
        (_, Err(_)) => (account.identity.clone(), "invalid_credentials"),
    };
    let labels = identity.as_ref().or(account.identity.as_ref());
    AccountView {
        number: account.number,
        alias: account.alias.clone(),
        email: labels.and_then(|i| i.email.clone()),
        account_id: identity.as_ref().map(|i| i.account_id.clone()),
        user_id: identity.as_ref().and_then(|i| i.user_id.clone()),
        usage_key: identity.as_ref().and_then(|id| auth::owner_key(id).ok()),
        plan: labels.and_then(|i| i.plan.clone()),
        home: effective.home,
        saved_home: account.home.clone(),
        managed: effective.managed,
        share_history: effective.share_history,
        is_main_login: live.is_some_and(|active| active.number == account.number),
        is_launch_default: store.data.default == Some(account.number),
        is_default: live.is_some_and(|active| active.number == account.number),
        login_status,
        enabled: account.enabled,
    }
}

fn emit(value: &impl Serialize) -> Result<()> {
    serde_json::to_writer_pretty(std::io::stdout().lock(), value)?;
    println!();
    Ok(())
}

fn human(account: &AccountView) {
    let label = account
        .alias
        .as_deref()
        .or(account.email.as_deref())
        .unwrap_or("unnamed");
    println!(
        "{} {}  {}  {}  {}{}{}{}",
        if account.is_default { "*" } else { " " },
        account.number,
        label.escape_default(),
        account.email.as_deref().unwrap_or("").escape_default(),
        account.login_status,
        if account.is_main_login {
            "  main login"
        } else {
            ""
        },
        if account.is_launch_default {
            "  launch default"
        } else {
            ""
        },
        if account.enabled {
            ""
        } else if account.is_launch_default {
            "  disabled (implicit launch blocked)"
        } else {
            "  disabled"
        }
    );
}

pub fn list(cli: &Cli, output: &Output) -> Result<()> {
    let store = Store::open(cli)?;
    let live = store.observe_live_account();
    let accounts: Vec<_> = store
        .data
        .accounts
        .iter()
        .map(|a| view(&store, a, live.as_ref()))
        .collect();
    if output.json {
        emit(
            &json!({"schemaVersion": 1, "usageBatchVersion": 1, "accounts": serde_json::to_value(accounts)?}),
        )?;
    } else if accounts.is_empty() {
        println!("No saved accounts. Use xswap add or xswap add --login.");
    } else {
        for account in accounts {
            human(&account);
        }
    }
    Ok(())
}

pub fn status(cli: &Cli, output: &Output) -> Result<()> {
    let store = Store::open(cli)?;
    let selected = store.live_account()?;
    let active = selected
        .as_ref()
        .map(|a| view(&store, a, selected.as_ref()));
    if output.json {
        emit(
            &json!({"schemaVersion": 1, "active": serde_json::to_value(active)?, "defaultHome": serde_json::to_value(&store.data.main_home)?,
            "usesOriginalDefault": selected.as_ref().is_some_and(|active| store.main_account().is_some_and(|original| original.number == active.number)), "launchDefault": store.data.default}),
        )?;
    } else if let Some(active) = active {
        human(&active);
    } else if let Some(identity) = auth::identity(&store.data.main_home)? {
        println!(
            "Current Codex login: {} (not saved; use xswap add)",
            identity
                .email
                .as_deref()
                .unwrap_or(&identity.account_id)
                .escape_default()
        );
    } else {
        println!("No current Codex login. Sign in with Codex, then use xswap add.");
    }
    Ok(())
}

pub fn resolve(cli: &Cli, identifier: Option<&str>, output: &Output) -> Result<()> {
    let store = Store::open(cli)?;
    let selection = store.selected_for_run(identifier)?;
    let live = selection.live.as_ref();
    let global = live.map(|a| a.number);
    let account = selection.account.as_ref().map(|a| view(&store, a, live));
    if output.json {
        // Canonical homes can contain non-UTF-8 path components on Unix.
        // Convert fallibly before writing any part of the JSON response.
        return emit(&json!({
            "schemaVersion": 1,
            "mainHome": serde_json::to_value(&store.data.main_home)?,
            "globalAccount": global,
            "launchDefault": store.data.default,
            "source": selection.source,
            "mappedDirectory": serde_json::to_value(selection.mapped_directory)?,
            "selectedAccount": serde_json::to_value(account)?,
            "codexHome": serde_json::to_value(selection.home)?
        }));
    }

    println!(
        "Global login (matched slot): {}",
        global.map_or_else(|| "no match".into(), |n| n.to_string())
    );
    println!(
        "Saved launch default: {}",
        store
            .data
            .default
            .map_or_else(|| "unset".into(), |n| n.to_string())
    );
    println!("Selection source: {}", selection.source);
    if let Some(path) = selection.mapped_directory {
        print_path("Matched directory", &path);
    }
    if let Some(a) = account {
        let name = a
            .alias
            .as_deref()
            .or(a.email.as_deref())
            .unwrap_or("unnamed");
        println!(
            "Selected account: {} {} ({})",
            a.number,
            name.escape_default(),
            a.login_status
        );
    } else {
        println!("Selected account: use main home directly");
    }
    print_path("Run CODEX_HOME", &selection.home);
    Ok(())
}

fn print_path(label: &str, path: &std::path::Path) {
    println!("{label}: {}", fsutil::display_path(path));
}

pub fn select_global(cli: &Cli, identifier: Option<&str>) -> Result<()> {
    crate::account_state::select_global(cli, identifier)
}

pub fn switch(cli: &Cli, identifier: Option<&str>, output: &Output) -> Result<()> {
    select_global(cli, identifier)?;
    status(cli, output)
}

pub fn remove(cli: &Cli, identifier: &str, output: &Output) -> Result<()> {
    let mut store = Store::open(cli)?;
    let account = store.resolve(identifier)?;
    let retained = output
        .json
        .then(|| serde_json::to_value(&account.home))
        .transpose()?;
    remove_from_store(&mut store, &account)?;
    if output.json {
        emit(&json!({"schemaVersion": 1, "removed": account.number, "retainedHome": retained}))?;
    } else {
        println!(
            "Removed slot {}. Credentials and history remain at {}",
            account.number,
            fsutil::display_path(&account.home)
        );
    }
    Ok(())
}

/// Unregister the verified selection while the registry lock is still held.
pub fn remove_from_store(store: &mut Store, account: &Account) -> Result<()> {
    let _reset = crate::reset::lock_registration_change(store, account)?;
    let _lease = store.lease(&account.home, false)?;
    crate::reset::forget_account(store, account)?;
    store.data.accounts.retain(|a| a.number != account.number);
    store
        .data
        .directory_mappings
        .retain(|_, number| *number != account.number);
    if store.data.default == Some(account.number) {
        store.data.default = None;
    }
    if store.data.original_account == Some(account.number) {
        store.data.original_account = None;
    }
    store.save()
}

pub fn add(cli: &Cli, args: &Add) -> Result<()> {
    if !args.login {
        let number = crate::account_state::snapshot(
            cli,
            args.home.as_deref(),
            args.alias.clone(),
            args.slot,
            args.share_history,
        )?;
        let store = Store::open(cli)?;
        let account = store.resolve(&number.to_string())?;
        return account_result(&store, &account, &args.output);
    }

    let store = Store::open(cli)?;
    store.validate_alias(&args.alias)?;
    if args.slot.is_some_and(|number| {
        number == 0 || number == u32::MAX || store.data.accounts.iter().any(|a| a.number == number)
    }) {
        bail!("slot must be a positive, unused number below {}", u32::MAX);
    }
    let main_home = store.data.main_home.clone();
    let binary = store.codex_bin(cli);
    let staging = crate::login_staging::LoginStaging::new(&store, "new-login-")?;
    crate::config_assets::copy_for_login(&main_home, None, staging.path())?;
    drop(store);
    let (credentials, identity) = launch::login_new_profile(
        &binary,
        staging.path(),
        args.device_auth,
        if args.any_account {
            launch::ExpectedAccount::Any
        } else {
            launch::ExpectedAccount::Email(args.email.as_deref())
        },
    )?;
    let mut store = Store::open(cli)?;
    if store.data.main_home != main_home {
        bail!("the main Codex home changed during login; no account was added");
    }
    store.validate_alias(&args.alias)?;
    store.ensure_unique_identity(&identity, 0)?;
    let number = args.slot.unwrap_or(store.data.next_number);
    if number == 0 || store.data.accounts.iter().any(|a| a.number == number) {
        bail!("slot must be a positive, unused number");
    }
    let next = number.checked_add(1).context("slot number is too large")?;
    launch::prepare_main(&store.data.main_home)?;
    let profiles = store.root.join("accounts");
    fsutil::private_dir(&profiles)?;
    let dir = fsutil::private_tempdir(&profiles, &format!("{number}-"))?;
    sharing::config(&store.data.main_home, dir.path())?;
    if args.share_history {
        sharing::history(&store.data.main_home, dir.path())?;
    }
    fsutil::atomic_json(&dir.path().join("auth.json"), &credentials)?;
    let account = Account {
        number,
        alias: args.alias.clone(),
        share_history: args.share_history,
        home: dir.path().to_path_buf(),
        managed: true,
        identity: Some(identity),
        enabled: true,
    };
    store.data.next_number = store.data.next_number.max(next);
    store.data.accounts.push(account.clone());
    crate::account_state::commit_new_accounts(&store, vec![dir])?;
    eprintln!("Account login saved.");
    account_result(&store, &account, &args.output)
}

/// CDXC:AgentProviders 2026-09-06 DECISION:
/// The user requested alias edits, moving or swapping slots, and enabling or disabling accounts.
/// Disabled accounts remain accessible through an explicit account selection; implicit launches require an enabled account.
pub fn rename(cli: &Cli, identifier: &str, alias: Option<String>, output: &Output) -> Result<()> {
    let mut store = Store::open(cli)?;
    let mut account = store.resolve(identifier)?;
    let _lease = store.lease(&account.home, false)?;
    // Ignore this account when checking whether its replacement alias is occupied.
    store
        .data
        .accounts
        .iter_mut()
        .find(|a| a.number == account.number)
        .unwrap()
        .alias = None;
    store.validate_alias(&alias)?;
    account.alias = alias;
    store.replace(account.clone())?;
    account_result(&store, &account, output)
}

pub fn set_enabled(cli: &Cli, identifier: &str, enabled: bool, output: &Output) -> Result<()> {
    let mut store = Store::open(cli)?;
    let account = store.resolve(identifier)?;
    let account = set_enabled_in_store(&mut store, account, enabled)?;
    account_result(&store, &account, output)
}

pub fn set_enabled_in_store(
    store: &mut Store,
    mut account: Account,
    enabled: bool,
) -> Result<Account> {
    let _reset = if !enabled {
        crate::reset::lock_registration_change(store, &account)?
    } else {
        None
    };
    let _lease = store.lease(&account.home, false)?;
    account.enabled = enabled;
    store.replace(account.clone())?;
    Ok(account)
}

fn account_result(store: &Store, account: &Account, output: &Output) -> Result<()> {
    let account = view(store, account, store.observe_live_account().as_ref());
    if output.json {
        emit(&json!({"schemaVersion": 1, "account": serde_json::to_value(account)?}))
    } else {
        human(&account);
        Ok(())
    }
}

pub fn move_slot(cli: &Cli, identifier: &str, slot: u32, output: &Output) -> Result<()> {
    let mut store = Store::open(cli)?;
    let account = store.resolve(identifier)?;
    renumber(&mut store, account.number, slot, output)
}

pub fn swap(cli: &Cli, identifier: &str, other: &str, output: &Output) -> Result<()> {
    let mut store = Store::open(cli)?;
    let account = store.resolve(identifier)?;
    let other = store.resolve(other)?;
    renumber(&mut store, account.number, other.number, output)
}

fn renumber(store: &mut Store, from: u32, to: u32, output: &Output) -> Result<()> {
    if to == 0 || to == u32::MAX {
        bail!("slot must be positive and less than {}", u32::MAX);
    }
    // Running launches and open logins are keyed by home, not slot, so they may continue.
    let _leases: Vec<_> = store
        .data
        .accounts
        .iter()
        .filter(|a| a.number == from || a.number == to)
        .map(|a| store.lease(&a.home, false))
        .collect::<Result<_>>()?;
    for account in &mut store.data.accounts {
        if account.number == from {
            account.number = to;
        } else if account.number == to {
            account.number = from;
        }
    }
    store.data.default = store
        .data
        .default
        .map(|number| remap_number(number, from, to));
    store.data.original_account = store
        .data
        .original_account
        .map(|number| remap_number(number, from, to));
    for number in store.data.directory_mappings.values_mut() {
        *number = remap_number(*number, from, to);
    }
    store.data.next_number = store.data.next_number.max(to + 1);
    store.data.accounts.sort_by_key(|a| a.number);
    store.save()?;
    let account = store.resolve(&to.to_string())?;
    account_result(store, &account, output)
}

pub fn remap_number(number: u32, from: u32, to: u32) -> u32 {
    if number == from {
        to
    } else if number == to {
        from
    } else {
        number
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

    #[test]
    fn view_requires_a_saved_owner_and_rejects_another_member() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let main = directory.path().join("main");
        fsutil::private_dir(&main)?;
        let cli = Cli {
            data_dir: Some(directory.path().join("registry")),
            codex_home: Some(main.clone()),
            codex_bin: None,
            stop_codex: false,
            command: crate::cli::Action::Status(Output { json: false }),
        };
        let payload = URL_SAFE_NO_PAD.encode(br#"{"email":"same@example.test","https://api.openai.com/auth":{"chatgpt_user_id":"user-2"}}"#);
        let document = json!({"tokens": {"account_id": "workspace-1", "access_token": "dummy-access", "refresh_token": "dummy-refresh", "id_token": format!("e30.{payload}.dummy")}});
        fsutil::atomic_json(&main.join("auth.json"), &document)?;
        let mut store = Store::open(&cli)?;
        let owner = auth::Identity {
            account_id: "workspace-1".into(),
            user_id: Some("user-1".into()),
            email: Some("same@example.test".into()),
            plan: None,
            legacy_hint_unusable: false,
        };
        for (identity, status, user) in [
            (None, "login_required", None),
            (Some(owner), "identity_changed", Some("user-1")),
        ] {
            let account = Account {
                number: 1,
                alias: Some("saved".into()),
                home: main.clone(),
                managed: false,
                share_history: false,
                identity,
                enabled: true,
            };
            store.data.accounts = vec![account.clone()];
            let live = store.observe_live_account();
            let result = view(&store, &account, live.as_ref());
            assert_eq!(result.login_status, status);
            assert_eq!(result.user_id.as_deref(), user);
            assert!(!result.is_default);
            if user.is_none() {
                assert!(result.email.is_none());
                assert!(result.account_id.is_none());
            }
        }
        assert_eq!(auth::credentials(&main)?.0, document);
        Ok(())
    }
}
