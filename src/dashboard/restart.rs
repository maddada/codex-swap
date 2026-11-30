use super::{
    Screen,
    layout::{Frame, Target},
};
use anyhow::Result;
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind},
    terminal,
};
use std::{io, path::Path};

pub(crate) fn confirm_restart(
    slot: u32,
    alias: Option<&str>,
    sessions: &[(u32, &str, &Path)],
    prompt: super::RestartPrompt,
) -> Result<bool> {
    let mut screen = Screen::open()?;
    let mut out = io::BufWriter::new(io::stdout());
    let items = ["Cancel".to_owned(), "Restart & resume".to_owned()];
    let mut selection = 0;
    let mut top: usize = 0;
    let mut pressed = None;
    let mut clicks = super::PageClicks::default();
    clicks.enter(prompt.opener);
    let accepted = loop {
        let (width, height) = terminal::size()?;
        let frame = Frame::restart(width, height, slot, alias, sessions);
        top = top.min(frame.max_summary_top());
        frame.draw(
            &mut out,
            &items,
            &format!("Restart {} Codex session(s)?", sessions.len()),
            selection,
            top,
            0,
            prompt.tide,
            None,
            "↑/↓ select   Enter choose   PgUp/PgDn scroll   Esc cancel",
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
                        if item == Some(1) && clicks.blocks(m.column, m.row) {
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
