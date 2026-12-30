use crate::{
    auth::Identity,
    cli::{Cli, Output},
    store::{require_registered_identity, Account, Store},
    usage_client,
    usage_model::{self, Usage},
};
use anyhow::{bail, Result};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};

pub(crate) mod compact;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AccountUsage {
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) number: Option<u32>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) alias: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) email: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) user_id: Option<String>,
    pub(crate) fetched_at: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) usage: Option<Usage>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) error: Option<String>,
}

struct Target {
    number: Option<u32>,
    alias: Option<String>,
    home: PathBuf,
    identity: Option<Identity>,
}

impl From<Account> for Target {
    fn from(account: Account) -> Self {
        Self {
            number: Some(account.number),
            alias: account.alias,
            home: account.home,
            identity: account.identity,
        }
    }
}

fn report(
    target: Target,
    fetch: impl FnOnce(&Target) -> Result<(Identity, usage_client::Response, Option<String>)>,
) -> AccountUsage {
    let result = match target.number {
        Some(number) => {
            require_registered_identity(number, &target.identity).and_then(|_| fetch(&target))
        }
        None => fetch(&target),
    };
    let fetched = Utc::now();
    let (identity, usage, error) = match result {
        Ok((identity, response, warning)) => match usage_model::parse(&response, fetched) {
            Ok(mut usage) => {
                usage.warnings.extend(warning);
                (Some(identity), Some(usage), None)
            }
            Err(error) => (Some(identity), None, Some(format!("{error:#}"))),
        },
        Err(error) => (
            target
                .identity
                .clone()
                .filter(|identity| identity.has_owner()),
            None,
            Some(format!("{error:#}")),
        ),
    };
    let labels = identity.as_ref().or(target.identity.as_ref());
    AccountUsage {
        number: target.number,
        alias: target.alias,
        email: labels.and_then(|identity| identity.email.clone()),
        user_id: identity.as_ref().and_then(|i| i.user_id.clone()),
        account_id: identity.map(|identity| identity.account_id),
        fetched_at: usage_model::timestamp(fetched),
        usage,
        error,
    }
}

fn duration(seconds: i64) -> String {
    if seconds >= 86_400 {
        format!("{}d {}h", seconds / 86_400, seconds % 86_400 / 3600)
    } else if seconds >= 3600 {
        format!("{}h {}m", seconds / 3600, seconds % 3600 / 60)
    } else if seconds >= 60 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{seconds}s")
    }
}

fn human(report: &AccountUsage) {
    let name = report
        .alias
        .as_deref()
        .or(report.email.as_deref())
        .unwrap_or("original Codex home");
    let slot = report
        .number
        .map(|number| format!("{number} "))
        .unwrap_or_default();
    println!("{slot}{}", name.escape_default());
    if let Some(error) = &report.error {
        println!("  Error: {}", error.escape_default());
        return;
    }
    let Some(usage) = &report.usage else { return };
    for warning in &usage.warnings {
        println!("  Warning: {}", warning.escape_default());
    }
    if let Some(plan) = &usage.plan {
        println!("  Plan: {}", plan.escape_default());
    }
    if let Some(count) = usage.reset_credits_available {
        println!("  Reset credits: {count}");
    }
    if usage.allowed == Some(false) || usage.limit_reached == Some(true) {
        println!("  Account quota is currently limited.");
    }
    for window in &usage.unmeasured_windows {
        println!("  {}", compact::window_summary(window, None));
    }
    if usage.windows.is_empty() && usage.unmeasured_windows.is_empty() {
        println!("  No quota windows reported by Codex.");
    }
    for window in &usage.windows {
        let period = window
            .timing
            .window_seconds
            .map(duration)
            .unwrap_or_else(|| "duration unknown".into());
        println!(
            "  {} {} ({period}): {:.1}% used, {:.1}% left",
            window.timing.scope.escape_default(),
            window.timing.kind,
            window.used_percent,
            window.remaining_percent
        );
        match (&window.timing.resets_at, window.timing.reset_after_seconds) {
            (Some(reset), Some(seconds)) => {
                println!("    Resets {reset} (in {})", duration(seconds))
            }
            _ => println!("    Reset time not reported"),
        }
        if let Some(pacing) = &window.pacing {
            let status = match pacing.status.as_str() {
                "ahead" => "ahead (at least 10% projected spare)",
                "on_track" => "on track (less than 10% projected spare)",
                _ => "behind (quota exhausted before reset)",
            };
            println!(
                "    Estimated pace: {status}; projected {:.1}% used at reset",
                pacing.projected_used_percent
            );
            if let Some(seconds) = pacing.exhausts_in_seconds {
                println!(
                    "    Estimated exhaustion in {} at the current pace",
                    duration(seconds)
                );
            }
        } else {
            println!(
                "    Pace: not available (needs usage and an active, sufficiently elapsed window)"
            );
        }
    }
    if let Some(credits) = &usage.credits {
        if credits.unlimited == Some(true) {
            println!("  Extra usage credits: unlimited");
        } else if let Some(balance) = credits.balance {
            println!("  Extra usage credits: {balance}");
        } else if credits.has_credits == Some(false) {
            println!("  Extra usage credits: none");
        }
    }
    println!("  Fetched {}", report.fetched_at);
}

/// CDXC:AgentProviders 2026-09-06 DECISION:
/// User: implement standalone Codex usage percentages, quota windows, reset times and pacing using OpenUsage's Codex integration as the reference.
pub fn show(
    cli: &Cli,
    identifier: Option<&str>,
    all: bool,
    output: &Output,
    compact: bool,
    credit_expiry: bool,
) -> Result<()> {
    let store = Store::open(cli)?;
    let live = store.observe_live_account();
    let targets: Vec<Target> = if all {
        store
            .data
            .accounts
            .iter()
            .map(|account| store.effective_account(account, live.as_ref()).into())
            .collect()
    } else {
        vec![match store.selected(identifier)? {
            Some(account) => store.effective_account(&account, live.as_ref()).into(),
            None => Target {
                number: None,
                alias: None,
                home: store.data.main_home.clone(),
                identity: None,
            },
        }]
    };
    // Read each account's credentials under its short-lived shared lease and release the lease
    // immediately before any HTTPS request so long usage fetches never block concurrent switches
    // or logins on any account.
    let prepared: Vec<(Target, Result<usage_client::Access>)> = targets
        .into_iter()
        .map(|target| {
            let access = store
                .usage_lease(&target.home)
                .and_then(|_lease| usage_client::Access::from_home(&target.home, &target.identity));
            (target, access)
        })
        .collect();
    drop(store);
    let client = usage_client::client()?;
    let reports = fetch_reports_bounded(prepared, &client, credit_expiry);
    print_reports(reports, output.json, compact, false)
}

const MAX_CONCURRENT_USAGE_FETCHES: usize = 4;

fn fetch_reports_bounded(
    prepared: Vec<(Target, Result<usage_client::Access>)>,
    client: &reqwest::blocking::Client,
    credit_expiry: bool,
) -> Vec<AccountUsage> {
    let count = prepared.len();
    if count <= 1 {
        return prepared
            .into_iter()
            .map(|(target, access)| {
                report(target, |_| {
                    let access = access?;
                    if credit_expiry {
                        crate::reset_client::fetch_usage_with_credit_details_for_access(
                            client, access,
                        )
                    } else {
                        usage_client::fetch_access(client, access)
                            .map(|(identity, response)| (identity, response, None))
                    }
                })
            })
            .collect();
    }
    let slots: Vec<std::sync::Mutex<Option<(Target, Result<usage_client::Access>)>>> = prepared
        .into_iter()
        .map(|item| std::sync::Mutex::new(Some(item)))
        .collect();
    let results: Vec<std::sync::Mutex<Option<AccountUsage>>> =
        (0..count).map(|_| std::sync::Mutex::new(None)).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let workers = count.min(MAX_CONCURRENT_USAGE_FETCHES);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let idx = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if idx >= count {
                    break;
                }
                let Some((target, access)) = slots[idx].lock().ok().and_then(|mut s| s.take())
                else {
                    continue;
                };
                let row = report(target, |_| {
                    let access = access?;
                    if credit_expiry {
                        crate::reset_client::fetch_usage_with_credit_details_for_access(
                            client, access,
                        )
                    } else {
                        usage_client::fetch_access(client, access)
                            .map(|(identity, response)| (identity, response, None))
                    }
                });
                if let Ok(mut out) = results[idx].lock() {
                    *out = Some(row);
                }
            });
        }
    });
    results
        .into_iter()
        .filter_map(|slot| slot.into_inner().ok().flatten())
        .collect()
}

pub fn show_snapshot(path: &Path) -> Result<()> {
    let reports = compact::read_snapshot(path)?;
    print_reports(reports, false, true, true)
}

fn print_reports(
    reports: Vec<AccountUsage>,
    json_output: bool,
    compact: bool,
    snapshot: bool,
) -> Result<()> {
    let failures = reports
        .iter()
        .filter(|report| report.error.is_some())
        .count();
    if json_output {
        serde_json::to_writer_pretty(
            std::io::stdout().lock(),
            &json!({"schemaVersion": 1, "accounts": reports}),
        )?;
        println!();
    } else if compact {
        compact::print(&reports, snapshot);
    } else if reports.is_empty() {
        println!("No saved accounts. Use xswap add or xswap add --login.");
    } else {
        for report in &reports {
            human(report);
        }
    }
    if failures > 0 {
        bail!("usage unavailable for {failures} account(s)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_usage_batch_reports_incomplete_setup_and_keeps_healthy_results() {
        let identity = Identity {
            account_id: "workspace-1".into(),
            user_id: Some("user-1".into()),
            email: Some("first@example.test".into()),
            plan: None,
            legacy_hint_unusable: false,
        };
        let mut ownerless = identity.clone();
        ownerless.user_id = None;
        ownerless.email = None;
        let mut unresolved = ownerless.clone();
        unresolved.email = Some("stored-label@example.test".into());
        unresolved.legacy_hint_unusable = true;
        let mut targets = Vec::new();
        for (number, owner) in [
            (1, Some(identity.clone())),
            (2, None),
            (3, Some(ownerless)),
            (4, Some(unresolved)),
        ] {
            targets.push(
                Account {
                    number,
                    alias: Some(format!("slot-{number}")),
                    home: PathBuf::from("unused-synthetic-home"),
                    managed: true,
                    share_history: false,
                    identity: owner,
                    enabled: true,
                }
                .into(),
            );
        }
        targets.push(Target {
            number: None,
            alias: None,
            home: PathBuf::from("unused-main-home"),
            identity: None,
        });
        let mut fetched = Vec::new();
        let reports: Vec<_> = targets.into_iter().map(|target| report(target, |target| {
            fetched.push(target.number);
            Ok((
                identity.clone(),
                usage_client::Response {
                    body: json!({"rate_limit": {"allowed": true, "primary_window": {"used_percent": 12.0, "limit_window_seconds": 18000}}}),
                    headers: Default::default(),
                },
                None,
            ))
        })).collect();
        assert_eq!(fetched, vec![Some(1), None]);
        assert_eq!(reports.len(), 5);
        assert!(reports[0].error.is_none());
        assert_eq!(
            reports[0].usage.as_ref().unwrap().windows[0].used_percent,
            12.0
        );
        for report in &reports[1..4] {
            assert!(report
                .error
                .as_deref()
                .unwrap()
                .contains("setup is incomplete"));
            assert!(report.usage.is_none());
            assert!(report.account_id.is_none());
        }
        assert!(reports[1].email.is_none());
        assert!(reports[2].email.is_none());
        assert_eq!(
            reports[3].email.as_deref(),
            Some("stored-label@example.test")
        );
        assert!(reports[4].error.is_none());
        assert!(reports[4].usage.is_some());
    }
}

#[cfg(test)]
mod additional_limit_json_regressions {
    use super::*;
    use chrono::DateTime;
    use reqwest::header::HeaderMap;

    #[test]
    fn additional_limits_account_json_keeps_windows_and_sanitized_warnings() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let usage = usage_model::parse(
            &usage_client::Response {
                headers: HeaderMap::new(),
                body: json!({
                    "rate_limit": {"primary_window": {"used_percent": 20}},
                    "additional_rate_limits": [
                        null,
                        {"limit_name": "healthy", "rate_limit": {"primary_window": {"used_percent": 30}}},
                        {"limit_name": "SYNTHETIC_PRIVATE_MARKER\n", "rate_limit": {"primary_window": {"used_percent": "SYNTHETIC_PRIVATE_MARKER\n"}}}
                    ]
                }),
            },
            now,
        )
        .unwrap();
        let report = AccountUsage {
            number: Some(1),
            alias: None,
            email: None,
            account_id: None,
            user_id: None,
            fetched_at: usage_model::timestamp(now),
            usage: Some(usage),
            error: None,
        };
        let json = json!({"schemaVersion": 1, "accounts": [report]});
        let account = &json["accounts"][0];
        assert!(account["error"].is_null());
        assert_eq!(account["usage"]["windows"][0]["usedPercent"], 20.0);
        assert_eq!(account["usage"]["windows"][1]["usedPercent"], 30.0);
        let warnings = account["usage"]["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].as_str().unwrap().contains("entry 1"));
        assert!(warnings[1].as_str().unwrap().contains("entry 3"));
        assert!(!json.to_string().contains("SYNTHETIC_PRIVATE_MARKER"));
    }
}

#[cfg(test)]
mod credit_header_output_regressions {
    use super::*;
    use reqwest::header::HeaderMap;
    use std::process::Command;

    #[test]
    fn credit_header_reaches_json_and_human_output() {
        const CHILD: &str = "XSWAP_TEST_CREDIT_HEADER_OUTPUT";
        if std::env::var_os(CHILD).is_some() {
            let mut headers = HeaderMap::new();
            headers.insert("x-codex-credits-balance", "12.5".parse().unwrap());
            let fetched = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
            let report = AccountUsage {
                number: None,
                alias: Some("offline fixture".into()),
                email: None,
                account_id: None,
                user_id: None,
                fetched_at: usage_model::timestamp(fetched),
                usage: Some(
                    usage_model::parse(
                        &usage_client::Response {
                            body: json!({}),
                            headers,
                        },
                        fetched,
                    )
                    .unwrap(),
                ),
                error: None,
            };
            human(&report);
            println!(
                "CREDIT_HEADER_JSON:{}",
                serde_json::to_string(&json!({"schemaVersion": 1, "accounts": [report]})).unwrap()
            );
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "usage::credit_header_output_regressions::credit_header_reaches_json_and_human_output", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("  Extra usage credits: 12.5"), "{stdout}");
        let json = stdout
            .lines()
            .find_map(|line| line.strip_prefix("CREDIT_HEADER_JSON:"))
            .unwrap();
        let output: serde_json::Value = serde_json::from_str(json).unwrap();
        assert_eq!(output["schemaVersion"], 1);
        assert_eq!(output["accounts"][0]["usage"]["credits"]["balance"], 12.5);
        assert!(output["accounts"][0]["usage"]["credits"]["hasCredits"].is_null());
        assert!(output["accounts"][0]["usage"]["credits"]["unlimited"].is_null());
        assert_eq!(
            output["accounts"][0]["fetchedAt"],
            usage_model::timestamp(chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap())
        );
    }
}
