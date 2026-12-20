//! Account console. Release the terminal before invoking an interactive Codex command.
mod layout;
mod reset;
mod reset_time;
pub use reset::show_reset;
#[cfg(target_os = "linux")]
mod restart;
#[cfg(target_os = "linux")]
pub(crate) use restart::{confirm_restart, pick_session, show_blocked};

use crate::{dashboard_usage::Quotas, store::Account};
use anyhow::Result;
use crossterm::{
    cursor::{Hide, Show},
    event::{
        self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
    },
    execute,
    style::ResetColor,
    terminal::{self, EnterAlternateScreen, LeaveAlternateScreen},
};
use layout::{Frame, Target};
use std::{
    io,
    time::{Duration, Instant},
};

/// A double-click can put a second complete mouse press in the input queue
/// before the newly opened page is visible. Don't let it activate a control
/// that appeared under the pointer on that page.
#[derive(Default)]
struct PageClicks {
    opener: Option<((u16, u16), Instant)>,
}

impl PageClicks {
    fn enter(&mut self, opener: Option<(u16, u16)>) {
        self.opener = opener.map(|pos| (pos, Instant::now()));
    }

    fn blocks(&mut self, column: u16, row: u16) -> bool {
        if self.opener.is_some_and(|(pos, at)| {
            pos == (column, row) && at.elapsed() < Duration::from_millis(500)
        }) {
            return true;
        }
        self.opener = None;
        false
    }
}

// A drag invalidates the press that started it. Pasted text can arrive as an
// explicit Paste event or as ordinary characters followed by a separate Enter.
fn disarms_confirmation(event: &Event) -> bool {
    match event {
        Event::Paste(_) | Event::FocusLost => true,
        Event::Mouse(m) => matches!(m.kind, MouseEventKind::Drag(_)),
        Event::Key(key) => {
            key.kind != KeyEventKind::Release
                && (key.modifiers - KeyModifiers::SHIFT).is_empty()
                && matches!(key.code, KeyCode::Char(c) if c != 'q' && c != 'Q')
        }
        _ => false,
    }
}

/// Return to the normal terminal buffer so long paths and recovery commands
/// wrap naturally and remain available in the user's scrollback.
pub fn show_details(message: &str) -> io::Result<()> {
    use io::Write;
    for line in message.lines() {
        writeln!(io::stderr(), "{}", layout::label(line))?;
    }
    write!(io::stderr(), "Press Enter to return to the dashboard. ")?;
    io::stderr().flush()?;
    io::stdin().read_line(&mut String::new())?;
    Ok(())
}

pub enum Input {
    Refresh,
    RosterChanged,
    Details,
    Reset(usize),
    Execute(Action),
}

/// The session-restart confirmation currently runs only on Linux.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Copy)]
pub struct RestartPrompt {
    pub tide: bool,
    pub opener: Option<(u16, u16)>,
}

pub enum Action {
    Run {
        index: usize,
        restartable: bool,
    },
    Switch {
        index: usize,
        prompt: RestartPrompt,
    },
    #[cfg(target_os = "linux")]
    MoveSession(usize, RestartPrompt),
    LaunchDefault(usize),
    Toggle(usize),
    Add,
    Save,
    Remove(usize),
}

// Crossterm enables VT processing on CONOUT$ while detecting ANSI support.
// Retain the original screen buffer handle across alternate-screen activation.
#[cfg(windows)]
struct OutputMode(std::fs::File, u32);

#[cfg(windows)]
impl OutputMode {
    fn save() -> io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Console::GetConsoleMode;
        let console = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONOUT$")?;
        let mut mode = 0;
        if unsafe { GetConsoleMode(console.as_raw_handle(), &mut mode) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(console, mode))
    }

    fn restore(&self) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Console::SetConsoleMode;
        if unsafe { SetConsoleMode(self.0.as_raw_handle(), self.1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

// Drop also covers partial initialization and errors from drawing or reading events.
pub struct Screen {
    #[cfg(windows)]
    output_mode: OutputMode,
    paste: bool,
    raw: bool,
    restored: bool,
}

impl Screen {
    pub fn open() -> io::Result<Self> {
        let mut screen = Self {
            #[cfg(windows)]
            output_mode: OutputMode::save()?,
            paste: false,
            raw: false,
            restored: false,
        };
        let mut out = io::stdout();
        // On Windows this captures the caller's full console input mode. Restore
        // mouse mode last so nonstandard line/echo/processed-input flags survive.
        #[cfg(windows)]
        execute!(out, EnableMouseCapture)?;
        terminal::enable_raw_mode()?;
        screen.raw = true;
        execute!(out, EnterAlternateScreen, Hide)?;
        #[cfg(not(windows))]
        execute!(out, EnableMouseCapture)?;
        #[cfg(windows)]
        let paste = crossterm::ansi_support::supports_ansi();
        #[cfg(not(windows))]
        let paste = true;
        screen.paste = paste;
        if paste {
            execute!(out, EnableBracketedPaste)?;
        }
        Ok(screen)
    }

    pub fn restore(&mut self) -> io::Result<()> {
        if self.restored {
            return Ok(());
        }
        let mut out = io::stdout();
        let paste = if self.paste {
            execute!(out, DisableBracketedPaste)
        } else {
            Ok(())
        };
        let display = if self.raw {
            execute!(out, ResetColor, Show, LeaveAlternateScreen).and(terminal::disable_raw_mode())
        } else {
            Ok(())
        };
        let mouse = if self.raw || cfg!(windows) {
            execute!(out, DisableMouseCapture)
        } else {
            Ok(())
        };
        let result = paste.and(display).and(mouse);
        #[cfg(windows)]
        let result = result.and(self.output_mode.restore());
        self.restored = result.is_ok();
        result
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Switch,
    Reset,
    Run { restartable: bool },
    Toggle,
    Remove,
}

impl Operation {
    fn title(self) -> &'static str {
        match self {
            Self::Switch => "Switch to which account?",
            Self::Reset => "Reset · choose an account",
            Self::Run { restartable: false } => "Run Codex with which account?",
            Self::Run { restartable: true } => "Run restartable Codex with which account?",
            Self::Toggle => "Enable or disable which account?",
            Self::Remove => "Remove which account?",
        }
    }

    fn available(self, account: &Account) -> bool {
        let registered = account.identity.as_ref().is_some_and(|id| id.has_owner());
        match self {
            Self::Run { .. } | Self::Switch => registered && account.enabled,
            Self::Reset => registered,
            Self::Toggle | Self::Remove => true,
        }
    }
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum Page {
    #[default]
    Menu,
    Accounts(Operation),
    Confirm(Operation),
    Add,
    Theme,
    Watch,
}

#[cfg(target_os = "linux")]
const GLOBAL_SWITCH: &str = "Switch running sessions too";
#[cfg(target_os = "linux")]
const GLOBAL_SCOPE: &str = "A full switch sets the main login and launch default. Review running sessions before restart and resume.";
#[cfg(not(target_os = "linux"))]
const GLOBAL_SWITCH: &str = "Switch main Codex login";
#[cfg(not(target_os = "linux"))]
const GLOBAL_SCOPE: &str =
    "A full switch sets the main login and launch default. Close running sessions first.";
#[cfg(unix)]
const FUTURE_SCOPE: &str = "New launches use this default through xswap run or xswap's codex launcher. Running sessions keep their login.";
#[cfg(not(unix))]
const FUTURE_SCOPE: &str =
    "New xswap run launches use this default. Running sessions keep their login.";

const MENU: &[(&str, char, Page)] = &[
    ("Switch account...", 's', Page::Accounts(Operation::Switch)),
    ("Watch accounts", 'w', Page::Watch),
    ("Reset...", 'e', Page::Accounts(Operation::Reset)),
    (
        "Run Codex...",
        'l',
        Page::Accounts(Operation::Run { restartable: false }),
    ),
    #[cfg(target_os = "linux")]
    (
        "Run restartable Codex...",
        'n',
        Page::Accounts(Operation::Run { restartable: true }),
    ),
    ("Add account...", 'a', Page::Add),
    (
        "Disable / enable account...",
        'd',
        Page::Accounts(Operation::Toggle),
    ),
    ("Remove account...", 'm', Page::Accounts(Operation::Remove)),
    ("Theme...", 't', Page::Theme),
];

#[derive(Default)]
pub struct State {
    pub selected_slot: Option<u32>,
    pub reload_error: Option<String>,
    page: Page,
    cursor: usize,
    menu_cursor: usize,
    menu_top: usize,
    summary_top: usize,
    home_summary_top: usize,
    tide: bool,
}

impl State {
    pub fn tide(&self) -> bool {
        self.tide
    }

    fn open(&mut self, page: Page, accounts: &[Account]) {
        if self.page == Page::Menu {
            self.home_summary_top = self.summary_top;
        }
        self.page = page;
        self.menu_top = 0;
        self.summary_top = if page == Page::Menu {
            self.home_summary_top
        } else {
            0
        };
        self.cursor = match page {
            Page::Menu => self.menu_cursor,
            Page::Accounts(_) | Page::Watch => accounts
                .iter()
                .position(|a| self.selected_slot == Some(a.number))
                .unwrap_or(0),
            Page::Theme => usize::from(self.tide),
            _ => 0,
        };
    }

    fn back(&mut self, accounts: &[Account]) {
        let page = match self.page {
            Page::Confirm(op) => Page::Accounts(op),
            _ => Page::Menu,
        };
        self.open(page, accounts);
    }

    fn contents(&self) -> (&'static str, Vec<String>) {
        let strings = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        match self.page {
            Page::Menu => (
                "menu",
                MENU.iter()
                    .map(|(s, _, _)| s.to_string())
                    .chain(std::iter::once("Quit".into()))
                    .collect(),
            ),
            Page::Watch => ("watching all accounts", Vec::new()),
            Page::Add => (
                "Add account",
                strings(&["Sign in to another account", "Save current login", "Back"]),
            ),
            Page::Theme => ("Theme", strings(&["Graphite", "Tide", "Back"])),
            // Account cards are rendered from the registry and quota report together.
            Page::Accounts(op) => (op.title(), Vec::new()),
            Page::Confirm(Operation::Switch) => ("Where should this account be used?", {
                #[cfg(target_os = "linux")]
                let choices = [
                    "Cancel",
                    GLOBAL_SWITCH,
                    "New launches only",
                    "Move a session...",
                ];
                #[cfg(not(target_os = "linux"))]
                let choices = ["Cancel", GLOBAL_SWITCH, "New launches only"];
                strings(&choices)
            }),
            Page::Confirm(op) => {
                let (title, confirm) = match op {
                    Operation::Toggle => ("Confirm account change", "Confirm change"),
                    Operation::Remove => ("Confirm removal", "Confirm removal"),
                    Operation::Run { .. } | Operation::Reset | Operation::Switch => unreachable!(),
                };
                (title, strings(&["Cancel", confirm]))
            }
        }
    }

    fn confirmation(&self, accounts: &[Account]) -> Option<(String, Option<String>)> {
        let Page::Confirm(op) = self.page else {
            return None;
        };
        let a = accounts
            .iter()
            .find(|a| Some(a.number) == self.selected_slot)?;
        let message = match op {
            Operation::Switch => "",
            Operation::Toggle if a.enabled => "Disable implicit selection",
            Operation::Toggle => "Enable implicit selection",
            Operation::Remove => "Forget registration; keep credentials and history",
            Operation::Run { .. } | Operation::Reset => unreachable!(),
        };
        let mut target = Vec::new();
        if let Some(email) = a.identity.as_ref().and_then(|id| id.email.as_deref()) {
            target.push(email.to_owned());
        }
        if let Some(alias) = &a.alias {
            target.push(format!("[{alias}]"));
        }
        let mut heading = format!("#{}   {}", a.number, target.join("  "));
        if !message.is_empty() {
            heading.push_str("   ·   ");
            heading.push_str(message);
        }
        let owner = a.identity.as_ref().and_then(|id| {
            let ambiguous = id.email.as_ref().is_none_or(|email| {
                accounts.iter().any(|other| {
                    other.number != a.number
                        && other
                            .identity
                            .as_ref()
                            .and_then(|i| i.email.as_ref())
                            .is_some_and(|e| e.eq_ignore_ascii_case(email))
                })
            });
            ambiguous.then(|| {
                format!(
                    "Workspace {}   Member {}",
                    id.account_id,
                    id.user_id.as_deref().unwrap_or("?")
                )
            })
        });
        Some((heading, owner))
    }

    fn activate(&mut self, accounts: &[Account], opener: Option<(u16, u16)>) -> Option<Input> {
        let action = match self.page {
            Page::Menu => {
                self.menu_cursor = self.cursor;
                if let Some((_, _, page)) = MENU.get(self.cursor) {
                    self.open(*page, accounts);
                }
                return None;
            }
            Page::Watch => return None,
            Page::Theme if self.cursor < 2 => {
                self.tide = self.cursor == 1;
                self.back(accounts);
                return None;
            }
            Page::Add if self.cursor == 0 => Action::Add,
            Page::Add if self.cursor == 1 => Action::Save,
            Page::Accounts(op) if self.cursor < accounts.len() => {
                let a = &accounts[self.cursor];
                if !op.available(a) {
                    return None;
                }
                self.selected_slot = Some(a.number);
                if op == Operation::Reset {
                    return Some(Input::Reset(self.cursor));
                }
                if let Operation::Run { restartable } = op {
                    Action::Run {
                        index: self.cursor,
                        restartable,
                    }
                } else {
                    self.open(Page::Confirm(op), accounts);
                    return None;
                }
            }
            Page::Confirm(op) if self.cursor > 0 => {
                let i = accounts
                    .iter()
                    .position(|a| Some(a.number) == self.selected_slot)?;
                match op {
                    #[cfg(target_os = "linux")]
                    Operation::Switch if self.cursor == 3 => Action::MoveSession(
                        i,
                        RestartPrompt {
                            tide: self.tide,
                            opener,
                        },
                    ),
                    Operation::Switch if self.cursor == 2 => Action::LaunchDefault(i),
                    Operation::Switch => Action::Switch {
                        index: i,
                        prompt: RestartPrompt {
                            tide: self.tide,
                            opener,
                        },
                    },
                    Operation::Toggle => Action::Toggle(i),
                    Operation::Remove => Action::Remove(i),
                    Operation::Run { .. } | Operation::Reset => unreachable!(),
                }
            }
            _ => {
                self.back(accounts);
                return None;
            }
        };
        self.open(Page::Menu, accounts);
        Some(Input::Execute(action))
    }
}

pub fn choose(
    accounts: &[Account],
    global: Option<u32>,
    default: Option<u32>,
    quotas: &mut Quotas,
    state: &mut State,
    notice: Option<&str>,
    roster_changed: impl Fn() -> bool,
) -> Result<Option<Input>> {
    let mut out = io::BufWriter::new(io::stdout());
    if matches!(state.page, Page::Accounts(_)) {
        state.open(state.page, accounts);
    } else if state.page == Page::Watch {
        // Refresh may reorder the registry. Follow the account, preserving
        // the current viewport if its highlighted rows are still visible.
        state.cursor = accounts
            .iter()
            .position(|a| state.selected_slot == Some(a.number))
            .unwrap_or(0);
        state.selected_slot = accounts.get(state.cursor).map(|a| a.number);
    }
    let mut pressed = None;
    let mut checked = Instant::now();
    let mut reveal = state.page != Page::Watch;
    let mut clicks = PageClicks::default();
    loop {
        quotas.set_credit_expiry(state.page == Page::Accounts(Operation::Reset));
        quotas.poll();
        let (width, height) = terminal::size()?;
        let (title, items) = state.contents();
        let account_page = matches!(state.page, Page::Accounts(_));
        let watching = state.page == Page::Watch;
        let item_count = match state.page {
            Page::Accounts(_) => accounts.len() + 1,
            Page::Watch => accounts.len(),
            _ => items.len(),
        };
        let last_item = item_count.saturating_sub(1);
        let mut frame = Frame::new(
            width, height, accounts, quotas, global, default, state.page, item_count,
        );
        if frame.fits() {
            if let Some((heading, owner)) = state.confirmation(accounts) {
                frame.line(None, 2, layout::Ink::Warn, &layout::label(&heading));
                if let Some(owner) = owner {
                    frame.line(None, 2, layout::Ink::Muted, &layout::label(&owner));
                }
                if state.page == Page::Confirm(Operation::Switch) {
                    frame.space();
                    frame.line(None, 2, layout::Ink::Muted, GLOBAL_SCOPE);
                    frame.space();
                    frame.line(None, 2, layout::Ink::Muted, FUTURE_SCOPE);
                    #[cfg(target_os = "linux")]
                    frame.line(
                        None,
                        2,
                        layout::Ink::Muted,
                        "Move a session keeps the main login and launch default unchanged.",
                    );
                }
            }
        }
        state.cursor = state.cursor.min(last_item);
        state.summary_top = state.summary_top.min(frame.max_summary_top());
        if (account_page && reveal)
            || (watching
                && frame.fits()
                && (reveal
                    || frame.visible_owner_near(state.cursor, state.summary_top)
                        != Some(state.cursor)))
        {
            frame.reveal(state.cursor, &mut state.summary_top);
        }
        reveal = false;
        state.menu_top = state
            .menu_top
            .min(state.cursor)
            .max((state.cursor + 1).saturating_sub(frame.menu_page().max(1)));
        let confirming = matches!(state.page, Page::Confirm(_));
        let details = notice.map(|s| format!("[I] Details   {s}"));
        let guidance = match state.page {
            Page::Menu => details.as_deref(),
            Page::Add if state.cursor == 0 => {
                Some("Sign in with Codex to register another account.")
            }
            Page::Add if state.cursor == 1 => {
                Some("Save the main login and set it as the launch default.")
            }
            Page::Theme => Some(if state.tide {
                "Current theme: Tide"
            } else {
                "Current theme: Graphite"
            }),
            Page::Accounts(op) if accounts.get(state.cursor).is_some_and(|a| !op.available(a)) => {
                Some(
                    "This account is unavailable for this action. Choose another account or go Back.",
                )
            }
            Page::Accounts(Operation::Run { restartable: true }) => Some(
                "Shares conversation history so a later account switch can resume this session.",
            ),
            _ => None,
        };
        let hint = match state.page {
            Page::Menu => "Up/Down select   Enter open   PgUp/PgDn accounts   R refresh   Q quit",
            Page::Confirm(Operation::Switch) => {
                "↑↓ select   Enter choose   PgUp/PgDn scroll   Esc back"
            }
            Page::Confirm(_) => "Up/Down select   Enter choose   Ctrl+G confirm   Esc back",
            Page::Watch => "",
            Page::Accounts(_) => {
                "Up/Down select   Enter open   PgUp/PgDn scroll   R refresh   Esc back"
            }
            Page::Theme | Page::Add => "Up/Down select   Enter choose   Esc back",
        };
        frame.draw(
            &mut out,
            &items,
            title,
            state.cursor,
            state.summary_top,
            state.menu_top,
            state.tide,
            guidance,
            hint,
            state.reload_error.as_deref(),
        )?;
        let input = loop {
            // Never replace the choices underneath a pending action.
            if matches!(state.page, Page::Menu | Page::Watch)
                && checked.elapsed() >= Duration::from_secs(1)
            {
                checked = Instant::now();
                if roster_changed() {
                    return Ok(Some(Input::RosterChanged));
                }
            }
            if frame.countdown_changed() {
                break None;
            }
            let timeout = Duration::from_millis(if quotas.loading() { 100 } else { 750 });
            if !event::poll(timeout)? {
                if quotas.poll() || terminal::size()? != (width, height) {
                    break None;
                }
                continue;
            }
            let e = event::read()?;
            if matches!(e, Event::FocusGained)
                || matches!(e, Event::Mouse(m) if m.kind == MouseEventKind::Moved)
            {
                continue;
            }
            break Some(e);
        };
        let Some(input) = input else {
            if terminal::size()? != (width, height) {
                pressed = None;
                reveal = true;
            }
            continue;
        };
        let opener = match &input {
            Event::Mouse(m) if m.kind == MouseEventKind::Up(MouseButton::Left) => {
                Some((m.column, m.row))
            }
            _ => None,
        };
        let old_page = state.page;
        let old_top = state.summary_top;
        let activate = match input {
            ref e if confirming && disarms_confirmation(e) => {
                pressed = None;
                state.cursor = 0;
                false
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                pressed = None;
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    return Ok(None);
                }
                if confirming
                    && frame.fits()
                    && key.code == KeyCode::Char('g')
                    && key.modifiers == KeyModifiers::CONTROL
                {
                    // The switch dialog has two different scopes. Its shortcut
                    // must never choose a scope on the user's behalf.
                    if state.page == Page::Confirm(Operation::Switch) {
                        state.cursor != 0
                    } else {
                        state.cursor = 1;
                        true
                    }
                } else if !(key.modifiers - KeyModifiers::SHIFT).is_empty() {
                    continue;
                } else {
                    match key.code {
                        KeyCode::Char('q' | 'Q') => return Ok(None),
                        KeyCode::Esc if state.page == Page::Menu => return Ok(None),
                        KeyCode::Esc | KeyCode::Left | KeyCode::Backspace
                            if state.page != Page::Menu =>
                        {
                            state.back(accounts);
                            false
                        }
                        _ if !frame.fits() => false,
                        KeyCode::Enter
                            if account_page
                                && !frame.item_visible(state.cursor, state.summary_top) =>
                        {
                            reveal = true;
                            false
                        }
                        KeyCode::Enter => true,
                        KeyCode::Right if state.page == Page::Menu && state.cursor < MENU.len() => {
                            true
                        }
                        KeyCode::Up => {
                            reveal = true;
                            state.cursor = state.cursor.saturating_sub(1);
                            false
                        }
                        KeyCode::Down => {
                            reveal = true;
                            state.cursor = (state.cursor + 1).min(last_item);
                            false
                        }
                        KeyCode::PageDown => {
                            state.summary_top =
                                state.summary_top.saturating_add(frame.summary_page());
                            false
                        }
                        KeyCode::PageUp => {
                            state.summary_top =
                                state.summary_top.saturating_sub(frame.summary_page());
                            false
                        }
                        _ if confirming => false,
                        KeyCode::Char('j') => {
                            reveal = true;
                            state.cursor = (state.cursor + 1).min(last_item);
                            false
                        }
                        KeyCode::Char('k') => {
                            reveal = true;
                            state.cursor = state.cursor.saturating_sub(1);
                            false
                        }
                        KeyCode::Home => {
                            reveal = true;
                            state.cursor = 0;
                            false
                        }
                        KeyCode::End => {
                            reveal = true;
                            state.cursor = last_item;
                            false
                        }
                        KeyCode::Char('r' | 'R') => return Ok(Some(Input::Refresh)),
                        KeyCode::Char('i' | 'I')
                            if state.page == Page::Menu && notice.is_some() =>
                        {
                            return Ok(Some(Input::Details));
                        }
                        KeyCode::Char(c) if state.page == Page::Menu => {
                            if let Some(i) = MENU
                                .iter()
                                .position(|(_, key, _)| *key == c.to_ascii_lowercase())
                            {
                                state.menu_cursor = i;
                                state.open(MENU[i].2, accounts);
                            }
                            false
                        }
                        _ => false,
                    }
                }
            }
            Event::Mouse(m) if frame.fits() => {
                let hit = if state.page == Page::Menu
                    && state.reload_error.is_none()
                    && notice.is_some()
                    && m.row == height - 1
                {
                    Some(Target::Details)
                } else {
                    frame.hit(m.column, m.row, state.summary_top, state.menu_top)
                };
                match m.kind {
                    MouseEventKind::Down(MouseButton::Left) if clicks.blocks(m.column, m.row) => {
                        pressed = None;
                        false
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        pressed = hit;
                        if let Some(Target::Item(i)) = hit {
                            state.cursor = i;
                        }
                        false
                    }
                    MouseEventKind::Up(MouseButton::Left) => match pressed.take() {
                        Some(Target::Details) if hit == Some(Target::Details) => {
                            return Ok(Some(Input::Details));
                        }
                        Some(Target::Refresh) if hit == Some(Target::Refresh) => {
                            return Ok(Some(Input::Refresh));
                        }
                        Some(Target::Back) if hit == Some(Target::Back) => {
                            state.back(accounts);
                            false
                        }
                        Some(Target::Item(i)) if hit == Some(Target::Item(i)) => {
                            state.cursor = i;
                            if account_page && !frame.item_visible(i, state.summary_top) {
                                // Only a continuation of this card was visible. Show
                                // the account identity before accepting its action.
                                reveal = true;
                                false
                            } else {
                                true
                            }
                        }
                        Some(Target::Summary(i))
                            if hit == Some(Target::Summary(i)) && state.page == Page::Menu =>
                        {
                            state.selected_slot = accounts.get(i).map(|a| a.number);
                            state.menu_cursor = state.cursor;
                            state.open(Page::Watch, accounts);
                            false
                        }
                        _ => false,
                    },
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        pressed = None;
                        let down = m.kind == MouseEventKind::ScrollDown;
                        let scroll_rows = if watching {
                            frame.max_summary_top() > 0
                        } else {
                            frame.in_summary(m.row)
                        };
                        if scroll_rows {
                            state.summary_top = if down {
                                state.summary_top.saturating_add(2)
                            } else {
                                state.summary_top.saturating_sub(2)
                            };
                        } else if !confirming {
                            state.cursor = if down {
                                (state.cursor + 1).min(last_item)
                            } else {
                                state.cursor.saturating_sub(1)
                            };
                        }
                        false
                    }
                    _ => {
                        pressed = None;
                        false
                    }
                }
            }
            Event::Resize(..) => {
                pressed = None;
                reveal = true;
                false
            }
            _ => {
                pressed = None;
                false
            }
        };
        if activate {
            if state.page == Page::Menu && state.cursor == MENU.len() {
                return Ok(None);
            }
            if let Some(result) = state.activate(accounts, opener) {
                return Ok(Some(result));
            }
        }
        if state.page != old_page {
            let sensitive = matches!(
                state.page,
                Page::Confirm(_) | Page::Add | Page::Accounts(Operation::Run { .. })
            );
            clicks.enter(if sensitive { opener } else { None });
        }
        reveal |= state.page != old_page;
        if watching && state.page == old_page && state.summary_top != old_top {
            state.summary_top = state.summary_top.min(frame.max_summary_top());
            if let Some(index) = frame.visible_owner_near(state.cursor, state.summary_top) {
                state.cursor = index;
            }
        }
        if old_page == Page::Menu
            && (state.page == Page::Accounts(Operation::Reset)
                || (state.page == Page::Watch && state.selected_slot.is_none()))
        {
            if let Some(index) = accounts.iter().position(|a| Some(a.number) == global) {
                state.cursor = index;
            }
        }
        if matches!(state.page, Page::Accounts(_) | Page::Watch) {
            if let Some(a) = accounts.get(state.cursor) {
                state.selected_slot = Some(a.number);
            }
        }
    }
}
