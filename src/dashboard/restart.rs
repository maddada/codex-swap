use super::{
    RestartPrompt, Screen,
    layout::{self, Frame, Ink, Target},
};
use anyhow::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind},
    terminal,
};
use std::{io, path::Path};

fn target(slot: u32, alias: Option<&str>) -> String {
    let alias = alias
        .map(|s| format!(" ({})", layout::label(s)))
        .unwrap_or_default();
    format!("Switch to account #{slot}{alias}")
}

pub(crate) fn confirm_restart(
    slot: u32,
    alias: Option<&str>,
    sessions: &[(u32, &str, &Path, &str)],
    prompt: RestartPrompt,
    independent: bool,
) -> Result<bool> {
    let target = target(slot, alias);
    session_dialog(
        prompt,
        &format!("Restart {} Codex session(s)?", sessions.len()),
        &["Cancel".into(), "Restart & resume".into()],
        "↑/↓ select   Enter choose   PgUp/PgDn scroll   Esc cancel",
        |frame| {
            frame.line(None, 2, Ink::Accent, &target);
            if independent {
                frame.line(None, 2, Ink::Muted, "Only the selected session moves. Main login and launch default stay unchanged.");
            }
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
            for (pid, uuid, cwd, route) in sessions {
                frame.space();
                frame.line(
                    None,
                    2,
                    Ink::Strong,
                    &format!("PID {pid}   {}   {route}", layout::label(uuid)),
                );
                frame.line(
                    None,
                    5,
                    Ink::Muted,
                    &layout::label(&cwd.display().to_string()),
                );
            }
        },
    ).map(|(choice, _)| choice == 1)
}

pub(crate) fn show_blocked(
    prompt: RestartPrompt,
    reasons: &[String],
    account: &crate::store::Account,
) -> Result<bool> {
    let target = target(account.number, account.alias.as_deref());
    session_dialog(
        prompt,
        "Sessions that need manual attention",
        &["Back".into(), "New launches only".into()],
        "↑/↓ select   Enter choose   PgUp/PgDn scroll   Esc back",
        |frame| {
            frame.line(None, 2, Ink::Accent, &target);
            frame.line(None, 2, Ink::Warn, "All sessions are still running.");
            for reason in reasons {
                frame.space();
                frame.line(None, 2, Ink::Main, &layout::label(reason));
            }
            frame.space();
            frame.line(
                None,
                2,
                Ink::Muted,
                "Use Move a session for a verified terminal, or finish the listed sessions before a full switch.",
            );
            frame.line(None, 2, Ink::Muted, super::FUTURE_SCOPE);
        },
    ).map(|(choice, _)| choice == 1)
}

fn session_dialog(
    prompt: RestartPrompt,
    title: &str,
    items: &[String],
    hint: &str,
    summary: impl Fn(&mut Frame),
) -> Result<(usize, RestartPrompt)> {
    let mut screen = Screen::open()?;
    let mut out = io::BufWriter::new(io::stdout());
    let mut menu_top = 0usize;
    let mut selection = 0;
    let mut top: usize = 0;
    let mut pressed = None;
    let mut clicks = super::PageClicks::default();
    clicks.enter(prompt.opener);
    let mut opener = None;
    let accepted = loop {
        let (width, height) = terminal::size()?;
        let mut frame = Frame::switch_panel(width, height, items.len());
        if frame.fits() {
            summary(&mut frame);
        }
        top = top.min(frame.max_summary_top());
        menu_top = menu_top
            .min(selection)
            .max((selection + 1).saturating_sub(frame.menu_page().max(1)));
        frame.draw(
            &mut out,
            items,
            title,
            selection,
            top,
            menu_top,
            prompt.tide,
            None,
            hint,
            None,
        )?;
        let event = loop {
            let e = event::read()?;
            if !matches!(e, Event::Mouse(m) if m.kind == MouseEventKind::Moved)
                && !matches!(e, Event::FocusGained)
            {
                break e;
            }
        };
        match event {
            ref e if super::disarms_confirmation(e) => {
                pressed = None;
                selection = 0;
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                pressed = None;
                if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                    break 0;
                }
                if !(key.modifiers - KeyModifiers::SHIFT).is_empty() {
                    continue;
                }
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q' | 'Q') => break 0,
                    _ if !frame.fits() => (),
                    KeyCode::Up | KeyCode::Left => selection = selection.saturating_sub(1),
                    KeyCode::Down | KeyCode::Right => {
                        selection = (selection + 1).min(items.len() - 1)
                    }
                    KeyCode::Tab => selection = (selection + 1) % items.len(),
                    KeyCode::BackTab => selection = (selection + items.len() - 1) % items.len(),
                    KeyCode::PageUp => top = top.saturating_sub(frame.summary_page()),
                    KeyCode::PageDown => top = top.saturating_add(frame.summary_page()),
                    KeyCode::Enter => break selection,
                    _ => (),
                }
            }
            Event::Mouse(m) if frame.fits() => {
                let item = match frame.hit(m.column, m.row, top, menu_top) {
                    Some(Target::Item(i)) => Some(i),
                    _ => None,
                };
                match m.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        if clicks.blocks(m.column, m.row) {
                            pressed = None;
                            continue;
                        }
                        pressed = item;
                        if let Some(i) = item {
                            selection = i;
                        }
                    }
                    MouseEventKind::Up(MouseButton::Left) if item.is_some() && item == pressed => {
                        opener = Some((m.column, m.row));
                        break selection;
                    }
                    MouseEventKind::ScrollDown => {
                        pressed = None;
                        top = top.saturating_add(2);
                    }
                    MouseEventKind::ScrollUp => {
                        pressed = None;
                        top = top.saturating_sub(2);
                    }
                    _ => pressed = None,
                }
            }
            _ => pressed = None,
        }
    };
    screen.restore()?;
    Ok((accepted, RestartPrompt { opener, ..prompt }))
}

pub(crate) fn pick_session(
    prompt: RestartPrompt,
    rows: &[String],
    blocked: &[String],
) -> Result<Option<(usize, RestartPrompt)>> {
    let mut items = vec!["Back".to_string()];
    items.extend(rows.iter().map(|s| layout::label(s)));
    session_dialog(
        prompt,
        "Move a session",
        &items,
        "↑↓ select   Enter review   PgUp/PgDn reasons   Esc back",
        |frame| {
            frame.line(
                None,
                2,
                Ink::Accent,
                &format!(
                    "{} eligible, {} blocked. Other sessions keep running.",
                    rows.len(),
                    blocked.len()
                ),
            );
            for reason in blocked {
                frame.line(None, 2, Ink::Muted, &layout::label(reason));
            }
        },
    )
    .map(|(choice, prompt)| choice.checked_sub(1).map(|index| (index, prompt)))
}
