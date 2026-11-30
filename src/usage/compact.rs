use super::AccountUsage;
use crate::usage_model::{Usage, WindowTiming};
use anyhow::{Context, Result, bail, ensure};
use chrono::DateTime;
use serde::Deserialize;
use std::{
    fs::{File, OpenOptions},
    io::Read,
    path::Path,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    schema_version: u32,
    accounts: Vec<AccountUsage>,
}

pub(crate) fn read_snapshot(path: &Path) -> Result<Vec<AccountUsage>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).context("open usage snapshot")?;
    read_reports(file)
}

pub(crate) fn read_reports(file: File) -> Result<Vec<AccountUsage>> {
    const MAX_BYTES: u64 = 16 * 1024 * 1024;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "expected a regular usage snapshot file");
    ensure!(metadata.len() <= MAX_BYTES, "usage snapshot exceeds 16 MiB");
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "usage snapshot exceeds 16 MiB"
    );
    // Omit parser details: the user may have supplied a credential backup by mistake.
    let snapshot: Snapshot = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("expected an xswap usage --json report"))?;
    ensure!(
        snapshot.schema_version == 1,
        "unsupported usage snapshot version"
    );
    for (index, account) in snapshot.accounts.iter().enumerate() {
        if !valid_report(account) {
            bail!("invalid usage snapshot account at row {}", index + 1);
        }
    }
    Ok(snapshot.accounts)
}

fn valid_report(report: &AccountUsage) -> bool {
    let Ok(fetched) = DateTime::parse_from_rfc3339(&report.fetched_at) else {
        return false;
    };
    if report.number == Some(0) {
        return false;
    }
    match (&report.usage, &report.error) {
        (None, Some(error)) => !error.is_empty(),
        (Some(usage), None) => {
            usage.windows.iter().all(|w| {
                valid_timing(&w.timing, fetched.timestamp())
                    && w.used_percent >= 0.0
                    && (0.0..=100.0).contains(&w.remaining_percent)
                    && ((100.0 - w.used_percent).max(0.0) - w.remaining_percent).abs() < 1e-8
            }) && usage.unmeasured_windows.iter().all(|w| {
                valid_timing(w, fetched.timestamp())
                    && (w.window_seconds.is_some() || w.resets_at.is_some())
            })
        }
        _ => false,
    }
}

fn valid_timing(w: &WindowTiming, fetched: i64) -> bool {
    let kind_matches = match w.window_seconds {
        Some(18_000) => w.kind == "session",
        Some(604_800) => w.kind == "weekly",
        _ => matches!(w.kind.as_str(), "primary" | "secondary"),
    };
    let reset_matches = match (
        &w.resets_at,
        w.resets_at_epoch_seconds,
        w.reset_after_seconds,
    ) {
        (None, None, None) => true,
        (Some(text), Some(epoch), Some(delta)) => DateTime::parse_from_rfc3339(text)
            .is_ok_and(|reset| reset.timestamp() == epoch && (epoch - fetched).max(0) == delta),
        _ => false,
    };
    reset_matches && kind_matches && w.window_seconds.is_none_or(|duration| duration > 0)
}

pub(super) fn window_summary(window: &WindowTiming, left: Option<f64>) -> String {
    let period = match window.window_seconds {
        Some(18_000) => "5h".into(),
        Some(604_800) => "7d".into(),
        Some(seconds) => format!("{seconds}s"),
        None => "duration ?".into(),
    };
    let percentage = match left {
        Some(n) if n > 0.0 && n < 0.1 => "<0.1%".into(),
        Some(n) => format!("{n:.1}%"),
        None => "?".into(),
    };
    format!(
        "{} {} ({period}): {percentage} @ {}",
        window.scope.escape_default(),
        window.kind,
        window.resets_at.as_deref().unwrap_or("?").escape_default()
    )
}

fn quotas(usage: &Usage) -> String {
    let mut parts: Vec<_> = usage
        .windows
        .iter()
        .map(|w| window_summary(&w.timing, Some(w.remaining_percent)))
        .chain(
            usage
                .unmeasured_windows
                .iter()
                .map(|w| window_summary(w, None)),
        )
        .collect();
    if parts.is_empty() {
        parts.push("No quota windows reported".into());
    }
    if let Some(credits) = &usage.credits {
        let balance = if credits.unlimited == Some(true) {
            "unlimited".into()
        } else {
            credits
                .balance
                .map(|balance| balance.to_string())
                .unwrap_or_else(|| "?".into())
        };
        parts.push(format!("credits: {balance}"));
    }
    for warning in &usage.warnings {
        parts.push(format!("warning: {}", warning.escape_default()));
    }
    parts.join(" | ")
}

pub(super) fn print(reports: &[AccountUsage], snapshot: bool) {
    if snapshot {
        println!("Saved usage snapshot (values at fetch time)");
    }
    if reports.is_empty() {
        println!("No account reports.");
        return;
    }
    let fetched = if snapshot { "FETCHED AT\t" } else { "" };
    println!("ACCOUNT\tCORE QUOTA STATUS\t{fetched}SCOPE / WINDOW: LEFT @ RESET");
    for report in reports {
        let slot = report
            .number
            .map(|n| n.to_string())
            .unwrap_or_else(|| "main".into());
        let label = report
            .alias
            .as_deref()
            .or(report.email.as_deref())
            .map(|name| format!(" {}", name.escape_default()))
            .unwrap_or_default();
        let fetched = if snapshot {
            format!("{}\t", report.fetched_at.escape_default())
        } else {
            String::new()
        };
        if let Some(usage) = &report.usage {
            let status = if usage.allowed == Some(false) || usage.limit_reached == Some(true) {
                "limited"
            } else if usage.allowed == Some(true) {
                "allowed"
            } else if usage.limit_reached == Some(false) {
                "limit not reached"
            } else {
                "unknown"
            };
            println!("{slot}{label}\t{status}\t{fetched}{}", quotas(usage));
        } else if let Some(error) = &report.error {
            println!("{slot}{label}\terror\t{fetched}{}", error.escape_default());
        }
    }
}
