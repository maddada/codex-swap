//! Terminal pages share a row model for painting, scrolling and mouse picking.
use super::{Page, reset_time::reset_time};
use crate::{
    dashboard_usage::Quotas, store::Account, usage::AccountUsage, usage_model::WindowTiming,
};
use crossterm::{
    cursor::MoveTo,
    queue,
    style::{Attribute, Color, Print, SetAttribute, SetBackgroundColor, SetForegroundColor},
    terminal::{Clear, ClearType},
};
use std::{
    collections::HashMap,
    io::{self, Write},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Item(usize),
    Summary(usize),
    Details,
    Refresh,
    Back,
}

// Use the same text and column offsets to draw the Watch footer and hit-test it.
fn watch_footer(width: u16) -> [(u16, &'static str, Option<Target>); 3] {
    let navigation = if width >= 58 {
        "↑↓ select   PgUp/PgDn scroll"
    } else {
        "↑↓ select  PgUp/PgDn"
    };
    let refresh = "R refresh";
    let x = 2 + navigation.width() as u16 + 2;
    [
        (2, navigation, None),
        (x, refresh, Some(Target::Refresh)),
        (x + refresh.len() as u16 + 2, "Esc back", Some(Target::Back)),
    ]
}

/// Keep human-readable names in their original script. Control sequences,
/// explicit bidi overrides and Unicode line separators cannot affect layout.
pub(super) fn label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_control()
            || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' |
            '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{206f}' | '\u{feff}')
        {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// Clip at a character boundary and leave room for an indicator when truncated.
fn clipped(s: &str, cells: usize) -> std::borrow::Cow<'_, str> {
    use std::borrow::Cow;
    if s.width() <= cells {
        return Cow::Borrowed(s);
    }
    if cells == 0 {
        return Cow::Borrowed("");
    }
    let (first, _) = split_cells(s, cells - 1);
    Cow::Owned(format!("{first}…"))
}

fn split_cells(s: &str, cells: usize) -> (&str, &str) {
    // A variation selector may change the width of the previous character.
    // Start with an inexpensive per-character bound, then check the whole
    // candidate with unicode-width's sequence-aware rules before painting it.
    let mut used = 0;
    let mut end = s
        .char_indices()
        .find_map(|(i, c)| {
            used += c.width().unwrap_or(0);
            (used > cells).then_some(i)
        })
        .unwrap_or(s.len());
    while s[..end].width() > cells {
        end = s[..end]
            .char_indices()
            .next_back()
            .expect("nonempty prefix")
            .0;
    }
    s.split_at(end)
}

/// Prefer breaking between complete labels, commands and workspace IDs.
fn wrap_line(text: &str, room: usize) -> (&str, &str) {
    let (head, tail) = split_cells(text, room);
    if !tail.is_empty() && !tail.starts_with(' ') {
        if let Some(i) = head.rfind(' ').filter(|&n| n > 0) {
            return (&text[..i], text[i + 1..].trim_start());
        }
    }
    (head, tail.trim_start())
}

fn period(w: &WindowTiming) -> String {
    let period = match w.window_seconds {
        Some(18_000) => "5h".into(),
        Some(604_800) => "7d".into(),
        Some(n) => format!("{n}s"),
        None => label(&w.kind),
    };
    if w.scope == "codex" {
        period
    } else {
        format!("{} {period}", label(&w.scope))
    }
}

fn percent(n: Option<f64>) -> String {
    match n {
        None => "?".into(),
        Some(n) if n > 0.0 && n < 0.1 => "<0.1%".into(),
        Some(n) if n.fract() == 0.0 => format!("{n:.0}%"),
        Some(n) => format!("{n:.1}%"),
    }
}

fn read_time(s: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|d| {
            d.with_timezone(&chrono_tz::America::Los_Angeles)
                .format("%Y-%m-%d %H:%M %Z")
                .to_string()
        })
        .unwrap_or_else(|_| "?".into())
}

#[derive(Clone, Copy)]
pub(super) enum Ink {
    Main,
    Strong,
    Accent,
    Muted,
    Rule,
    Warn,
}

/// The filled part always represents the remaining quota. An unmeasured
/// window uses a dotted track so it stays distinguishable from an empty one.
fn quota_bar(left: Option<f64>, width: usize) -> [(Ink, String); 2] {
    let filled = match left {
        Some(n) if n >= 100.0 => width,
        Some(n) if n > 0.0 => ((n / 100.0 * width as f64).round() as usize)
            .max(1)
            .min(width.saturating_sub(1)),
        _ => 0,
    };
    let ink = if left.is_some_and(|n| n <= 15.0) {
        Ink::Warn
    } else {
        Ink::Accent
    };
    let track = if left.is_some() { "─" } else { "·" };
    [
        (ink, "━".repeat(filled)),
        (Ink::Rule, track.repeat(width - filled)),
    ]
}

struct Palette {
    canvas: Color,
    selected: Color,
    accent: Color,
}

impl Palette {
    fn new(teal: bool) -> Self {
        Self {
            canvas: Color::AnsiValue(233),
            selected: Color::AnsiValue(if teal { 235 } else { 236 }),
            accent: Color::AnsiValue(if teal { 116 } else { 111 }),
        }
    }

    fn ink(&self, ink: Ink) -> Color {
        match ink {
            Ink::Main | Ink::Strong => Color::AnsiValue(255),
            Ink::Accent => self.accent,
            Ink::Muted => Color::AnsiValue(247),
            Ink::Rule => Color::AnsiValue(237),
            Ink::Warn => Color::AnsiValue(221),
        }
    }
}

struct Canvas<'a, W> {
    out: &'a mut W,
    p: Palette,
    width: u16,
}

impl<W: Write> Canvas<'_, W> {
    fn text(&mut self, x: u16, y: u16, ink: Ink, bg: Color, s: &str) -> io::Result<()> {
        let text = clipped(s, usize::from(self.width.saturating_sub(x)));
        if !text.is_empty() {
            queue!(
                self.out,
                MoveTo(x, y),
                SetForegroundColor(if matches!(ink, Ink::Rule) && bg == self.p.selected {
                    Color::AnsiValue(242)
                } else {
                    self.p.ink(ink)
                }),
                SetBackgroundColor(bg),
                SetAttribute(if matches!(ink, Ink::Strong) {
                    Attribute::Bold
                } else {
                    Attribute::NormalIntensity
                }),
                Print(text)
            )?;
        }
        Ok(())
    }
}

struct Row {
    owner: Option<usize>,
    content: Content,
}

enum Content {
    Words(u16, Vec<(Ink, String)>),
    Space,
}

pub(super) struct Frame {
    width: u16,
    height: u16,
    page: Page,
    snapshot: bool,
    next_countdown_tick: Option<i64>,
    error: Option<String>,
    rows: Vec<Row>,
    top_y: u16,
    divider: u16,
    first_item: u16,
    menu_len: usize,
    footer_rows: u16,
}

impl Frame {
    pub(super) fn reset_panel(width: u16, height: u16, menu_len: usize) -> Self {
        // Reserve room for account information even when the list of credits
        // or settings needs to scroll. Each area has its own scroll position.
        let buttons = menu_len.min(usize::from(height.saturating_sub(7) / 2).max(2));
        let first_item = height.saturating_sub(1 + buttons as u16);
        Self {
            width,
            height,
            page: Page::Confirm(super::Operation::Reset),
            snapshot: false,
            next_countdown_tick: None,
            error: None,
            rows: Vec::new(),
            top_y: 3,
            divider: first_item.saturating_sub(1),
            first_item,
            menu_len,
            footer_rows: 1,
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn restart(
        width: u16,
        height: u16,
        slot: u32,
        alias: Option<&str>,
        sessions: &[(u32, &str, &std::path::Path)],
    ) -> Self {
        let mut frame = Self {
            width,
            height,
            page: Page::Confirm(super::Operation::Switch),
            snapshot: false,
            next_countdown_tick: None,
            error: None,
            rows: Vec::new(),
            top_y: 3,
            divider: height.saturating_sub(5),
            first_item: height.saturating_sub(3),
            menu_len: 2,
            footer_rows: 1,
        };
        if frame.fits() {
            let alias = alias
                .map(|s| format!(" ({})", label(s)))
                .unwrap_or_default();
            frame.line(
                None,
                2,
                Ink::Accent,
                &format!("Switch to account #{slot}{alias}"),
            );
            frame.line(
                None,
                2,
                Ink::Warn,
                "Restart interrupts current turns and tools. Unsent input is lost.",
            );
            frame.line(
                None,
                2,
                Ink::Muted,
                "Each session resumes its saved conversation in its original project.",
            );
            for (pid, uuid, cwd) in sessions {
                frame.space();
                frame.line(
                    None,
                    2,
                    Ink::Strong,
                    &format!("PID {pid}   {}", label(uuid)),
                );
                frame.line(None, 5, Ink::Muted, &label(&cwd.display().to_string()));
            }
        }
        frame
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        width: u16,
        height: u16,
        accounts: &[Account],
        quotas: &Quotas,
        global: Option<u32>,
        default: Option<u32>,
        page: Page,
        menu_len: usize,
    ) -> Self {
        let mut f = Self {
            width,
            height,
            page,
            snapshot: quotas.offline(),
            next_countdown_tick: None,
            error: quotas.error().map(label),
            rows: Vec::new(),
            top_y: if page == Page::Menu { 1 } else { 3 },
            divider: 0,
            first_item: 0,
            menu_len,
            footer_rows: 1,
        };
        if !f.fits() {
            return f;
        }
        // None of these pages needs account history rendered behind it.
        match page {
            Page::Add | Page::Theme => {
                f.first_item = 5;
                return f;
            }
            Page::Confirm(_) => {
                f.first_item = height - 3;
                f.divider = f.first_item - 1;
                return f;
            }
            _ => {}
        }

        let picking = matches!(page, Page::Accounts(_));
        let mut emails = HashMap::new();
        if picking {
            for a in accounts {
                if let Some(email) = a.identity.as_ref().and_then(|id| id.email.as_deref()) {
                    *emails.entry(email.to_ascii_lowercase()).or_insert(0) += 1;
                }
            }
        }
        if accounts.is_empty() {
            f.line(
                None,
                2,
                Ink::Muted,
                "No saved accounts. Choose Add account to get started.",
            );
        }
        let now = chrono::Utc::now().timestamp();
        for (i, a) in accounts.iter().enumerate() {
            if i > 0 {
                f.space();
            }
            let report = quotas.get(a.number);
            f.account(i, a, report, global, default);
            if picking {
                // When a visible email cannot distinguish the registration, show
                // Codex's workspace and member identifiers on the same card.
                if let Some(id) = &a.identity {
                    if id
                        .email
                        .as_ref()
                        .is_none_or(|e| emails.get(&e.to_ascii_lowercase()) != Some(&1))
                    {
                        f.line(
                            Some(i),
                            5,
                            Ink::Muted,
                            &format!(
                                "Workspace {}   Member {}",
                                label(&id.account_id),
                                id.user_id
                                    .as_deref()
                                    .map(label)
                                    .unwrap_or_else(|| "?".into())
                            ),
                        );
                    }
                }
            }
            f.quota(i, a, report, quotas.loading(), now);
        }
        if picking {
            f.space();
            f.line(Some(accounts.len()), 2, Ink::Main, "Back");
            f.divider = height - 1;
            f.first_item = height; // Back scrolls with the cards.
        } else if page == Page::Watch {
            f.first_item = height;
            f.divider = height - 2; // Status and shortcuts stay outside the account list.
        } else {
            let gap = if height >= 19 { 4 } else { 3 };
            let available = usize::from(height - f.top_y - gap - f.footer_rows);
            // Allow an identity, a wrapped voucher count and the first quota bar to fit.
            let menu_room = menu_len.max(1).min(available.saturating_sub(3));
            let summary_room = (available - menu_room).min(usize::from(height) * 2 / 5);
            let summary_lines = f.rows.len().clamp(1, summary_room);
            f.divider = f.top_y + summary_lines as u16;
            f.first_item = f.divider + gap;
        }
        f
    }

    pub(super) fn space(&mut self) {
        self.rows.push(Row {
            owner: None,
            content: Content::Space,
        });
    }

    pub(super) fn line(&mut self, owner: Option<usize>, x: u16, ink: Ink, text: &str) {
        // Wrap once, preserving multi-byte codepoints. First try a word break
        // to keep remediation and model-window names readable.
        let room = usize::from(self.width - x - 2);
        let mut rest = text;
        let mut first_line = true;
        while !rest.is_empty() {
            // The home pane is an overview. Watch has room for the complete
            // error, warnings and every model-specific window.
            if !first_line && self.page == Page::Menu {
                self.rows.push(Row {
                    owner,
                    content: Content::Words(x, vec![(ink, clipped(rest, room).into_owned())]),
                });
                break;
            }
            first_line = false;
            let (word, more) = wrap_line(rest, room);
            self.rows.push(Row {
                owner,
                content: Content::Words(x, vec![(ink, word.into())]),
            });
            rest = more.trim_start();
        }
    }

    fn account(
        &mut self,
        index: usize,
        a: &Account,
        report: Option<&AccountUsage>,
        global: Option<u32>,
        default: Option<u32>,
    ) {
        let id = a.identity.as_ref();
        let email = id.and_then(|id| id.email.as_deref());
        let name = email.or(a.alias.as_deref()).unwrap_or("unnamed");
        let mut indent = 2;
        let row_width = |indent| usize::from(self.width - indent - 2);
        let number = format!("{}  ", a.number);
        let mut spans = vec![
            (Ink::Strong, number.clone()),
            (
                Ink::Strong,
                clipped(&label(name), row_width(indent) - number.len()).into_owned(),
            ),
        ];
        let mut used = spans.iter().map(|(_, s)| s.width()).sum::<usize>();
        let plan = report
            .and_then(|r| r.usage.as_ref())
            .and_then(|u| u.plan.as_deref())
            .or_else(|| id.and_then(|i| i.plan.as_deref()));
        let alias = a
            .alias
            .as_deref()
            .filter(|alias| email.is_some() && Some(*alias) != email);
        for (ink, raw) in [
            (Ink::Muted, alias.map(|s| format!("  [{}]", label(s)))),
            (Ink::Muted, plan.map(|s| format!("  · {}", label(s)))),
            (
                Ink::Accent,
                (Some(a.number) == global).then(|| "   ● active".to_owned()),
            ),
            (
                Ink::Muted,
                (Some(a.number) == default).then(|| "   default".to_owned()),
            ),
            (Ink::Warn, (!a.enabled).then(|| "   disabled".to_owned())),
            (
                Ink::Warn,
                (!id.is_some_and(|i| i.has_owner()))
                    .then(|| "   registration incomplete".to_owned()),
            ),
        ] {
            let Some(text) = raw else { continue };
            if used + text.width() > row_width(indent) {
                self.rows.push(Row {
                    owner: Some(index),
                    content: Content::Words(indent, std::mem::take(&mut spans)),
                });
                used = 0;
                indent = 5;
            }
            let text = if spans.is_empty() {
                text.trim_start()
            } else {
                &text
            };
            let text = clipped(text, row_width(indent)).into_owned();
            used += text.width();
            spans.push((ink, text));
        }
        if let Some(usage) = report.and_then(|r| r.usage.as_ref()) {
            let caption = "Reset vouchers: ";
            let count = usage
                .reset_credits_available
                .map_or_else(|| "?".into(), |n| n.to_string());
            let field_width = caption.len() + count.len();
            if used + 2 + field_width <= row_width(indent) {
                spans.push((
                    Ink::Muted,
                    " ".repeat(row_width(indent) - used - field_width),
                ));
            } else {
                self.rows.push(Row {
                    owner: Some(index),
                    content: Content::Words(indent, std::mem::take(&mut spans)),
                });
                indent = 5;
            }
            spans.push((Ink::Muted, caption.into()));
            spans.push((Ink::Strong, count));
        }
        self.rows.push(Row {
            owner: Some(index),
            content: Content::Words(indent, spans),
        });
    }

    fn quota(
        &mut self,
        i: usize,
        a: &Account,
        report: Option<&AccountUsage>,
        loading: bool,
        now: i64,
    ) {
        let owner = Some(i);
        let Some(report) = report else {
            self.line(
                owner,
                5,
                Ink::Muted,
                if loading {
                    "Reading quota…"
                } else {
                    "Usage unavailable"
                },
            );
            return;
        };
        if let Some(err) = &report.error {
            let text = if self.page != Page::Watch
                && err.contains("access token expired or was rejected")
            {
                format!("Re-login may be needed · xswap login {}", a.number)
            } else {
                format!("Usage unavailable · {}", label(err))
            };
            self.line(owner, 5, Ink::Warn, &text);
            return;
        }
        let Some(usage) = &report.usage else { return };
        if usage.allowed == Some(false) || usage.limit_reached == Some(true) {
            self.line(owner, 5, Ink::Warn, "Core quota limited");
        }
        // Snapshots are validated on load and describe the quota at the time of
        // each reading. A live countdown advances locally without another API call.
        let as_of = if self.snapshot {
            chrono::DateTime::parse_from_rfc3339(&report.fetched_at)
                .ok()
                .map(|t| t.timestamp())
        } else {
            Some(now)
        };
        if self.page == Page::Accounts(super::Operation::Reset)
            && usage.reset_credits_available != Some(0)
        {
            if let Some(time) = usage
                .next_known_credit_expiry_epoch_seconds
                .zip(as_of)
                .and_then(|(at, now)| super::reset_time::deadline_time(at, now, true))
            {
                if let Some(tick) = time.next_change.filter(|_| !self.snapshot) {
                    self.next_countdown_tick =
                        Some(self.next_countdown_tick.map_or(tick, |old| old.min(tick)));
                }
                self.line(
                    owner,
                    5,
                    Ink::Accent,
                    &format!("Earliest known credit · {}", time.label),
                );
            } else {
                self.line(owner, 5, Ink::Muted, "Credit expiry unavailable");
            }
        }
        for (window, left) in usage
            .windows
            .iter()
            .map(|w| (&w.timing, Some(w.remaining_percent)))
            .chain(usage.unmeasured_windows.iter().map(|w| (w, None)))
        {
            self.window_row(i, window, left, as_of);
        }
        if usage.windows.is_empty() && usage.unmeasured_windows.is_empty() {
            self.line(owner, 5, Ink::Muted, "No quota windows reported");
        }
        if self.page == Page::Accounts(super::Operation::Reset) {
            for warning in &usage.warnings {
                self.line(owner, 5, Ink::Warn, &label(warning));
            }
        }
        if self.page == Page::Watch {
            if let Some(c) = &usage.credits {
                let balance = if c.unlimited == Some(true) {
                    Some("unlimited".into())
                } else {
                    c.balance.map(|n| n.to_string())
                };
                if let Some(n) = balance {
                    self.line(owner, 5, Ink::Muted, &format!("Credits: {n}"));
                }
            }
            for warning in &usage.warnings {
                self.line(owner, 5, Ink::Warn, &label(warning));
            }
            self.line(
                owner,
                5,
                Ink::Muted,
                &format!("Read {}", read_time(&report.fetched_at)),
            );
        }
    }

    pub(super) fn window_row(
        &mut self,
        account: usize,
        window: &WindowTiming,
        left: Option<f64>,
        as_of: Option<i64>,
    ) {
        const BAR_WIDTH: usize = 20;
        let owner = Some(account);
        let schedule = match as_of.and_then(|now| reset_time(window, now)) {
            Some(time) => {
                if let Some(tick) = time.next_change.filter(|_| !self.snapshot) {
                    self.next_countdown_tick =
                        Some(self.next_countdown_tick.map_or(tick, |old| old.min(tick)));
                }
                time.label
            }
            None => "Quota refill time unknown".into(),
        };

        let room = usize::from(self.width - 5 - 2);
        // Keep every bar on this page on the same scale when the labels or timers differ.
        let bar_width = if self.page == Page::Watch {
            (room / 3).clamp(BAR_WIDTH, 42)
        } else {
            BAR_WIDTH
        };
        let name = period(window);
        let caption = format!("  {:>10}", format!("{} left", percent(left)));
        let mut prefix = format!("{name}  ");
        if prefix.width() + bar_width + caption.width() > room {
            self.line(owner, 5, Ink::Muted, &name);
            prefix.clear();
        }
        let fixed = prefix.width() + caption.width() + 3 + schedule.width();
        let mut spans = vec![(Ink::Muted, prefix)];
        spans.extend(quota_bar(left, bar_width));
        spans.push((
            if left.is_some() {
                Ink::Strong
            } else {
                Ink::Muted
            },
            caption,
        ));
        let inline = fixed + bar_width <= room;
        if inline {
            spans.push((Ink::Muted, format!("   {schedule}")));
        }
        self.rows.push(Row {
            owner,
            content: Content::Words(5, spans),
        });
        if inline {
            return;
        }
        if let Some(at) = schedule.find(" (").filter(|_| schedule.width() > room) {
            let (countdown, timestamp) = schedule.split_at(at);
            self.line(owner, 5, Ink::Muted, countdown);
            self.line(owner, 5, Ink::Muted, timestamp.trim_start());
        } else {
            self.line(owner, 5, Ink::Muted, &schedule);
        }
    }

    pub(super) fn countdown_changed(&self) -> bool {
        self.next_countdown_tick
            .is_some_and(|tick| chrono::Utc::now().timestamp() >= tick)
    }

    pub(super) fn fits(&self) -> bool {
        self.width >= 46 && self.height >= 13
    }
    pub(super) fn summary_page(&self) -> usize {
        usize::from(self.divider.saturating_sub(self.top_y)).max(1)
    }
    pub(super) fn menu_page(&self) -> usize {
        usize::from(
            self.height
                .saturating_sub(self.first_item.saturating_add(self.footer_rows)),
        )
        .max(1)
    }
    pub(super) fn max_summary_top(&self) -> usize {
        self.rows.len().saturating_sub(self.summary_page())
    }
    pub(super) fn in_summary(&self, y: u16) -> bool {
        y < self.divider
    }

    pub(super) fn reveal(&self, index: usize, top: &mut usize) {
        if !matches!(self.page, Page::Accounts(_) | Page::Watch) {
            return;
        }
        let Some(start) = self.rows.iter().position(|r| r.owner == Some(index)) else {
            return;
        };
        let count = self.rows[start..]
            .iter()
            .take_while(|r| r.owner == Some(index))
            .count();
        let page = self.summary_page();
        if start < *top || count > page {
            *top = start;
        } else if start + count > top.saturating_add(page) {
            *top = start + count - page;
        }
        *top = (*top).min(self.max_summary_top());
    }

    pub(super) fn item_visible(&self, index: usize, top: usize) -> bool {
        self.rows
            .iter()
            .position(|r| r.owner == Some(index))
            .is_some_and(|head| (top..top.saturating_add(self.summary_page())).contains(&head))
    }

    pub(super) fn visible_owner_near(&self, index: usize, top: usize) -> Option<usize> {
        self.rows
            .iter()
            .skip(top)
            .take(self.summary_page())
            .filter_map(|row| row.owner)
            .min_by_key(|owner| owner.abs_diff(index))
    }

    pub(super) fn hit(
        &self,
        x: u16,
        y: u16,
        summary_top: usize,
        menu_top: usize,
    ) -> Option<Target> {
        if !self.fits() || x >= self.width.saturating_sub(1) {
            return None;
        }
        if self.page == Page::Watch && y == self.height - 1 {
            return watch_footer(self.width)
                .into_iter()
                .find(|(start, text, _)| (*start..*start + text.width() as u16).contains(&x))
                .and_then(|(_, _, target)| target);
        }
        if y >= self.top_y && y < self.divider {
            return self
                .rows
                .get(summary_top + usize::from(y - self.top_y))?
                .owner
                .map(if matches!(self.page, Page::Accounts(_) | Page::Watch) {
                    Target::Item
                } else {
                    Target::Summary
                });
        }
        if y >= self.first_item && y < self.height - self.footer_rows {
            let index = menu_top + usize::from(y - self.first_item);
            if index < self.menu_len {
                return Some(Target::Item(index));
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw(
        &self,
        out: &mut impl Write,
        items: &[String],
        title: &str,
        cursor: usize,
        summary_top: usize,
        menu_top: usize,
        teal: bool,
        notice: Option<&str>,
        foot: &str,
        reload_error: Option<&str>,
    ) -> io::Result<()> {
        let mut cv = Canvas {
            out,
            width: self.width.saturating_sub(1),
            p: Palette::new(teal),
        };
        let bg = cv.p.canvas;
        queue!(
            cv.out,
            SetAttribute(Attribute::Reset),
            SetBackgroundColor(bg),
            Clear(ClearType::All)
        )?;
        if !self.fits() {
            if self.height > 0 {
                cv.text(0, 0, Ink::Warn, bg, "Resize to 46 x 13 or larger. Q quit")?;
            }
            return cv.out.flush();
        }
        let cards = matches!(self.page, Page::Accounts(_) | Page::Watch);
        let has_data = matches!(self.page, Page::Menu | Page::Watch | Page::Accounts(_));
        let mut tags = String::new();
        if has_data && self.snapshot {
            tags.push_str(" saved snapshot ");
        }
        if self.max_summary_top() > 0 {
            tags.push_str(&format!(
                " ↕ {}–{} / {} ",
                summary_top + 1,
                summary_top + self.summary_page(),
                self.rows.len()
            ));
        }

        if self.page != Page::Menu {
            let tagged_heading =
                cards || (matches!(self.page, Page::Confirm(_)) && self.max_summary_top() > 0);
            let tags_below = tagged_heading
                && !tags.is_empty()
                && title.width() + tags.width() + 5 > usize::from(cv.width);
            let budget = if tagged_heading && !tags_below {
                usize::from(cv.width).saturating_sub(tags.width() + 5)
            } else {
                usize::from(cv.width - 2)
            };
            cv.text(2, 1, Ink::Muted, bg, &clipped(title, budget))?;
            if tags_below {
                cv.text(2, 2, Ink::Muted, bg, tags.trim())?;
            } else if tagged_heading {
                cv.text(
                    cv.width.saturating_sub(tags.width() as u16 + 1),
                    1,
                    Ink::Muted,
                    bg,
                    &tags,
                )?;
            }
        }
        let simple = matches!(self.page, Page::Add | Page::Theme | Page::Confirm(_));
        if simple {
            if let Some(message) = notice {
                let clean = label(message);
                let mut rest = clean.as_str();
                for y in 3..self.first_item - 1 {
                    let (part, tail) = wrap_line(rest, usize::from(cv.width - 3));
                    cv.text(
                        2,
                        y,
                        if matches!(self.page, Page::Confirm(_)) {
                            Ink::Warn
                        } else {
                            Ink::Muted
                        },
                        bg,
                        if y == self.first_item - 2 { rest } else { part },
                    )?;
                    rest = tail.trim_start();
                    if rest.is_empty() {
                        break;
                    }
                }
            }
        }
        for (offset, row) in self
            .rows
            .iter()
            .skip(summary_top)
            .take(self.summary_page())
            .enumerate()
        {
            let y = self.top_y + offset as u16;
            let band = if cards && row.owner == Some(cursor) {
                cv.text(
                    0,
                    y,
                    Ink::Accent,
                    cv.p.selected,
                    &" ".repeat(usize::from(cv.width)),
                )?;
                cv.text(0, y, Ink::Accent, cv.p.selected, "▌")?;
                cv.p.selected
            } else {
                bg
            };
            match &row.content {
                Content::Words(indent, spans) => {
                    let mut x = *indent;
                    for (ink, s) in spans {
                        cv.text(x, y, *ink, band, s)?;
                        x = x.saturating_add(s.width().min(usize::from(u16::MAX)) as u16);
                    }
                }
                Content::Space => {}
            }
        }
        if self.page == Page::Menu {
            cv.text(
                0,
                self.divider,
                Ink::Rule,
                bg,
                &"─".repeat(usize::from(cv.width)),
            )?;
            cv.text(
                cv.width.saturating_sub(tags.width() as u16 + 1),
                self.divider,
                Ink::Muted,
                bg,
                &tags,
            )?;
            let mut heading = title.to_owned();
            if menu_top > 0 || self.menu_len > self.menu_page() {
                heading.push_str(&format!(
                    "   {}–{} / {}",
                    menu_top + 1,
                    (menu_top + self.menu_page()).min(self.menu_len),
                    self.menu_len
                ));
            }
            cv.text(2, self.first_item - 2, Ink::Muted, bg, &heading)?;
        }
        for (j, text) in items
            .iter()
            .enumerate()
            .skip(menu_top)
            .take(self.menu_page())
        {
            let y = self.first_item + (j - menu_top) as u16;
            let selected = j == cursor;
            let band = if selected { cv.p.selected } else { bg };
            if selected {
                cv.text(0, y, Ink::Accent, band, &" ".repeat(usize::from(cv.width)))?;
                cv.text(0, y, Ink::Accent, band, "▌")?;
            }
            cv.text(2, y, Ink::Main, band, text)?;
        }

        let info = if let Some(error) = reload_error {
            Some(label(error))
        } else if simple {
            None
        } else {
            notice.map(label).or_else(|| self.error.clone())
        };
        if self.page == Page::Watch {
            if let Some(message) = info {
                cv.text(2, self.height - 2, Ink::Warn, bg, &message)?;
            }
            for (x, text, _) in watch_footer(self.width) {
                cv.text(x, self.height - 1, Ink::Muted, bg, text)?;
            }
            return cv.out.flush();
        }
        cv.text(
            2,
            self.height - 1,
            if info.is_some() {
                Ink::Warn
            } else {
                Ink::Muted
            },
            bg,
            info.as_deref().unwrap_or(foot),
        )?;
        cv.out.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_labels_preserve_readable_names_and_escape_terminal_controls() {
        assert_eq!(label("家庭 · 仕事"), "家庭 · 仕事");
        let escaped = label("a\x1b[31m\n\u{202e}b");
        assert!(!escaped.contains(['\x1b', '\n', '\u{202e}']));
        for s in ["家庭账户", "❤️❤️xy", "🔑abcdef", "abc"] {
            for cells in 0..8 {
                assert!(clipped(s, cells).width() <= cells);
            }
        }
    }
}
