//! Keep the original batch order even when some members need tmux windows
//! and others resume directly in their original terminals.
use super::{Plan, detached::Window, in_place, supervisor, terminals::Terminals};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

pub(super) type Ticket = Option<(PathBuf, supervisor::Ticket)>;

pub(super) struct Handoff {
    tmux: Option<Terminals>,
    pub(super) warnings: Vec<String>,
    windows: BTreeMap<usize, Window>,
    native: BTreeMap<usize, in_place::Terminal>,
}

impl Plan {
    pub(super) fn in_place(&self, i: usize) -> bool {
        self.origins[i].terminal.is_some()
    }

    pub(super) fn direct(&self, i: usize) -> bool {
        self.origins[i]
            .terminal
            .as_ref()
            .zip(self.markers[i].as_ref())
            .is_some_and(|(target, marker)| target.direct(marker))
    }

    pub(super) fn route(&self, i: usize) -> &'static str {
        match &self.origins[i].terminal {
            Some(target) if target.client.is_some() && target.herdr => {
                "tmux to original Herdr pane"
            }
            Some(target) if target.client.is_some() => "tmux to original terminal",
            Some(target) if target.herdr => "original Herdr pane",
            Some(_) => "original terminal",
            None => "tmux, supported settings only",
        }
    }
}

impl Handoff {
    pub(super) fn reserve(root: &Path, plan: &Plan) -> Result<Self> {
        let mut windows = BTreeMap::new();
        let mut entries = Vec::new();
        for (i, s) in plan.sessions.iter().enumerate() {
            if !plan.in_place(i) {
                windows.insert(i, Window::reserve(entries.len(), s.pid)?);
                entries.push((s.uuid.as_str(), s.cwd.as_path(), s.pid));
            }
        }
        let tmux = if entries.is_empty() {
            None
        } else {
            super::executable(OsStr::new("tmux")).context("tmux is required for these sessions")?;
            Some(Terminals::reserve(root, &entries)?)
        };
        Ok(Self {
            tmux,
            windows,
            native: BTreeMap::new(),
            warnings: Vec::new(),
        })
    }

    pub(super) fn stage(
        &mut self,
        plan: &Plan,
        i: usize,
        root: &Path,
        exe: &Path,
        args: &[OsString],
    ) -> Result<Ticket> {
        let s = &plan.sessions[i];
        if let Some(window) = self.windows.get_mut(&i) {
            let terms = self.tmux.as_mut().context("missing tmux reservation")?;
            terms.stage(window.index, exe, &window.stage(args))?;
            Ok(None)
        } else {
            let marker = plan.markers[i]
                .as_ref()
                .context("missing terminal supervisor")?;
            let target = plan.origins[i]
                .terminal
                .as_ref()
                .context("missing original terminal")?;
            let (native, ticket) = in_place::Terminal::reserve(root, s, marker, target, exe, args)?;
            self.native.insert(i, native);
            Ok(ticket.map(|t| (marker.dir.join("attach.json"), t)))
        }
    }

    pub(super) fn destinations(&self, recovery: bool) -> String {
        let mut lines = Vec::new();
        if !self.native.is_empty() {
            if recovery {
                lines.push(super::MANUAL_RESUME.to_owned());
            } else {
                lines.push("Supervised sessions resumed in their original terminals.".to_owned());
            }
        }
        if let Some(tmux) = &self.tmux {
            lines.push(tmux.attach_command());
        }
        lines.extend(self.warnings.iter().cloned());
        lines.join("\n")
    }

    pub(super) fn preserve(&mut self) {
        if let Some(terms) = &mut self.tmux {
            terms.preserve();
        }
    }

    pub(super) fn discard(&mut self) {
        if let Some(terms) = &mut self.tmux {
            terms.discard();
        }
    }

    pub(super) fn connect(&mut self) -> Result<()> {
        for terminal in self.native.values_mut() {
            terminal.connect()?;
        }
        Ok(())
    }

    pub(super) fn launch(&mut self, i: usize) -> Result<()> {
        if let Some(terminal) = self.native.get_mut(&i) {
            terminal.launch()
        } else {
            let terms = self.tmux.as_mut().context("missing reserved window")?;
            let window = self.windows.get(&i).context("missing tmux launch")?;
            terms.launch(window.index)?;
            window.send(terms)
        }
    }

    pub(super) fn failed(&mut self, i: usize) -> bool {
        if let Some(terminal) = self.native.get_mut(&i) {
            terminal.failed()
        } else {
            self.tmux
                .as_ref()
                .is_some_and(|t| t.exited(self.windows[&i].index))
        }
    }

    pub(super) fn verified(&mut self, i: usize, pid: u32, uuid: &str) {
        // Once the writer is verified, report context problems separately.
        // A second launch could lose input or compete for its writer lock.
        if let (Some(terms), Some(window)) = (&mut self.tmux, self.windows.get(&i)) {
            if let Err(error) = terms.writer_verified(window.index) {
                self.warnings.push(format!(
                    "Could not reset tmux exit behavior for {uuid}. {error:#}"
                ));
            }
        }
        let Ok(env) = std::fs::read(format!("/proc/{pid}/environ")) else {
            self.warnings
                .push(format!("Could not verify the environment for {uuid}."));
            return;
        };
        let matches = if let Some(terminal) = self.native.get_mut(&i) {
            if let Err(error) = terminal.verified(pid, uuid, &env) {
                self.warnings.push(format!(
                    "Herdr tracking was not confirmed for {uuid}. {error:#}"
                ));
            }
            terminal.matches_environment(&env)
        } else {
            self.windows[&i].matches_environment(&env)
        };
        if !matches {
            self.warnings.push(format!("Launch environment changed for {uuid}. Check the original Codex wrapper and project settings."));
        }
    }

    pub(super) fn recover(&mut self, i: usize, exe: &Path, args: &[OsString]) -> Result<()> {
        if let Some(terminal) = self.native.get_mut(&i) {
            terminal.recover(args)
        } else {
            let terms = self.tmux.as_mut().context("missing reserved window")?;
            let window = self.windows.get_mut(&i).context("missing tmux launch")?;
            terms.recover(window.index, exe, &window.stage(args))?;
            window.send(terms)
        }
    }

    pub(super) fn writer(&self, i: usize, root: &Path) -> Result<u32> {
        if let Some(terminal) = self.native.get(&i) {
            let pid = supervisor::supervised_child(root, terminal.pid())?
                .context("waiting for native Codex")?;
            ensure!(
                std::fs::read_link(format!("/proc/{pid}/fd/0"))? == terminal.tty(),
                "resumed writer left its original terminal"
            );
            Ok(pid)
        } else {
            let pid = self
                .tmux
                .as_ref()
                .context("missing reserved window")?
                .pane_pid(self.windows[&i].index)?;
            Ok(supervisor::supervised_child(root, pid)?.unwrap_or(pid))
        }
    }
}
