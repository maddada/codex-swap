mod account_state;
mod auth;
mod backup;
mod cli;
mod commands;
mod config_assets;
mod dashboard;
mod dashboard_usage;
mod fsutil;
mod launch;
#[cfg(unix)]
mod launcher;
mod login_staging;
mod maintenance;
mod mappings;
mod own_history;
mod picker;
mod platform;
mod preferences;
mod reset;
mod reset_client;
#[cfg(target_os = "linux")]
mod restart;
mod restart_receipt;
mod sharing;
mod store;
mod upgrade;
mod usage;
mod usage_client;
mod usage_model;

#[cfg(all(test, unix))]
mod new_account_tests;

use clap::Parser;
use cli::{Action, Cli};

fn execute(cli: &Cli) -> anyhow::Result<()> {
    match &cli.command {
        Action::Tui { from_json } => picker::dashboard(cli, from_json.as_deref()),
        Action::Add(args) => commands::add(cli, args),
        Action::List(output) => commands::list(cli, output),
        Action::Reset {
            action: cli::ResetAction::Watch { once },
        } => reset::watch(cli, *once),
        Action::Reset {
            action: cli::ResetAction::ReadInventory,
        } => {
            let account = serde_json::from_reader(std::io::stdin().lock())?;
            let inventory = reset_client::read(cli, &account).map_err(|e| format!("{e:#}"));
            serde_json::to_writer(std::io::stdout().lock(), &inventory)?;
            Ok(())
        }
        Action::Usage {
            account,
            all,
            compact,
            credit_expiry,
            batch,
            from_json,
            output,
        } => match from_json {
            Some(path) => usage::show_snapshot(path),
            None if *batch => usage::batch::show(cli),
            None => usage::show(
                cli,
                account.as_deref(),
                *all,
                output,
                *compact,
                *credit_expiry,
            ),
        },
        Action::Rename {
            account,
            alias,
            output,
            ..
        } => commands::rename(cli, account, alias.clone(), output),
        Action::Move {
            account,
            slot,
            output,
        } => commands::move_slot(cli, account, *slot, output),
        Action::Swap {
            account,
            other,
            output,
        } => commands::swap(cli, account, other, output),
        Action::Enable { account, output } => commands::set_enabled(cli, account, true, output),
        Action::Disable { account, output } => commands::set_enabled(cli, account, false, output),
        Action::Export {
            file,
            account,
            output,
        } => backup::export(cli, file, account.as_deref(), output),
        Action::Import {
            file,
            remap_slots,
            output,
        } => backup::import(cli, file, *remap_slots, output),
        Action::Map {
            account,
            directory,
            output,
        } => mappings::map(cli, account.as_deref(), directory.as_deref(), output),
        Action::Unmap { directory, output } => mappings::unmap(cli, directory.as_deref(), output),
        Action::Config { action, output } => preferences::configure(cli, action.as_ref(), output),
        Action::Upgrade => upgrade::run(),
        Action::Purge { yes, output } => maintenance::purge(cli, *yes, output),
        Action::Status(output) => commands::status(cli, output),
        Action::Switch {
            account, output, ..
        } => commands::switch(cli, account.as_deref(), output),
        Action::Remove { account, output } => commands::remove(cli, account, output),
        Action::Login {
            account,
            device_auth,
        } => launch::login(cli, account, *device_auth),
        Action::Resolve { account, output } => commands::resolve(cli, account.as_deref(), output),
        #[cfg(target_os = "linux")]
        Action::Sessions { to, pid } => restart::sessions(cli, to.as_deref(), pid),
        #[cfg(target_os = "linux")]
        Action::ResumeTerminal { directory } => restart::resume_terminal(directory.to_owned()),
        #[cfg(target_os = "linux")]
        Action::ResumeDetached { directory } => restart::resume_detached(directory),
        #[cfg(target_os = "linux")]
        Action::ResumeSwitched {
            slot,
            owner,
            uuid,
            independent,
        } => restart::resume(cli, *slot, owner, uuid, *independent),
        Action::Run {
            restartable,
            account,
            pick,
            share_history,
            merge_history,
            no_share_history,
            args,
        } => {
            let mode = if *restartable {
                launch::Mode::Restartable
            } else if *merge_history {
                launch::Mode::MergeHistory
            } else if *share_history {
                launch::Mode::ShareHistory
            } else if *no_share_history {
                launch::Mode::OwnHistory
            } else {
                launch::Mode::Account
            };
            launch::run(cli, account.as_deref(), *pick, mode, args)
        }
    }
}

/// CDXC:AgentProviders 2026-12-11 DECISION:
/// The user: "the dashboard must not run at all unless the user runs its command. By default there should be no speed or memory cost, so nothing starts, polls or stays in memory until someone opens it." A bare `xswap` prints usage as it always did; only `xswap tui` opens the dashboard.
fn main() {
    #[cfg(unix)]
    if launcher::invoked_as_codex() {
        if let Err(error) = launcher::run() {
            eprintln!("codex: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    let cli = Cli::parse_from(cli::arguments());
    if let Err(error) = execute(&cli) {
        eprintln!("xswap: {error:#}");
        std::process::exit(1);
    }
}
