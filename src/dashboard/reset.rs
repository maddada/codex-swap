//! Reset inventory, decision preview and explicit controls for one saved account.
use super::{
    layout::{Frame, Ink, Target, label},
    reset_time::deadline_time,
};
use crate::{
    cli::{Action, Cli},
    dashboard_usage::Quotas,
    reset::{self, Mode, Policy},
    reset_client::{Credit, Expiry, Snapshot},
    store::Account,
    usage_model::WindowTiming,
};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind},
    terminal,
};
use std::{
    collections::VecDeque,
    io::{self, Read, Seek, Write},
    process::{Child, ChildStdout, Command, Stdio},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

fn expiry(credit: &Credit, now: i64) -> String {
    match credit.expiry {
        Expiry::At(at) => deadline_time(at, now, true).map(|t| t.label),
        Expiry::Never => Some("No expiration".into()),
        Expiry::Unknown => None,
    }
    .unwrap_or_else(|| "Expiration unknown".into())
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Off => "Off",
        Mode::Notify => "Notify only",
        Mode::Auto => "Auto-redeem",
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Panel {
    Overview,
    Activity,
    Credits,
    Settings,
    ConfirmUse(String),
    ConfirmAuto,
    ConfirmWatch,
}

#[derive(Clone, PartialEq, Eq)]
enum Choice {
    Back,
    Activity,
    Credits,
    Review(String),
    Redeem(String),
    Refresh,
    Settings,
    Mode,
    Low,
    Expiring,
    Threshold,
    Save,
    Apply,
    Start,
    StartConfirmed,
    Stop,
}

struct Button(String, Choice);

fn button(text: impl Into<String>, choice: Choice) -> Button {
    Button(text.into(), choice)
}

struct PageMonitor {
    child: Child,
    error: std::fs::File,
}

fn reset_command(cli: &Cli) -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    if let Some(root) = &cli.data_dir {
        command.arg("--data-dir").arg(root);
    }
    if let Some(home) = &cli.codex_home {
        command.arg("--codex-home").arg(home);
    }
    if let Some(bin) = &cli.codex_bin {
        command.arg("--codex-bin").arg(bin);
    }
    command.arg("reset");
    Ok(command)
}

// Unlike a confirmed redemption, a read may be cancelled at any time. Reaping
// the worker before returning to the roster also releases its account lease.
struct InventoryReader(Child);

impl InventoryReader {
    fn start(cli: &Cli, account: &Account) -> Result<(Self, ChildStdout)> {
        let mut child = Self(
            reset_command(cli)?
                .arg("read-inventory")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?,
        );
        serde_json::to_writer(
            child.0.stdin.take().context("inventory reader input")?,
            account,
        )?;
        let output = child.0.stdout.take().context("inventory reader output")?;
        Ok((child, output))
    }
}

impl Drop for InventoryReader {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl PageMonitor {
    fn start(cli: &Cli) -> Result<Self> {
        let error = tempfile::tempfile()?;
        let child = reset_command(cli)?
            .arg("watch")
            .env("XSWAP_RESET_WATCH_UI_PIPE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(error.try_clone()?)
            .spawn()
            .context("Could not start reset monitor")?;
        Ok(Self { child, error })
    }

    fn exit_message(&mut self) -> io::Result<Option<String>> {
        let Some(status) = self.child.try_wait()? else {
            return Ok(None);
        };
        self.error.rewind()?;
        let mut text = String::new();
        (&self.error).take(8192).read_to_string(&mut text)?;
        Ok(Some(format!("Monitor stopped ({status}) {}", text.trim())))
    }
}

impl Drop for PageMonitor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Inventory {
    snapshot: Snapshot,
    context: Result<reset::PreviewContext>,
}

enum Reply {
    Read(Result<Box<Inventory>>),
    Redeemed(Result<String>),
}

struct View {
    panel: Panel,
    policy: Option<Policy>,
    draft: Policy,
    account_enabled: bool,
    settings_reader: Option<mpsc::Receiver<Result<(Policy, bool)>>>,
    settings_error: Option<String>,
    inventory: Option<Box<Inventory>>,
    reader: Option<mpsc::Receiver<Reply>>,
    inventory_reader: Option<InventoryReader>,
    refresh_after_check: bool,
    redeeming: bool,
    message: String,
    monitor: Option<PageMonitor>,
    status: reset::WatchStatus,
    activity: VecDeque<(Option<String>, String)>,
    unread: usize,
    checked: Option<Instant>,
}

impl View {
    fn new(account: &Account) -> Self {
        Self {
            draft: Policy::default(),
            policy: None,
            account_enabled: account.enabled,
            settings_reader: None,
            settings_error: None,
            panel: Panel::Overview,
            inventory: None,
            reader: None,
            inventory_reader: None,
            refresh_after_check: false,
            redeeming: false,
            message: String::new(),
            monitor: None,
            status: reset::WatchStatus::default(),
            activity: VecDeque::new(),
            unread: 0,
            checked: None,
        }
    }

    fn snapshot(&self) -> Option<&Snapshot> {
        self.inventory.as_ref().map(|r| &r.snapshot)
    }

    fn spendable_credits(&self, now: i64) -> impl Iterator<Item = (usize, &Credit)> {
        self.snapshot()
            .filter(|s| {
                self.account_enabled
                    && self.settings_error.is_none()
                    && s.available_count.is_some_and(|count| count > 0)
            })
            .and_then(|s| s.credits.as_deref())
            .unwrap_or_default()
            .iter()
            .enumerate()
            .filter(move |(_, c)| !matches!(c.expiry, Expiry::At(at) if at <= now))
    }

    fn observe_monitor(&mut self, status: reset::WatchStatus) {
        let time = status
            .last_check
            .and_then(|t| DateTime::from_timestamp(t, 0))
            .map(|t| {
                t.with_timezone(&chrono_tz::America::Los_Angeles)
                    .format("%m-%d %H:%M %Z · ")
                    .to_string()
            })
            .unwrap_or_default();
        let mut updates = Vec::new();
        for (owner, message) in &status.decisions {
            let slot = status.slots.get(owner);
            if self.status.decisions.get(owner) != Some(message)
                || self.status.slots.get(owner) != slot
            {
                let name = slot.map_or_else(|| "Monitored account".into(), |n| format!("Slot {n}"));
                updates.push((
                    Some(owner.clone()),
                    format!("{time}{name} · {}", label(message)),
                ));
            }
        }
        if let Some(warning) = &status.warning {
            if self.status.warning.as_ref() != Some(warning) {
                updates.push((None, format!("{time}Monitor · {}", label(warning))));
            }
        }
        if self.panel != Panel::Activity {
            self.unread = (self.unread + updates.len()).min(64);
        }
        for update in updates {
            self.activity.push_front(update);
        }
        self.activity.truncate(64);
        self.status = status;
    }

    fn request(&mut self, cli: &Arc<Cli>, account: &Account, credit: Option<String>) {
        if self.reader.is_some() {
            return;
        }
        self.redeeming = credit.is_some();
        let (tx, rx) = mpsc::channel();
        let cli = cli.clone();
        let account = account.clone();
        if let Some(id) = credit {
            std::thread::spawn(move || {
                let _ = tx.send(Reply::Redeemed(reset::redeem(&cli, &account, &id)));
            });
        } else {
            self.inventory = None;
            let (reader, output) = match InventoryReader::start(&cli, &account) {
                Ok(started) => started,
                Err(e) => {
                    self.message = format!("Could not start reset inventory reader · {e:#}");
                    return;
                }
            };
            self.inventory_reader = Some(reader);
            std::thread::spawn(move || {
                let result = (|| -> Result<_> {
                    let snapshot: Result<Snapshot, String> =
                        serde_json::from_reader(io::BufReader::new(output))
                            .context("reset inventory reader returned no valid reply")?;
                    Ok(Box::new(Inventory {
                        snapshot: snapshot.map_err(anyhow::Error::msg)?,
                        context: reset::preview_context(&cli, &account),
                    }))
                })();
                let _ = tx.send(Reply::Read(result));
            });
        }
        self.reader = Some(rx);
    }

    fn poll(&mut self, cli: &Arc<Cli>, account: &Account) {
        if let Some(reader) = &self.settings_reader {
            let result = match reader.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err(anyhow::anyhow!("Settings reader stopped")))
                }
            };
            if let Some(result) = result {
                self.settings_reader = None;
                match result {
                    Ok((policy, enabled)) => {
                        self.policy = Some(policy);
                        self.account_enabled = enabled;
                        self.settings_error = None;
                    }
                    Err(e) => {
                        self.policy = None;
                        self.settings_error =
                            Some(format!("Could not read current settings · {e:#}"));
                    }
                }
            }
        }
        if let Some(rx) = &self.reader {
            use mpsc::TryRecvError;
            match rx.try_recv() {
                Err(TryRecvError::Empty) => {}
                reply => {
                    self.reader = None;
                    self.inventory_reader = None;
                    self.redeeming = false;
                    match reply {
                        Ok(Reply::Read(Ok(inventory))) => self.inventory = Some(inventory),
                        Ok(Reply::Read(Err(e))) => self.message = format!("Reading failed · {e:#}"),
                        Ok(Reply::Redeemed(result)) => {
                            self.message = result.unwrap_or_else(|e| format!("Redemption · {e:#}"));
                            self.request(cli, account, None);
                        }
                        Err(_) => self.message = "Reset worker stopped. Refresh to retry.".into(),
                    }
                }
            }
        }
        if self.refresh_after_check && self.reader.is_none() && self.panel == Panel::Overview {
            self.refresh_after_check = false;
            self.request(cli, account, None);
        }
        if self
            .checked
            .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
        {
            return;
        }
        let initial = self.checked.is_none() && self.monitor.is_none();
        self.checked = Some(Instant::now());
        if !matches!(self.panel, Panel::Settings | Panel::ConfirmAuto)
            && self.settings_reader.is_none()
        {
            // Keep the displayed mode in sync with other TUI instances without
            // blocking input on a busy registry lock. Settings keeps its edit base.
            let (tx, rx) = mpsc::channel();
            let cli = cli.clone();
            let account = account.clone();
            self.settings_reader = Some(rx);
            std::thread::spawn(move || {
                let _ = tx.send(reset::account_settings(&cli, &account));
            });
        }
        if let Some(monitor) = &mut self.monitor {
            if let Ok(Some(message)) = monitor.exit_message() {
                self.message = message;
                self.monitor = None;
            }
        }
        match reset::watch_status(cli) {
            Ok(status) => {
                if !initial
                    && status.last_check.is_some()
                    && (self.status.last_check != status.last_check
                        || self.status.decisions != status.decisions)
                    && account
                        .identity
                        .as_ref()
                        .and_then(|id| crate::auth::owner_key(id).ok())
                        .is_some_and(|key| status.decisions.contains_key(&key))
                {
                    // A watch --once may finish between polls. Refresh as soon
                    // as any in-flight read or credit confirmation is finished.
                    self.refresh_after_check = true;
                }
                self.observe_monitor(status);
            }
            Err(e) => self.message = format!("Monitor status unavailable · {e:#}"),
        }
    }

    fn buttons(&self, offline: bool, now: i64) -> Vec<Button> {
        if offline || self.redeeming {
            return vec![button("Back", Choice::Back)];
        }
        match &self.panel {
            Panel::Overview => {
                let mut items = vec![];
                if self.spendable_credits(now).next().is_some() {
                    items.push(button("Choose a reset credit...", Choice::Credits));
                }
                if self.policy.is_some() {
                    items.push(button("Automatic reset settings...", Choice::Settings));
                }
                if self.monitor.is_some() {
                    items.push(button("Stop this page's monitor", Choice::Stop));
                } else if !self.status.running {
                    items.push(button("Start monitor here...", Choice::Start));
                }
                if !self.activity.is_empty() {
                    let text = if self.unread == 0 {
                        "Monitor activity...".into()
                    } else {
                        format!("Monitor activity... ({} new)", self.unread)
                    };
                    items.push(button(text, Choice::Activity));
                }
                items.push(button("Refresh", Choice::Refresh));
                items.push(button("Back", Choice::Back));
                items
            }
            Panel::Credits => {
                let mut buttons: Vec<_> = self
                    .spendable_credits(now)
                    .map(|(i, c)| {
                        button(
                            format!("{}   {}", i + 1, expiry(c, now)),
                            Choice::Review(c.id.clone()),
                        )
                    })
                    .collect();
                buttons.push(button("Back", Choice::Back));
                buttons
            }
            Panel::Activity => vec![button("Back", Choice::Back)],
            Panel::Settings => {
                let check = |b| if b { "[x]" } else { "[ ]" };
                vec![
                    button(
                        format!("Mode   {}", mode_name(self.draft.mode)),
                        Choice::Mode,
                    ),
                    button(
                        format!("{} Nearly empty quota", check(self.draft.low)),
                        Choice::Low,
                    ),
                    button(
                        format!("{} Credit expires within 1h", check(self.draft.expiring)),
                        Choice::Expiring,
                    ),
                    button(
                        format!("Remaining quota threshold   {}%", self.draft.threshold),
                        Choice::Threshold,
                    ),
                    button("Save settings", Choice::Save),
                    button("Back", Choice::Back),
                ]
            }
            Panel::ConfirmUse(id) => {
                let mut buttons = vec![button("Cancel", Choice::Back)];
                if self.spendable_credits(now).any(|(_, c)| c.id == *id) {
                    buttons.push(button("Use 1 reset credit", Choice::Redeem(id.clone())));
                }
                buttons
            }
            Panel::ConfirmAuto => vec![
                button("Cancel", Choice::Back),
                button("Allow automatic redemption", Choice::Apply),
            ],
            Panel::ConfirmWatch => vec![
                button("Cancel", Choice::Back),
                button("Start monitor", Choice::StartConfirmed),
            ],
        }
    }

    fn back(&mut self) -> bool {
        self.panel = match self.panel {
            Panel::Overview => return false,
            Panel::ConfirmAuto => Panel::Settings,
            Panel::ConfirmUse(_) => Panel::Credits,
            _ => Panel::Overview,
        };
        true
    }

    fn activate(&mut self, choice: Choice, cli: &Arc<Cli>, account: &Account) -> Result<bool> {
        match choice {
            Choice::Back => return Ok(self.back()),
            Choice::Activity => {
                self.unread = 0;
                self.panel = Panel::Activity;
            }
            Choice::Refresh => {
                if self.reader.is_none() {
                    self.message.clear();
                    self.checked = None;
                    self.request(cli, account, None);
                }
            }
            Choice::Credits => self.panel = Panel::Credits,
            Choice::Review(id) => self.panel = Panel::ConfirmUse(id),
            Choice::Redeem(id) => {
                self.panel = Panel::Overview;
                self.message.clear();
                self.request(cli, account, Some(id));
            }
            Choice::Settings => {
                self.settings_reader = None;
                self.draft = self.policy.context("Current policy unavailable")?;
                self.message.clear();
                self.panel = Panel::Settings;
            }
            Choice::Mode => {
                self.draft.mode = match self.draft.mode {
                    Mode::Off => Mode::Notify,
                    Mode::Notify => Mode::Auto,
                    Mode::Auto => Mode::Off,
                };
            }
            Choice::Low => self.draft.low = !self.draft.low,
            Choice::Expiring => self.draft.expiring = !self.draft.expiring,
            Choice::Threshold => self.draft.threshold = u8::from(self.draft.threshold == 0),
            Choice::Save
                if self.draft.mode == Mode::Auto && self.policy.is_none_or(|p| p != self.draft) =>
            {
                self.panel = Panel::ConfirmAuto;
            }
            Choice::Save | Choice::Apply => {
                let expected = self
                    .policy
                    .context("Reopen settings to read the current policy")?;
                reset::save_policy(cli, account, &expected, &self.draft)?;
                self.policy = Some(self.draft);
                self.message = "Settings saved.".into();
                self.panel = Panel::Overview;
            }
            Choice::Start => self.panel = Panel::ConfirmWatch,
            Choice::StartConfirmed => {
                self.monitor = Some(PageMonitor::start(cli)?);
                self.panel = Panel::Overview;
                self.checked = None;
            }
            Choice::Stop => {
                self.monitor = None;
                self.checked = None;
                self.message = "Page monitor stopped.".into();
            }
        }
        Ok(true)
    }
}

fn title(panel: &Panel, account: &Account) -> String {
    let name = account
        .alias
        .as_deref()
        .or_else(|| account.identity.as_ref()?.email.as_deref())
        .unwrap_or("account");
    let page = match panel {
        Panel::Overview => "Reset",
        Panel::Activity => return "Reset monitor · all configured accounts".into(),
        Panel::Credits => "Choose a reset credit",
        Panel::Settings => "Automatic reset settings",
        Panel::ConfirmUse(_) => "Use this credit?",
        Panel::ConfirmAuto => "Enable automatic redemption?",
        Panel::ConfirmWatch => "Start the reset monitor?",
    };
    format!("{page}   ·   #{} {}", account.number, label(name))
}

fn add_snapshot(frame: &mut Frame, inventory: &Inventory, policy: Option<Policy>, now: i64) {
    let snapshot = &inventory.snapshot;
    let count = snapshot
        .available_count
        .map_or_else(|| "unknown".into(), |n| n.to_string());
    frame.line(
        None,
        2,
        Ink::Strong,
        &format!("Reset credits available   {count}"),
    );
    match (&inventory.context, policy) {
        (Ok(context), Some(policy)) if snapshot.detail_error.is_none() => {
            let decision = context.preview(snapshot, &policy, now);
            let prefix = if policy.mode == Mode::Auto {
                "Preview"
            } else {
                "Preview if set to Auto"
            };
            frame.line(
                None,
                2,
                Ink::Accent,
                &format!("{prefix}   {}", label(&decision.message)),
            );
        }
        (Err(e), _) => frame.line(
            None,
            2,
            Ink::Warn,
            &format!("Preview unavailable · {}", label(&format!("{e:#}"))),
        ),
        _ => {}
    }
    for w in &snapshot.windows {
        let timing = WindowTiming {
            scope: "codex".into(),
            kind: "Core".into(),
            window_seconds: w.duration_minutes.and_then(|m| m.checked_mul(60)),
            resets_at_epoch_seconds: w.resets_at,
            resets_at: None,
            reset_after_seconds: None,
        };
        frame.window_row(0, &timing, Some(w.remaining_percent), Some(now));
    }
    if let Some(credits) = &snapshot.credits {
        for (index, credit) in credits.iter().enumerate() {
            frame.line(
                None,
                2,
                Ink::Main,
                &format!("Credit {}   {}", index + 1, expiry(credit, now)),
            );
        }
        if snapshot
            .available_count
            .is_some_and(|n| n > credits.len() as u64)
        {
            frame.line(
                None,
                2,
                Ink::Muted,
                "Some credit details were not supplied.",
            );
        }
    } else if snapshot.detail_error.is_none() && snapshot.available_count != Some(0) {
        frame.line(
            None,
            2,
            Ink::Muted,
            "Credit expiration details unavailable.",
        );
    }
    if let Some(error) = &snapshot.detail_error {
        frame.line(None, 2, Ink::Warn, &label(error));
    }
}

impl View {
    fn frame(
        &self,
        width: u16,
        height: u16,
        buttons: usize,
        account: &Account,
        quotas: &Quotas,
        now: i64,
    ) -> Frame {
        let mut frame = Frame::reset_panel(width, height, buttons);
        if !frame.fits() {
            return frame;
        }
        if quotas.offline() {
            frame.line(None, 2, Ink::Accent, "Saved snapshot · read-only");
            let report = quotas.get(account.number);
            if let Some(usage) = report.and_then(|r| r.usage.as_ref()) {
                let count = usage
                    .reset_credits_available
                    .map_or_else(|| "unknown".into(), |n| n.to_string());
                frame.line(
                    None,
                    2,
                    Ink::Strong,
                    &format!("Reset credits available   {count}"),
                );
                let as_of = report
                    .and_then(|r| DateTime::parse_from_rfc3339(&r.fetched_at).ok())
                    .map(|t| t.timestamp());
                if let Some(expiry) = usage
                    .next_known_credit_expiry_epoch_seconds
                    .zip(as_of)
                    .and_then(|(at, captured)| deadline_time(at, captured, true))
                {
                    frame.line(
                        None,
                        2,
                        Ink::Accent,
                        &format!("Earliest known credit · {}", expiry.label),
                    );
                }
                for window in &usage.windows {
                    frame.window_row(0, &window.timing, Some(window.remaining_percent), as_of);
                }
            } else {
                frame.line(
                    None,
                    2,
                    Ink::Warn,
                    "No verified quota reading for this account.",
                );
            }
            frame.line(
                None,
                2,
                Ink::Muted,
                "Open the live dashboard for individual credits and reset controls.",
            );
            return frame;
        }
        if !self.message.is_empty() {
            frame.line(None, 2, Ink::Warn, &label(&self.message));
        }
        if let Some(error) = &self.settings_error {
            frame.line(None, 2, Ink::Warn, &label(error));
        }
        match &self.panel {
            Panel::Overview => {
                let mode = self.policy.map_or("unknown", |p| mode_name(p.mode));
                let watch = if self.monitor.is_some() {
                    "running here"
                } else if self.status.running {
                    "running externally"
                } else {
                    "stopped"
                };
                frame.line(
                    None,
                    2,
                    Ink::Muted,
                    &format!("Mode   {mode}     Monitor   {watch}"),
                );
                if !self.account_enabled {
                    frame.line(
                        None,
                        2,
                        Ink::Muted,
                        "Account disabled · enable it to use reset credits.",
                    );
                }
                if self.redeeming {
                    frame.line(None, 2, Ink::Warn, "Using the confirmed credit…");
                } else if self.reader.is_some() {
                    frame.line(None, 2, Ink::Muted, "Reading reset credits…");
                }
                if let Some(inventory) = &self.inventory {
                    add_snapshot(
                        &mut frame,
                        inventory,
                        self.policy.filter(|_| self.account_enabled),
                        now,
                    );
                }
                if let Some(t) = self
                    .status
                    .last_check
                    .and_then(|t| DateTime::from_timestamp(t, 0))
                {
                    frame.line(
                        None,
                        2,
                        Ink::Muted,
                        &format!(
                            "Monitor last checked {}",
                            t.with_timezone(&chrono_tz::America::Los_Angeles)
                                .format("%m-%d %H:%M %Z")
                        ),
                    );
                }
                if let Some((_, msg)) = self.activity.front() {
                    frame.line(None, 2, Ink::Muted, msg);
                }
            }
            Panel::Activity => {
                for (_, message) in &self.activity {
                    frame.line(None, 2, Ink::Main, message);
                }
                // No account loses its most recent result when other accounts
                // fill the bounded list of changes observed during this visit.
                for (owner, message) in &self.status.decisions {
                    if !self
                        .activity
                        .iter()
                        .any(|(key, _)| key.as_ref() == Some(owner))
                    {
                        let name = self
                            .status
                            .slots
                            .get(owner)
                            .map_or_else(|| "Monitored account".into(), |n| format!("Slot {n}"));
                        frame.line(None, 2, Ink::Main, &format!("{name} · {}", label(message)));
                    }
                }
            }
            Panel::Credits => {
                frame.line(
                    None,
                    2,
                    Ink::Muted,
                    "Select a credit to review its expiration before using it.",
                );
            }
            Panel::Settings => {
                frame.line(
                    None,
                    2,
                    Ink::Muted,
                    "Select a value to change it. Save applies these settings to this account.",
                );
                frame.line(None, 2, Ink::Main, "Both rules use the selected threshold. When natural quota recovery is within 30m, the monitor waits.");
                frame.line(
                    None,
                    2,
                    Ink::Muted,
                    "Start the monitor here or run xswap reset watch in another terminal.",
                );
            }
            Panel::ConfirmUse(id) => {
                if !self.account_enabled {
                    frame.line(
                        None,
                        2,
                        Ink::Warn,
                        "Account disabled · enable it to use this credit.",
                    );
                }
                if let Some(owner) = account.identity.as_ref() {
                    frame.line(
                        None,
                        2,
                        Ink::Muted,
                        &format!(
                            "{}   ·   Workspace {}",
                            label(owner.email.as_deref().unwrap_or("Account")),
                            label(&owner.account_id)
                        ),
                    );
                }
                if let Some((i, c)) = self
                    .snapshot()
                    .and_then(|s| s.credits.as_ref())
                    .and_then(|v| v.iter().enumerate().find(|(_, c)| &c.id == id))
                {
                    frame.line(
                        None,
                        2,
                        Ink::Strong,
                        &format!("Credit {}   {}", i + 1, expiry(c, now)),
                    );
                }
                frame.line(
                    None,
                    2,
                    Ink::Warn,
                    "Redeem this credit now to refill eligible quota windows on this account?",
                );
            }
            Panel::ConfirmAuto => {
                frame.line(None, 2, Ink::Warn, &format!("A running monitor may spend a credit when remaining quota is at or below {}%.", self.draft.threshold));
                frame.line(
                    None,
                    2,
                    Ink::Muted,
                    "Start the monitor separately when you want it to run.",
                );
            }
            Panel::ConfirmWatch => {
                frame.line(
                    None,
                    2,
                    Ink::Strong,
                    "Monitor all configured accounts while this page is open.",
                );
                frame.line(None, 2, Ink::Warn, "Accounts set to Auto-redeem may spend a credit. Leaving this account page stops this monitor.");
                frame.line(None, 2, Ink::Muted, "For monitoring after closing the TUI, run xswap reset watch in another terminal.");
            }
        }
        frame
    }
}

/// Returns false when the user quits the whole TUI, true when returning to the
/// roster. Only a confirmed button can start a monitor or submit a redemption.
pub fn show_reset(cli: &Cli, account: &Account, quotas: &Quotas, tide: bool) -> Result<bool> {
    let mut view = View::new(account);
    let cli = Arc::new(Cli {
        data_dir: cli.data_dir.clone(),
        codex_home: cli.codex_home.clone(),
        codex_bin: cli.codex_bin.clone(),
        stop_codex: false,
        command: Action::Tui { from_json: None },
    });
    if !quotas.offline() {
        view.request(&cli, account, None);
    }
    let (mut cursor, mut menu_top, mut top) = (0usize, 0usize, 0usize);
    let mut pressed = None;
    let mut page_clicks = super::PageClicks::default();
    let mut out = io::BufWriter::new(io::stdout());
    let mut painted = Vec::new();
    let mut next_frame = Vec::new();
    let mut leave_after_redeem = None;
    let mut focus: Option<Choice> = None;
    loop {
        if !quotas.offline() {
            view.poll(&cli, account);
        }
        if let Some(back) = leave_after_redeem.filter(|_| !view.redeeming) {
            return Ok(back);
        }
        let now = Utc::now().timestamp();
        let (width, height) = terminal::size()?;
        let buttons = view.buttons(quotas.offline(), now);
        if let Some(previous) = focus.take() {
            cursor = buttons
                .iter()
                .position(|b| b.1 == previous)
                .or_else(|| buttons.iter().position(|b| b.1 == Choice::Back))
                .unwrap_or(0);
        }
        cursor = cursor.min(buttons.len() - 1);
        let frame = view.frame(width, height, buttons.len(), account, quotas, now);
        menu_top = menu_top
            .min(cursor)
            .max((cursor + 1).saturating_sub(frame.menu_page()));
        top = top.min(frame.max_summary_top());
        let labels: Vec<_> = buttons.iter().map(|b| b.0.clone()).collect();
        next_frame.clear();
        frame.draw(
            &mut next_frame,
            &labels,
            &title(&view.panel, account),
            cursor,
            top,
            menu_top,
            tide,
            None,
            "↑/↓ select   Enter choose   PgUp/PgDn scroll   Esc back",
            None,
        )?;
        if next_frame != painted {
            out.write_all(&next_frame)?;
            out.flush()?;
            std::mem::swap(&mut next_frame, &mut painted);
        }
        // Wake for completed reads and countdowns. Raw mouse moves leave the
        // painted frame and its button targets in place.
        let until =
            Instant::now() + Duration::from_millis(if view.reader.is_some() { 120 } else { 1000 });
        let input = loop {
            if !event::poll(until.saturating_duration_since(Instant::now()))? {
                break None;
            }
            let ev = event::read()?;
            if matches!(ev, Event::FocusGained | Event::FocusLost)
                || matches!(ev, Event::Mouse(m) if m.kind == MouseEventKind::Moved)
            {
                if Instant::now() >= until {
                    break None;
                }
                continue;
            }
            break Some(ev);
        };
        let before = view.panel.clone();
        let confirming = matches!(
            before,
            Panel::ConfirmUse(_) | Panel::ConfirmAuto | Panel::ConfirmWatch
        );
        let Some(input) = input else {
            focus = Some(buttons[cursor].1.clone());
            continue;
        };
        let release = match &input {
            Event::Mouse(m) if m.kind == MouseEventKind::Up(MouseButton::Left) => {
                Some((m.column, m.row))
            }
            _ => None,
        };
        let choice = match input {
            Event::Paste(_) => {
                pressed = None;
                if confirming {
                    cursor = 0;
                }
                None
            }
            Event::Key(k) if k.kind != KeyEventKind::Release => {
                pressed = None;
                let quit = k.code == KeyCode::Char('c')
                    && k.modifiers.contains(KeyModifiers::CONTROL)
                    || matches!(k.code, KeyCode::Char('q' | 'Q'))
                        && (k.modifiers - KeyModifiers::SHIFT).is_empty();
                if quit && view.redeeming {
                    leave_after_redeem = Some(false);
                    continue;
                }
                if quit {
                    return Ok(false);
                }
                if !(k.modifiers - KeyModifiers::SHIFT).is_empty() {
                    continue;
                }
                match k.code {
                    KeyCode::Esc | KeyCode::Left => Some(Choice::Back),
                    _ if !frame.fits() => None,
                    KeyCode::Enter => Some(buttons[cursor].1.clone()),
                    KeyCode::Char(_) if confirming => {
                        cursor = 0;
                        None
                    }
                    KeyCode::Char('r' | 'R')
                        if view.panel == Panel::Overview
                            && !quotas.offline()
                            && view.reader.is_none() =>
                    {
                        Some(Choice::Refresh)
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        cursor = cursor.saturating_sub(1);
                        None
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        cursor = (cursor + 1).min(buttons.len() - 1);
                        None
                    }
                    KeyCode::Home => {
                        cursor = 0;
                        None
                    }
                    KeyCode::End => {
                        cursor = buttons.len() - 1;
                        None
                    }
                    KeyCode::PageUp => {
                        top = top.saturating_sub(frame.summary_page());
                        None
                    }
                    KeyCode::PageDown => {
                        top = top.saturating_add(frame.summary_page());
                        None
                    }
                    _ => None,
                }
            }
            Event::Mouse(m) if frame.fits() => {
                let hit = if let Some(Target::Item(i)) = frame.hit(m.column, m.row, top, menu_top) {
                    Some(i)
                } else {
                    None
                };
                match m.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        if hit.is_some_and(|i| {
                            matches!(
                                buttons[i].1,
                                Choice::Redeem(_) | Choice::Apply | Choice::StartConfirmed
                            )
                        }) && page_clicks.blocks(m.column, m.row)
                        {
                            pressed = None;
                            continue;
                        }
                        pressed = hit.map(|i| buttons[i].1.clone());
                        if let Some(i) = hit {
                            cursor = i;
                        }
                        None
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        let choice = hit.map(|i| buttons[i].1.clone());
                        if pressed.take() == choice {
                            choice
                        } else {
                            None
                        }
                    }
                    MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => {
                        pressed = None;
                        let down = m.kind == MouseEventKind::ScrollDown;
                        if frame.in_summary(m.row) {
                            top = if down {
                                top.saturating_add(2)
                            } else {
                                top.saturating_sub(2)
                            };
                        } else {
                            cursor = if down {
                                (cursor + 1).min(buttons.len() - 1)
                            } else {
                                cursor.saturating_sub(1)
                            };
                        }
                        None
                    }
                    _ => {
                        pressed = None;
                        None
                    }
                }
            }
            _ => {
                pressed = None;
                None
            }
        };
        if let Some(choice) = choice {
            match view.activate(choice, &cli, account) {
                Ok(false) if view.redeeming => leave_after_redeem = Some(true),
                Ok(false) => return Ok(true),
                Ok(true) => {}
                Err(e) => {
                    if let Some(conflict) = e.downcast_ref::<reset::PolicyConflict>() {
                        view.policy = Some(conflict.current);
                        view.draft = conflict.current;
                        view.panel = Panel::Settings;
                        view.message =
                            "Settings changed in another window. Review the reloaded values."
                                .into();
                        focus = Some(Choice::Mode);
                        pressed = None;
                        top = 0;
                        continue;
                    }
                    view.message = format!("{e:#}");
                }
            }
        }
        if before != view.panel {
            page_clicks.enter(release);
            cursor = 0;
            menu_top = 0;
            top = 0;
            pressed = None;
            focus = match (&before, &view.panel) {
                (Panel::ConfirmAuto, Panel::Settings) => Some(Choice::Save),
                (Panel::ConfirmUse(id), Panel::Credits) => Some(Choice::Review(id.clone())),
                (Panel::Settings | Panel::ConfirmAuto, Panel::Overview) => Some(Choice::Settings),
                (Panel::Credits | Panel::ConfirmUse(_), Panel::Overview) => Some(Choice::Credits),
                (Panel::ConfirmWatch, Panel::Overview) if view.monitor.is_some() => {
                    Some(Choice::Stop)
                }
                (Panel::ConfirmWatch, Panel::Overview) => Some(Choice::Start),
                (Panel::Activity, Panel::Overview) => Some(Choice::Activity),
                _ => None,
            };
        } else {
            focus = Some(buttons[cursor].1.clone());
        }
    }
}
