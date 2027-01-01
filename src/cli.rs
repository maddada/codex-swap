use clap::{Args, Parser, Subcommand};
use std::{ffi::OsString, path::PathBuf};

/// CDXC:AgentProviders 2026-09-06 DECISION:
/// The user requested standalone usage reporting, account backups, account management and native Windows support alongside the cswap account-launch workflow.
/// This supersedes the usage-polling exclusion; automatic switching policy remains owned by gxserver.
#[derive(Parser)]
#[command(
    name = "xswap",
    version,
    about = "Run Codex with separate accounts and shared conversations",
    after_help = "Run xswap tui in a terminal to open the interactive dashboard."
)]
pub struct Cli {
    /// Account registry directory (never put this inside a source repository).
    #[arg(long, env = "XSWAP_HOME", global = true)]
    pub data_dir: Option<PathBuf>,
    /// Main Codex home, remembered when the account registry is created.
    #[arg(long, env = "XSWAP_CODEX_HOME", global = true)]
    pub codex_home: Option<PathBuf>,
    /// Official Codex executable, resolved on PATH by default.
    #[arg(long, env = "XSWAP_CODEX_BIN", global = true)]
    pub codex_bin: Option<OsString>,
    /// End Codex processes that block this command instead of asking (XSWAP_STOP_CODEX=ask|always|never sets the default).
    #[arg(long, global = true)]
    pub stop_codex: bool,
    #[command(subcommand)]
    pub command: Action,
}

/// CDXC:AgentProviders 2026-09-28 DECISION:
/// The user asked for a clear error that offers to end the running Codex sessions when a command cannot safely run beside them (purge, switch, add, and a login that replaces another account's main-home login). Terminals ask first; `--stop-codex` ends them without asking; Ghostex passes `XSWAP_STOP_CODEX=never` and offers its own "sleep sessions" button instead.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum StopCodex {
    Ask,
    Always,
    Never,
}

impl Cli {
    /// An optional-value flag would swallow the following subcommand, so the modes live in the environment.
    pub fn stop_policy(&self) -> StopCodex {
        if self.stop_codex {
            return StopCodex::Always;
        }
        match std::env::var("XSWAP_STOP_CODEX").as_deref() {
            Ok("always") => StopCodex::Always,
            Ok("never") => StopCodex::Never,
            _ => StopCodex::Ask,
        }
    }
}

#[derive(Subcommand)]
pub enum Action {
    /// Inspect running Codex terminals or move selected PIDs without changing the main login (Linux).
    #[cfg(target_os = "linux")]
    Sessions {
        /// Target account for the selected sessions. Omit for diagnostics.
        #[arg(long, requires = "pid", conflicts_with = "stop_codex")]
        to: Option<String>,
        /// Repeat to move more than one verified Codex session.
        #[arg(long, requires = "to")]
        pid: Vec<u32>,
    },
    /// Open the interactive account and quota dashboard.
    Tui {
        /// Display quota from a saved usage --json report; refresh rereads this file.
        #[arg(long, value_name = "FILE")]
        from_json: Option<PathBuf>,
    },
    /// Save an independent snapshot of the current login, or sign into a new account.
    Add(Add),
    /// List accounts, identities, login state and launch directories (no quota requests).
    List(Output),
    /// Monitor saved reset-credit policies. Open the dashboard's Reset menu to configure an account.
    Reset {
        #[command(subcommand)]
        action: ResetAction,
    },
    /// Fetch Codex quota percentages, reset windows and pacing.
    Usage {
        account: Option<String>,
        /// Include every saved account, including disabled accounts.
        #[arg(long, conflicts_with = "account")]
        all: bool,
        /// Show one line per account with scoped quotas, remaining percentages and UTC resets.
        #[arg(long, conflicts_with = "json")]
        compact: bool,
        /// Fetch credit details and include the earliest reported voucher expiry in JSON.
        #[arg(long, requires = "json", conflicts_with = "from_json")]
        credit_expiry: bool,
        // Machine interface for selected logins from list --json.
        #[arg(long, hide = true, requires = "json", conflicts_with_all = ["account","all","credit_expiry","from_json"])]
        batch: bool,
        /// Display a saved xswap usage --json report offline.
        #[arg(long, value_name = "FILE", requires = "compact", conflicts_with_all = ["all", "account"])]
        from_json: Option<PathBuf>,
        #[command(flatten)]
        output: Output,
    },
    /// Set or clear an account alias.
    #[command(visible_alias = "alias")]
    Rename {
        account: String,
        #[arg(required_unless_present = "clear", conflicts_with = "clear")]
        alias: Option<String>,
        #[arg(long)]
        clear: bool,
        #[command(flatten)]
        output: Output,
    },
    /// Move to a slot; swap accounts if that slot is occupied.
    Move {
        account: String,
        slot: u32,
        #[command(flatten)]
        output: Output,
    },
    /// Swap two accounts' slot numbers, keeping defaults attached to each account.
    Swap {
        account: String,
        other: String,
        #[command(flatten)]
        output: Output,
    },
    /// Allow an account to be selected implicitly.
    Enable {
        account: String,
        #[command(flatten)]
        output: Output,
    },
    /// Disable implicit selection; explicit launches remain available.
    Disable {
        account: String,
        #[command(flatten)]
        output: Output,
    },
    /// Export portable account credentials as a new plaintext JSON backup file.
    Export {
        file: PathBuf,
        #[arg(long)]
        account: Option<String>,
        #[command(flatten)]
        output: Output,
    },
    /// Import a portable backup into new managed account homes.
    Import {
        file: PathBuf,
        /// Reassign occupied slots; aliases and account identities must remain unique.
        #[arg(long)]
        remap_slots: bool,
        #[command(flatten)]
        output: Output,
    },
    /// Map a directory (and its subfolders) to an account, or list mappings.
    Map {
        account: Option<String>,
        #[arg(requires = "account")]
        directory: Option<PathBuf>,
        #[command(flatten)]
        output: Output,
    },
    /// Remove the mapping on this exact directory (defaults to the current directory).
    Unmap {
        directory: Option<PathBuf>,
        #[command(flatten)]
        output: Output,
    },
    /// Read or change xswap preferences.
    Config {
        #[command(subcommand)]
        action: Option<ConfigAction>,
        #[command(flatten)]
        output: Output,
    },
    /// Upgrade through Cargo, Homebrew, or the official Windows binary installer.
    #[command(visible_alias = "update")]
    Upgrade,
    /// Delete xswap credentials and managed homes, retaining original/adopted homes.
    Purge {
        /// Skip the interactive destructive-action confirmation.
        #[arg(long)]
        yes: bool,
        #[command(flatten)]
        output: Output,
    },
    /// Show the current main-home login (local credentials only).
    Status(Output),
    /// Activate an account for bare Codex and future xswap launches; no account rotates to the next enabled account.
    Switch {
        /// Confirm, restart and resume verified local Codex sessions (Linux).
        #[arg(long, conflicts_with = "stop_codex")]
        restart_sessions: bool,
        /// Slot number, alias, email, or 'default' for the original Codex home.
        account: Option<String>,
        #[command(flatten)]
        output: Output,
    },
    /// Forget an account without deleting credentials or conversation files.
    Remove {
        account: String,
        #[command(flatten)]
        output: Output,
    },
    /// Sign in again using Codex's own interactive login.
    Login {
        account: String,
        #[arg(long)]
        device_auth: bool,
    },
    /// Explain the account and CODEX_HOME a run here would select (offline).
    Resolve {
        /// Explicit slot, alias, email, or 'default' for the original account.
        account: Option<String>,
        #[command(flatten)]
        output: Output,
    },
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    ResumeTerminal { directory: PathBuf },
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    ResumeDetached { directory: PathBuf },
    #[cfg(target_os = "linux")]
    #[command(hide = true)]
    ResumeSwitched {
        #[arg(long)]
        independent: bool,
        slot: u32,
        owner: String,
        uuid: String,
    },
    /// Launch the selected account; everything after -- goes directly to Codex.
    Run {
        /// Launch an interactive no-daemon Codex with shared history for a later switch and resume (Linux).
        #[arg(long)]
        restartable: bool,
        account: Option<String>,
        /// Choose an enabled saved account in the terminal for this launch only.
        #[arg(long, conflicts_with = "account")]
        pick: bool,
        /// Share transcripts, archives, history, session index and SQLite state.
        #[arg(long)]
        share_history: bool,
        /// With --share-history: first add the conversations this account kept to itself to the main home.
        #[arg(long, requires = "share_history", conflicts_with = "restartable")]
        merge_history: bool,
        /// Keep this account's conversations to itself again, from now on; earlier ones stay in the main home.
        #[arg(long, conflicts_with_all = ["share_history", "restartable"])]
        no_share_history: bool,
        #[arg(last = true)]
        args: Vec<OsString>,
    },
}

#[derive(Subcommand)]
pub enum ResetAction {
    // Cancellable read-only worker for the dashboard. The selected identity is sent via stdin.
    #[command(hide = true)]
    ReadInventory,
    /// Monitor explicitly enabled accounts in this terminal until Ctrl-C.
    Watch {
        /// Evaluate enabled policies once, then exit. Auto policies can redeem one credit per account.
        #[arg(long)]
        once: bool,
    },
}

#[derive(Subcommand)]
pub enum ConfigAction {
    /// Show saved preferences and their defaults.
    List,
    /// Print the registry file containing these preferences.
    Path,
    /// Read codex-bin or default-account.
    Get { key: String },
    /// Set codex-bin or default-account (slot, alias, email or default).
    Set { key: String, value: String },
    /// Restore a preference to its default.
    Unset { key: String },
}

#[derive(Args, Default)]
pub struct Add {
    #[arg(long)]
    pub alias: Option<String>,
    /// Assign an unused positive slot number.
    #[arg(long)]
    pub slot: Option<u32>,
    /// Snapshot a logged-in Codex home instead of the original home.
    #[arg(long, conflicts_with = "login")]
    pub home: Option<PathBuf>,
    /// Create a permanent account home and open Codex's sign-in flow.
    #[arg(long)]
    pub login: bool,
    /// Email expected from the browser login; prompted when omitted.
    #[arg(long, requires = "login", conflicts_with = "any_account")]
    pub email: Option<String>,
    /// Save whichever account the browser signs in to, without asking for its email first.
    #[arg(long, requires = "login")]
    pub any_account: bool,
    #[arg(long, requires = "login")]
    pub device_auth: bool,
    #[arg(long)]
    pub share_history: bool,
    #[command(flatten)]
    pub output: Output,
}

#[derive(Args, Default)]
pub struct Output {
    #[arg(long, global = true)]
    pub json: bool,
}

/// Accept cswap-compatible legacy flag spellings before Codex's argument separator.
pub fn arguments() -> Vec<OsString> {
    let mut args: Vec<_> = std::env::args_os().collect();
    for arg in args.iter_mut().skip(1) {
        if arg == "--" {
            break;
        }
        if arg == "--status" {
            *arg = "status".into();
        } else if arg == "--switch-to" {
            *arg = "switch".into();
        } else if arg == "--upgrade" {
            *arg = "upgrade".into();
        }
    }
    args
}
