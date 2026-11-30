//! Banked resets. Reading a policy or computing a preview never redeems a credit.
use crate::{
    auth,
    cli::Cli,
    fsutil,
    reset_client::{self, Credit, Expiry, Outcome, QuotaWindow, Snapshot},
    store::{Account, Store, require_registered_identity},
};
use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

#[cfg(test)]
mod tests;
mod transaction;
pub(crate) use transaction::{OwnerLock, journal_unresolved};

const EXPIRING_SECONDS: i64 = 3600;
const NEAR_RECOVERY_SECONDS: i64 = 1800;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Off,
    Notify,
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Policy {
    pub mode: Mode,
    pub low: bool,
    pub expiring: bool,
    pub threshold: u8,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            mode: Mode::Off,
            low: true,
            expiring: false,
            threshold: 1,
        }
    }
}

fn owner_key(account: &Account) -> Result<String> {
    auth::owner_key(require_registered_identity(
        account.number,
        &account.identity,
    )?)
}

fn registered_key(store: &Store, account: &Account) -> Result<String> {
    let owner = require_registered_identity(account.number, &account.identity)?;
    let registered = store
        .account_for_identity(owner)?
        .context("reset account was removed")?;
    ensure!(
        registered.number == account.number && registered.home == account.home,
        "account registration changed; reopen the Reset page"
    );
    owner_key(&registered)
}

const POLICY_FILE: &str = "reset-policies.json";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RegistrationPolicy {
    home: PathBuf,
    policy: Policy,
}

// Decode each owner's policy independently so a damaged entry cannot suppress
// notifications or automatic checks for unrelated accounts.
type Policies = BTreeMap<String, serde_json::Value>;

// Use registry.lock for the separate file as well. Older xswap releases
// strictly parse accounts.json and must remain able to share this registry.
fn read_policies(store: &Store) -> Result<Policies> {
    match fsutil::optional_bytes(&store.root.join(POLICY_FILE))? {
        Some(bytes) => serde_json::from_slice(&bytes).context("invalid reset-policies.json"),
        None => Ok(Policies::new()),
    }
}

fn policy_for(policies: &Policies, key: &str, home: &Path) -> Result<Policy> {
    let Some(value) = policies.get(key) else {
        return Ok(Policy::default());
    };
    let entry: RegistrationPolicy =
        serde_json::from_value(value.clone()).context("invalid reset settings for this account")?;
    if entry.home != home {
        return Ok(Policy::default());
    }
    let policy = entry.policy;
    ensure!(
        policy.threshold <= 1,
        "reset threshold must be 0 or 1 percent"
    );
    Ok(policy)
}

pub fn account_settings(cli: &Cli, account: &Account) -> Result<(Policy, bool)> {
    let store = Store::open(cli)?;
    let key = registered_key(&store, account)?;
    let enabled = store.resolve(&account.number.to_string())?.enabled;
    Ok((
        policy_for(&read_policies(&store)?, &key, &account.home)?,
        enabled,
    ))
}

pub fn load_policy(cli: &Cli, account: &Account) -> Result<Policy> {
    Ok(account_settings(cli, account)?.0)
}

// Called by xswap's own account transaction while it still holds the registry
// lock. A registry edited by another program cannot opt a different home in.
pub fn migrated_policies(
    store: &Store,
    old: &Account,
    new: &Account,
) -> Result<Option<(PathBuf, serde_json::Value)>> {
    let Some((prior, current)) = old.identity.as_ref().zip(new.identity.as_ref()) else {
        return Ok(None);
    };
    if !prior.same_owner(current) {
        return Ok(None);
    }
    let old_key = auth::owner_key(prior)?;
    let new_key = auth::owner_key(current)?;
    if old.home == new.home && old_key == new_key {
        return Ok(None);
    }
    let mut policies = match read_policies(store) {
        Err(e) if e.downcast_ref::<serde_json::Error>().is_some() => return Ok(None),
        result => result?,
    };
    let Some(old_value) = policies.remove(&old_key) else {
        return Ok(None);
    };
    let Ok(mut entry) = serde_json::from_value::<RegistrationPolicy>(old_value) else {
        return Ok(None);
    };
    if entry.home != old.home {
        return Ok(None);
    }
    entry.home.clone_from(&new.home);
    policies.insert(new_key, serde_json::to_value(entry)?);
    Ok(Some((
        store.root.join(POLICY_FILE),
        serde_json::to_value(policies)?,
    )))
}

pub(crate) struct JournalMigration {
    pub locks: Vec<OwnerLock>,
    pub copy: Option<(PathBuf, serde_json::Value)>,
}

// A legacy email-only registration may acquire a stable member ID during
// migration. Keep any pending idempotency key and post-redemption quota fence
// visible to the new registration before publishing its new identity.
pub(crate) fn migrated_journal(
    store: &Store,
    old: &Account,
    new: &Account,
) -> Result<Option<JournalMigration>> {
    let Some((prior, current)) = old.identity.as_ref().zip(new.identity.as_ref()) else {
        return Ok(None);
    };
    if !prior.same_owner(current) {
        return Ok(None);
    }
    let from = auth::owner_key(prior)?;
    let to = auth::owner_key(current)?;
    let directory = store.root.join("reset");
    if from == to || !directory.try_exists()? {
        return Ok(None);
    }
    fsutil::private_dir(&directory)?;
    let locks = vec![
        transaction::lock(&directory, &from)?,
        transaction::lock(&directory, &to)?,
    ];
    let dest = directory.join(format!("{to}.json"));
    let copy = if let Some(bytes) = fsutil::optional_bytes(&directory.join(format!("{from}.json")))?
    {
        let previous: serde_json::Value =
            serde_json::from_slice(&bytes).context("invalid previous reset journal")?;
        match fsutil::optional_bytes(&dest)? {
            Some(existing) => {
                let target: serde_json::Value = serde_json::from_slice(&existing)
                    .context("invalid destination reset journal")?;
                ensure!(
                    previous == target,
                    "both account identities have different reset transaction histories; reconcile them before migrating"
                );
                None
            }
            None => Some((dest, previous)),
        }
    } else {
        None
    };
    Ok(Some(JournalMigration { locks, copy }))
}

#[derive(Debug)]
pub struct PolicyConflict {
    pub current: Policy,
}

impl std::fmt::Display for PolicyConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Reset settings changed in another window. Review the current settings before saving.",
        )
    }
}

impl std::error::Error for PolicyConflict {}

pub fn forget_account(store: &Store, account: &Account) -> Result<()> {
    let Some(identity) = account.identity.as_ref().filter(|id| id.has_owner()) else {
        return Ok(());
    };
    let mut policies = match read_policies(store) {
        // A malformed sidecar authorizes no resets. Keep the original file
        // available for repair and allow ordinary account removal to finish.
        Err(e) if e.downcast_ref::<serde_json::Error>().is_some() => return Ok(()),
        result => result?,
    };
    if policies.remove(&auth::owner_key(identity)?).is_some() {
        fsutil::atomic_json(&store.root.join(POLICY_FILE), &policies)?;
    }
    Ok(())
}

/// Revoking a registration and dispatching a credit must never overlap. The
/// caller already owns registry.lock, so only try the owner's transaction lock.
/// A spender waiting to open the registry will retry its checks after we exit.
pub(crate) fn lock_registration_change(
    store: &Store,
    account: &Account,
) -> Result<Option<OwnerLock>> {
    let dir = store.root.join("reset");
    let Some(id) = account.identity.as_ref().filter(|id| id.has_owner()) else {
        return Ok(None);
    };
    if !dir.try_exists()? {
        return Ok(None);
    }
    fsutil::private_dir(&dir)?;
    transaction::lock(&dir, &auth::owner_key(id)?).map(Some)
}

pub fn save_policy(cli: &Cli, account: &Account, expected: &Policy, policy: &Policy) -> Result<()> {
    ensure!(
        policy.threshold <= 1,
        "reset threshold must be 0 or 1 percent"
    );
    // Serialize opting out with an in-flight watch tick or manual redemption.
    // All reset paths take this owner lock before they open a registry.
    let dir = state_directory(cli)?;
    let key = registered_key(&Store::open(cli)?, account)?;
    let _lock = transaction::lock(&dir, &key)?;
    let store = Store::open(cli)?;
    ensure!(
        registered_key(&store, account)? == key,
        "account changed; reopen the Reset page"
    );
    let mut policies = read_policies(&store)?;
    let current = policy_for(&policies, &key, &account.home)?;
    if current != *expected {
        return Err(PolicyConflict { current }.into());
    }
    if current == *policy {
        return Ok(());
    }
    if *policy == Policy::default() {
        if policies.remove(&key).is_none() {
            return Ok(());
        }
    } else {
        policies.insert(
            key,
            serde_json::to_value(RegistrationPolicy {
                home: account.home.clone(),
                policy: *policy,
            })?,
        );
    }
    fsutil::atomic_json(&store.root.join(POLICY_FILE), &policies)
}

#[derive(Debug)]
pub struct Decision {
    pub credit_id: Option<String>,
    pub message: String,
}

impl Decision {
    fn hold(message: impl Into<String>) -> Self {
        Self {
            credit_id: None,
            message: message.into(),
        }
    }
}

fn is_covered(snapshot: &Snapshot, w: &QuotaWindow) -> bool {
    w.duration_minutes
        .is_some_and(|duration| snapshot.covered_durations().contains(&duration))
}

fn eligible_credit(credit: &Credit, now: i64) -> bool {
    !matches!(credit.expiry, Expiry::At(t) if t <= now)
}

fn first_credit(snapshot: &Snapshot, now: i64) -> Option<&Credit> {
    snapshot
        .credits
        .as_deref()?
        .iter()
        .filter(|c| eligible_credit(c, now))
        .min_by_key(|c| match c.expiry {
            Expiry::At(t) => (0, t),
            Expiry::Unknown => (1, 0),
            Expiry::Never => (2, 0),
        })
}

fn considered(snapshot: &Snapshot, threshold: u8) -> impl Iterator<Item = &QuotaWindow> {
    snapshot
        .windows
        .iter()
        .filter(move |w| is_covered(snapshot, w) && w.remaining_percent <= f64::from(threshold))
}

fn expiry_notice(snapshot: &Snapshot, policy: &Policy, now: i64) -> Option<String> {
    if !policy.expiring || snapshot.available_count == Some(0) {
        return None;
    }
    let mut notices = Vec::new();
    for credit in snapshot.credits.iter().flatten() {
        let Expiry::At(epoch) = credit.expiry else {
            continue;
        };
        if epoch <= now || epoch.saturating_sub(now) > EXPIRING_SECONDS {
            continue;
        }
        if let Some(time) = chrono::DateTime::from_timestamp(epoch, 0) {
            let deadline = time.with_timezone(&chrono_tz::America::Los_Angeles);
            notices.push(format!(
                "Credit {} expires within 1h ({}).",
                credit.id.escape_debug(),
                deadline.format("%Y-%m-%d %H:%M %Z")
            ));
        }
    }
    (!notices.is_empty()).then(|| notices.join(" "))
}

fn with_notice(message: String, notice: Option<&str>) -> String {
    match notice {
        Some(n) => format!("{n} {message}"),
        None => message,
    }
}

fn decision_for(snapshot: &Snapshot, policy: &Policy, now: i64, pending: Option<&str>) -> Decision {
    if !policy.low && !policy.expiring {
        return Decision::hold("Both reset rules are off.");
    }
    match snapshot.available_count {
        Some(0) => return Decision::hold("No banked reset credits available."),
        None => return Decision::hold("Reset balance unavailable."),
        _ => (),
    }
    let credit = if let Some(id) = pending {
        let Some(old) = snapshot
            .credits
            .iter()
            .flatten()
            .find(|c| c.id == id && eligible_credit(c, now))
        else {
            return Decision::hold(
                "A previous redemption is unconfirmed. Waiting for its credit details.",
            );
        };
        old
    } else {
        let Some(credit) = first_credit(snapshot, now) else {
            return Decision::hold("No available credit details to select.");
        };
        credit
    };
    let expiring =
        matches!(credit.expiry, Expiry::At(t) if t.saturating_sub(now) <= EXPIRING_SECONDS);
    if !policy.low && !expiring {
        return Decision::hold("Waiting for a credit to be within 1h of expiry.");
    }
    if !snapshot.windows.iter().any(|w| is_covered(snapshot, w)) {
        return Decision::hold("No supported main allowance reported for automatic use.");
    }
    let mut low = considered(snapshot, policy.threshold).peekable();
    if low.peek().is_none() {
        return Decision::hold(format!(
            "Keep credit until a covered allowance has ≤{}% left.",
            policy.threshold
        ));
    }
    let Some(window) = low.find(|w| {
        w.resets_at
            .is_some_and(|t| t.saturating_sub(now) > NEAR_RECOVERY_SECONDS)
    }) else {
        return Decision::hold(
            if considered(snapshot, policy.threshold).any(|w| w.resets_at.is_none()) {
                "Keep credit. Natural recovery time is unavailable."
            } else {
                "Keep credit. Natural recovery is due or within 30m."
            },
        );
    };
    let label = if window.duration_minutes == Some(10080) {
        "weekly"
    } else {
        "5h"
    };
    Decision {
        credit_id: Some(credit.id.clone()),
        message: if pending.is_some() {
            format!(
                "{label} has {}% left. Would retry credit {} with its original request ID.",
                window.remaining_percent,
                credit.id.escape_debug()
            )
        } else {
            format!(
                "{label} has {}% left. Would use one credit.",
                window.remaining_percent
            )
        },
    }
}

pub struct PreviewContext {
    journal: transaction::Journal,
}

pub fn preview_context(cli: &Cli, account: &Account) -> Result<PreviewContext> {
    let root = data_root(cli)?;
    ensure!(
        root.join("accounts.json").try_exists()?,
        "account registry no longer exists"
    );
    let key = registered_key(&Store::open(cli)?, account)?;
    let dir = root.join("reset");
    if dir.try_exists()? {
        fsutil::private_dir(&dir)?;
    }
    Ok(PreviewContext {
        journal: transaction::Journal::load(&dir, &key)?,
    })
}

impl PreviewContext {
    /// Retire stale evidence in a private copy. Opening or repainting the TUI
    /// preview cannot change the saved transaction or the next watch decision.
    pub fn preview(&self, snapshot: &Snapshot, policy: &Policy, now: i64) -> Decision {
        let mut decision = self.journal.preview(snapshot, policy, now);
        decision.message = with_notice(
            decision.message,
            expiry_notice(snapshot, policy, now).as_deref(),
        );
        decision
    }
}

#[cfg(test)]
fn preview(snapshot: &Snapshot, policy: &Policy, now: i64) -> Decision {
    let mut d = decision_for(snapshot, policy, now, None);
    d.message = with_notice(d.message, expiry_notice(snapshot, policy, now).as_deref());
    d
}

fn data_root(cli: &Cli) -> Result<PathBuf> {
    match &cli.data_dir {
        Some(path) => Ok(path.clone()),
        None => fsutil::default_data_dir(&fsutil::user_home()?),
    }
}

fn state_directory(cli: &Cli) -> Result<PathBuf> {
    let root = data_root(cli)?;
    fsutil::private_dir(&root)?;
    let dir = root.join("reset");
    fsutil::private_dir(&dir)?;
    Ok(dir)
}

#[derive(Default, Serialize, Deserialize)]
pub struct WatchStatus {
    #[serde(skip)]
    pub running: bool,
    pub last_check: Option<i64>,
    pub decisions: BTreeMap<String, String>,
    #[serde(default)]
    pub slots: BTreeMap<String, u32>,
    #[serde(default)]
    pub warning: Option<String>,
}

pub fn watch_status(cli: &Cli) -> Result<WatchStatus> {
    let dir = data_root(cli)?.join("reset");
    if !dir.try_exists()? {
        return Ok(WatchStatus::default());
    }
    fsutil::private_dir(&dir)?;
    let path = dir.join("watch.lock");
    let running = if path.try_exists()? {
        match fsutil::lock(&path, false, false) {
            Ok(_) => false,
            Err(e) if fsutil::contended(&e) => true,
            Err(e) => return Err(e),
        }
    } else {
        false
    };
    let mut status = match fsutil::optional_bytes(&dir.join("last-check.json"))? {
        Some(bytes) => serde_json::from_slice::<WatchStatus>(&bytes)?,
        None => WatchStatus::default(),
    };
    status.running = running;
    Ok(status)
}

// Relative reset times can differ slightly between two consecutive reads.
// Treat them as the same period when identifying a still-depleted window.
fn same_recovery(old: Option<i64>, new: Option<i64>) -> bool {
    match (old, new) {
        (Some(a), Some(b)) => a.abs_diff(b) <= 120,
        (a, b) => a == b,
    }
}

// The journal captures the starting windows before dispatch. A refill or
// new period calls for a new decision. Further ordinary spend is fine.
fn same_windows(old: &Snapshot, new: &Snapshot) -> bool {
    let supported = old.windows.iter().any(|w| is_covered(old, w));
    let relevant = |s: &Snapshot, w: &QuotaWindow| !supported || is_covered(s, w);
    let mut fresh = new.windows.iter().filter(|w| relevant(new, w));
    old.plan == new.plan
        && old.windows.iter().filter(|w| relevant(old, w)).all(|a| {
            fresh.next().is_some_and(|b| {
                a.duration_minutes == b.duration_minutes
                    && same_recovery(a.resets_at, b.resets_at)
                    && b.remaining_percent <= a.remaining_percent
            })
        })
        && fresh.next().is_none()
}

pub fn redeem(cli: &Cli, account: &Account, credit_id: &str) -> Result<String> {
    let dir = state_directory(cli)?;
    let key = registered_key(&Store::open(cli)?, account)?;
    let _lock = transaction::lock(&dir, &key)?;
    let snapshot = reset_client::read(cli, account)?;
    snapshot.require_credit_details()?;
    let mut journal = transaction::Journal::load(&dir, &key)?;
    let now = Utc::now().timestamp();
    journal.reconcile(&snapshot, now)?;
    ensure!(
        snapshot.available_count.is_some_and(|n| n > 0)
            && snapshot
                .credits
                .iter()
                .flatten()
                .any(|c| c.id == credit_id && eligible_credit(c, now)),
        "selected credit is no longer available; refresh the Reset page"
    );
    journal.attempt(
        credit_id,
        &snapshot,
        now,
        None,
        |id, request, before_post| {
            reset_client::consume_if(
                cli,
                account,
                id,
                request,
                |fresh| {
                    same_windows(&snapshot, fresh)
                        && fresh.available_count.is_some_and(|n| n > 0)
                        && fresh
                            .credits
                            .iter()
                            .flatten()
                            .any(|c| c.id == id && eligible_credit(c, Utc::now().timestamp()))
                },
                |_, saved| Ok(saved.home == account.home && owner_key(saved)? == key),
                before_post,
            )
        },
    )
}

fn watch_account(cli: &Cli, dir: &Path, account: &Account) -> Result<Option<String>> {
    let key = registered_key(&Store::open(cli)?, account)?;
    let _lock = transaction::lock(dir, &key)?;
    let policy = load_policy(cli, account)?;
    if policy.mode == Mode::Off {
        return Ok(None);
    }
    let snapshot = reset_client::read(cli, account)?;
    if (policy.low || policy.expiring) && snapshot.available_count != Some(0) {
        snapshot.require_credit_details()?;
    }
    let now = Utc::now().timestamp();
    let notice = expiry_notice(&snapshot, &policy, now);
    let mut journal = transaction::Journal::load(dir, &key)?;
    if policy.mode == Mode::Notify {
        let decision = journal.preview(&snapshot, &policy, now);
        return Ok(Some(with_notice(
            format!("Notify only · {}", decision.message),
            notice.as_deref(),
        )));
    }
    journal.reconcile(&snapshot, now)?;
    let pending = journal.pending_id().map(str::to_owned);
    let decision = decision_for(&snapshot, &policy, now, pending.as_deref());
    let Some(id) = decision.credit_id else {
        return Ok(Some(with_notice(decision.message, notice.as_deref())));
    };
    let result = journal.attempt(
        &id,
        &snapshot,
        now,
        Some(policy.threshold),
        |id, request, before_post| {
            reset_client::consume_if(
                cli,
                account,
                id,
                request,
                |fresh| {
                    same_windows(&snapshot, fresh)
                        && decision_for(fresh, &policy, Utc::now().timestamp(), pending.as_deref())
                            .credit_id
                            .as_deref()
                            == Some(id)
                },
                |store, saved| {
                    Ok(saved.home == account.home
                        && owner_key(saved)? == key
                        && policy_for(&read_policies(store)?, &key, &saved.home)? == policy)
                },
                before_post,
            )
        },
    );
    match result {
        Ok(message) => Ok(Some(with_notice(message, notice.as_deref()))),
        Err(e) => Err(if let Some(n) = notice {
            e.context(n)
        } else {
            e
        }),
    }
}

fn accounts_to_watch(cli: &Cli) -> Result<Vec<Account>> {
    let store = Store::open(cli)?;
    let policies = read_policies(&store)?;
    let mut accounts = vec![];
    for account in &store.data.accounts {
        if account.enabled
            && account.identity.as_ref().is_some_and(|id| id.has_owner())
            // Include a registration with a malformed policy so its individual
            // check reports the error without aborting the rest of the roster.
            && !policy_for(&policies, &owner_key(account)?, &account.home)
                .is_ok_and(|p| p.mode == Mode::Off)
        {
            accounts.push(account.clone());
        }
    }
    Ok(accounts)
}

pub fn watch(cli: &Cli, once: bool) -> Result<()> {
    let dir = state_directory(cli)?;
    let _watch = fsutil::lock(&dir.join("watch.lock"), true, false).map_err(|e| {
        if fsutil::contended(&e) {
            anyhow::anyhow!("a reset watcher is already running")
        } else {
            e
        }
    })?;
    if std::env::var_os("XSWAP_RESET_WATCH_UI_PIPE").as_deref() == Some(std::ffi::OsStr::new("1")) {
        // The TUI owns the write end. Even if that parent crashes, an EOF
        // releases the watch lease and prevents the UI's monitor outliving it.
        std::thread::spawn(|| {
            let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
            std::process::exit(0);
        });
    }
    let mut previous: Option<WatchStatus> = None;
    if !once {
        println!("Reset watcher running in this terminal. Ctrl-C to stop.");
    }
    loop {
        let accounts = match accounts_to_watch(cli) {
            Ok(accounts) => accounts,
            Err(e) if !once && fsutil::contended(&e) => {
                let status = previous.get_or_insert_with(WatchStatus::default);
                if status.warning.is_none() {
                    let message = "Registry busy. Retrying this check in 5s.";
                    eprintln!("{message}");
                    status.warning = Some(message.into());
                    fsutil::atomic_json(&dir.join("last-check.json"), status)?;
                }
                std::thread::sleep(Duration::from_secs(5));
                continue;
            }
            Err(e) => return Err(e),
        };
        let mut slots = BTreeMap::new();
        let mut current = BTreeMap::new();
        let mut failed = false;
        if accounts.is_empty()
            && !previous
                .as_ref()
                .is_some_and(|s| s.decisions.is_empty() && s.warning.is_none())
        {
            println!("No account has an enabled reset policy.");
        }
        for account in accounts {
            let message = match watch_account(cli, &dir, &account) {
                Ok(Some(message)) => message,
                Ok(None) => continue,
                Err(e) => {
                    failed = true;
                    format!("Reset check failed: {e:#}")
                }
            };
            let key = owner_key(&account)?;
            if previous.as_ref().and_then(|v| v.decisions.get(&key)) != Some(&message) {
                println!("Slot {} · {}", account.number, message.escape_debug());
            }
            slots.insert(key.clone(), account.number);
            current.insert(key, message);
        }
        let status = WatchStatus {
            running: true,
            last_check: Some(Utc::now().timestamp()),
            decisions: current,
            slots,
            warning: None,
        };
        fsutil::atomic_json(&dir.join("last-check.json"), &status)?;
        if once {
            if failed {
                bail!("one or more reset checks failed");
            }
            return Ok(());
        }
        previous = Some(status);
        std::thread::sleep(Duration::from_secs(60));
    }
}
