//! Selected-account usage for clients that already have a list snapshot.
//! stdin maps slot numbers to usageKey from list --json. The key binds a slot
//! to a member across moves between commands. No path or credential comes from stdin.
use crate::{
    cli::Cli,
    reset_client::{CREDITS_URL, verify_report_owner},
    store::{Account, Store, require_registered_identity},
    usage_client::{self, Access, ReadError, Response},
};
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::Read,
    time::{Duration, Instant},
};

pub(crate) fn prepare(store: &Store, account: &Account, key: &str) -> Result<Access, &'static str> {
    let saved =
        require_registered_identity(account.number, &account.identity).map_err(|_| "login")?;
    // A switch or login holds the exclusive lease. Contention and filesystem
    // errors say nothing about whether the account needs to sign in again.
    let _lease = store
        .usage_lease(&account.home)
        .map_err(|_| "unavailable")?;
    Access::for_owner(&account.home, saved, key)
}

pub(crate) fn show(cli: &Cli) -> Result<()> {
    // Leave room for one final 10-second pair and serialization before the
    // caller's 45-second timeout. Preserve finished rows on a slow network.
    let last_start = Instant::now() + Duration::from_secs(32);
    let selected: BTreeMap<u32, String> =
        serde_json::from_reader(std::io::stdin().lock().take(1024 * 1024))?;
    let store = Store::open(cli)?;
    let live = store.observe_live_account();
    let mut prepared = Vec::new();
    for account in &store.data.accounts {
        let number = account.number;
        let Some(key) = selected.get(&number) else {
            continue;
        };
        let account = store.effective_account(account, live.as_ref());
        let access = prepare(&store, &account, key);
        prepared.push((number, key, access));
    }
    drop(store);
    let client = usage_client::client()?;
    let accounts = super::bounded(prepared, |(number, key, access)| {
        let mut row = json!({"number":number,"usageKey":key});
        let access = match access {
            Ok(access) if Instant::now() < last_start => access,
            Ok(_) => {
                row["error"] = json!("unavailable");
                return row;
            }
            Err(error) => {
                row["error"] = json!(error);
                return row;
            }
        };
        // The two endpoints are independent. Keep a detail failure separate from quota.
        let (quota, fetched_at, credits) = std::thread::scope(|scope| {
            let details =
                scope.spawn(|| access.send(client.get(CREDITS_URL), "reset credit details"));
            (
                access.usage(&client),
                chrono::Utc::now(),
                details.join().expect("credit worker failed"),
            )
        });
        match checked(quota, &access) {
            Ok(body) => {
                row["usage"] = quota_fields(&body);
                row["fetchedAt"] = json!(fetched_at.to_rfc3339());
                match checked(credits, &access) {
                    Ok(body) => row["credits"] = credit_fields(&body),
                    Err(error) => row["creditError"] = json!(error),
                }
            }
            Err(error) => row["error"] = json!(error),
        }
        row
    });
    serde_json::to_writer(
        std::io::stdout().lock(),
        &json!({"schemaVersion":1, "accounts":accounts}),
    )?;
    Ok(())
}

fn checked(response: Result<Response>, access: &Access) -> Result<Value, &'static str> {
    let body = response
        .map_err(|error| match error.downcast_ref::<ReadError>() {
            Some(ReadError::Rejected) => "expired",
            Some(ReadError::Limited(_)) => "limited",
            Some(ReadError::Invalid(_)) => "invalid",
            None => "unavailable",
        })?
        .body;
    verify_report_owner(&body, &access.identity).map_err(|_| "identity")?;
    Ok(body)
}

// Project only fields used by the client. Never forward an endpoint body or headers.
fn windows(value: &Value) -> Value {
    let window = |v: &Value| {
        json!({
            "used_percent":v["used_percent"].as_f64(),
            "limit_window_seconds":v["limit_window_seconds"].as_i64(),
            "reset_at":v["reset_at"].as_i64(),
        })
    };
    json!({"primary_window":window(&value["primary_window"]), "secondary_window":window(&value["secondary_window"])})
}

fn quota_fields(value: &Value) -> Value {
    let extras: Vec<_> = value["additional_rate_limits"].as_array().into_iter().flatten().map(|extra|
        json!({"limit_name":extra["limit_name"].as_str(),"rate_limit":windows(&extra["rate_limit"])})
    ).collect();
    json!({
        "rate_limit":windows(&value["rate_limit"]),
        "additional_rate_limits":extras,
        "rate_limit_reset_credits":{"available_count":value["rate_limit_reset_credits"]["available_count"].as_u64()}
    })
}

fn credit_fields(value: &Value) -> Value {
    let credits = value["credits"].as_array().map(|items| items.iter().map(|item|{
        let expiry = &item["expires_at"];
        json!({"id": item["id"].as_str(), "status":item["status"].as_str(),
               "reset_type":item["reset_type"].as_str(),
               "expires_at":if expiry.is_string() || expiry.is_i64() || expiry.is_null() {expiry} else {&Value::Bool(false)}})
    }).collect::<Vec<_>>());
    json!({"credits":credits})
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keeps_scoped_windows_and_credit_ids_without_forwarding_private_fields() {
        let body = json!({"secret":"private","rate_limit_reset_credits":{"available_count":2},
            "additional_rate_limits":[{"limit_name":"model","rate_limit":{"secondary_window":{"used_percent":12,"secret":"private"}}}],
            "credits":[{"id":"voucher","expires_at":123,"secret":"private"}]});
        let usage = quota_fields(&body);
        let details = credit_fields(&body);
        assert_eq!(
            usage["additional_rate_limits"][0]["rate_limit"]["secondary_window"]["used_percent"],
            12.0
        );
        assert_eq!(usage["rate_limit_reset_credits"]["available_count"], 2);
        assert_eq!(details["credits"][0]["id"], "voucher");
        assert_eq!(details["credits"][0]["expires_at"], 123);
        assert!(!json!([usage, details]).to_string().contains("private"));
    }
}
