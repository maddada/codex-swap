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
    sessions: &[(u32, &str, &Path)],
    prompt: RestartPrompt,
) -> Result<bool> {
    let target = target(slot, alias);
    session_dialog(
        prompt,
        &format!("Restart {} Codex session(s)?", sessions.len()),
        ["Cancel", "Restart & resume"],
        "↑/↓ select   Enter choose   PgUp/PgDn scroll   Esc cancel",
        |frame| {
            frame.line(None, 2, Ink::Accent, &target);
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
                    &format!("PID {pid}   {}", layout::label(uuid)),
                );
                frame.line(
                    None,
                    5,
                    Ink::Muted,
                    &layout::label(&cwd.display().to_string()),
                );
            }
        },
    )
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
        ["Back", "New launches only"],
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
                "For a full switch, finish or close the listed sessions and try again.",
            );
            frame.line(None, 2, Ink::Muted, super::FUTURE_SCOPE);
        },
    )
}

fn session_dialog(
    prompt: RestartPrompt,
    title: &str,
    choices: [&str; 2],
    hint: &str,
    summary: impl Fn(&mut Frame),
) -> Result<bool> {
    let mut screen = Screen::open()?;
    let mut out = io::BufWriter::new(io::stdout());
    let items = choices.map(str::to_owned);
    let mut selection = 0;
    let mut top: usize = 0;
    let mut pressed = None;
    let mut clicks = super::PageClicks::default();
    clicks.enter(prompt.opener);
    let accepted = loop {
        let (width, height) = terminal::size()?;
        let mut frame = Frame::switch_panel(width, height, items.len());
        if frame.fits() {
            summary(&mut frame);
        }
        top = top.min(frame.max_summary_top());
        frame.draw(
            &mut out,
            &items,
            title,
            selection,
            top,
            0,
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
                    break false;
                }
                if !(key.modifiers - KeyModifiers::SHIFT).is_empty() {
                    continue;
                }
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q' | 'Q') => break false,
                    _ if !frame.fits() => (),
                    KeyCode::Up | KeyCode::Left => selection = 0,
                    KeyCode::Down | KeyCode::Right => selection = 1,
                    KeyCode::Tab | KeyCode::BackTab => selection = 1 - selection,
                    KeyCode::PageUp => top = top.saturating_sub(frame.summary_page()),
                    KeyCode::PageDown => top = top.saturating_add(frame.summary_page()),
                    KeyCode::Enter => break selection == 1,
                    _ => (),
                }
            }
            Event::Mouse(m) if frame.fits() => {
                let item = match frame.hit(m.column, m.row, top, 0) {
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
                        break selection == 1;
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
    Ok(accepted)
}
