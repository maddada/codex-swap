//! A selected move never writes main credentials or the launch default.
use super::*;
use std::os::unix::ffi::OsStrExt;

#[derive(Clone)]
pub(super) struct Origin {
    pub slot: u32,
    pub key: String,
    pub terminal: Option<in_place::Target>,
    pub program: program::Program,
}

pub(super) fn origin(
    store: &Store,
    s: &Session,
    marker: Option<&supervisor::Launcher>,
) -> Result<Origin> {
    let pid = s.pid;
    let env = fs::read(format!("/proc/{pid}/environ")).context("read terminal environment")?;
    let home = env
        .split(|c| *c == 0)
        .find_map(|v| v.strip_prefix(b"CODEX_HOME="))
        .map(|v| Path::new(OsStr::from_bytes(v)).to_owned())
        .or_else(|| {
            env.split(|c| *c == 0)
                .find_map(|v| v.strip_prefix(b"HOME="))
                .map(|v| Path::new(OsStr::from_bytes(v)).join(".codex"))
        })
        .context("original terminal has neither CODEX_HOME nor HOME")?;
    ensure!(
        home.is_absolute(),
        "cannot determine original account directory"
    );
    let home = home.canonicalize()?;
    let account = if home == store.data.main_home {
        store
            .live_account()?
            .context("original main account is not registered")?
    } else {
        store
            .data
            .accounts
            .iter()
            .find(|a| a.home == home && a.share_history)
            .cloned()
            .context("original account has no registered shared history")?
    };
    let id = auth::verify(&home, &account.identity)?;
    Ok(Origin {
        slot: account.number,
        key: owner_key(&id)?,
        program: program::Program::inspect(pid, marker, &env)?,
        terminal: match marker {
            Some(m) if m.pane => terminals::Terminals::original_client(&store.root, s, &env)?,
            Some(m) => Some(in_place::Target {
                pid: m.pid,
                tty: s.tty.clone(),
                client: None,
                herdr: in_place::herdr(&env).is_some(),
            }),
            None => {
                ensure!(
                    in_place::herdr(&env).is_none(),
                    "Herdr needs an xswap supervisor; reopen with xswap run ACCOUNT --restartable -- resume UUID"
                );
                None
            }
        },
    })
}

fn scan(cli: &Cli, store: &Store) -> Result<(Vec<Plan>, Vec<String>)> {
    let mut eligible = Vec::new();
    let mut blocked = Vec::new();
    for pid in platform::codex_pids(&store.codex_bin(cli))? {
        match Plan::inspect_pids(cli, store, &[pid], true) {
            Ok(plan) => eligible.push(plan),
            Err(error) => {
                if let Some(reasons) = error.downcast_ref::<BlockedSessions>() {
                    blocked.extend(reasons.0.iter().cloned());
                } else {
                    blocked.push(discover::blocker(pid, format_args!("{error:#}")));
                }
            }
        }
    }
    Ok((eligible, blocked))
}

pub fn sessions(cli: &Cli, to: Option<&str>, pids: &[u32]) -> Result<()> {
    let store = Store::open(cli)?;
    if let Some(to) = to {
        let account = store.resolve(to)?;
        Store::require_enabled(&account)?;
        let mut selected = pids.to_vec();
        selected.sort_unstable();
        selected.dedup();
        let running = platform::codex_pids(&store.codex_bin(cli))?;
        ensure!(
            !selected.is_empty() && selected.iter().all(|p| running.contains(p)),
            "select current Codex PIDs from xswap sessions"
        );
        let plan = Plan::inspect_pids(cli, &store, &selected, true)?;
        eprintln!("{}", plan.switch(cli, store, account, None, None)?);
    } else {
        let (eligible, blocked) = scan(cli, &store)?;
        drop(store);
        let mut output = Vec::new();
        writeln!(
            output,
            "{} verified, {} blocked",
            eligible.len(),
            blocked.len()
        )?;
        for plan in &eligible {
            let s = &plan.sessions[0];
            writeln!(
                output,
                "PID {}  {:?}  slot {}  {}  {:?}  [{}]",
                s.pid,
                s.tty,
                plan.origins[0].slot,
                s.uuid,
                s.cwd,
                plan.route(0)
            )?;
        }
        for reason in blocked {
            writeln!(output, "Blocked: {reason}")?;
        }
        if eligible.iter().any(|p| !p.direct(0)) && executable(OsStr::new("tmux")).is_err() {
            writeln!(
                output,
                "Some sessions need tmux. Install it before moving those sessions."
            )?;
        }
        if !eligible.is_empty() {
            writeln!(
                output,
                "Move without changing defaults: xswap sessions --to ACCOUNT --pid PID [--pid PID ...]"
            )?;
        }
        if let Err(error) = io::stdout().lock().write_all(&output) {
            if error.kind() != io::ErrorKind::BrokenPipe {
                return Err(error.into());
            }
        }
    }
    Ok(())
}

pub fn pick(
    cli: &Cli,
    store: Store,
    target: Account,
    prompt: crate::dashboard::RestartPrompt,
) -> Result<String> {
    let (mut eligible, blocked) = scan(cli, &store)?;
    let root = store.root.clone();
    let home = store.data.main_home.clone();
    drop(store);
    let rows = eligible
        .iter()
        .map(|p| {
            let s = &p.sessions[0];
            format!(
                "PID {}  {}  #{}  {}  [{}]",
                s.pid,
                s.tty.display(),
                p.origins[0].slot,
                s.cwd.display(),
                p.route(0)
            )
        })
        .collect::<Vec<_>>();
    let Some((index, prompt)) = crate::dashboard::pick_session(prompt, &rows, &blocked)? else {
        return Ok("Session move cancelled.".into());
    };
    let store = Store::open(cli)?;
    ensure!(
        store.root == root
            && store.data.main_home == home
            && store.resolve(&target.number.to_string())? == target,
        "selection changed; retry"
    );
    eligible
        .remove(index)
        .switch(cli, store, target, None, Some(prompt))
}
