//! Banked reset credits on the same verified ChatGPT login as the usage reader.
//! These are the operations behind Codex app-server's account/rateLimits/read
//! and account/rateLimitResetCredit/consume. Keep authentication and redirects
//! identical to usage, without starting an app-server or rotating a token.
use crate::{
    auth::Identity,
    cli::Cli,
    store::{require_registered_identity, Account, Store},
    usage_client::{self, Access, Response},
    usage_model,
};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs::File,
    path::Path,
    time::{Duration, Instant},
};

const CREDITS_URL: &str = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits";
const CONSUME_URL: &str = "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Expiry {
    At(i64),
    Never,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credit {
    pub id: String,
    pub expiry: Expiry,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    pub duration_minutes: Option<i64>,
    pub remaining_percent: f64,
    pub resets_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub plan: Option<String>,
    pub available_count: Option<u64>,
    // A missing list is distinct from a fetched, empty list. The server may
    // cap the list, so only available_count can report the total.
    pub credits: Option<Vec<Credit>>,
    pub windows: Vec<QuotaWindow>,
    /// All declared main windows were measured and the schedule is accounted for.
    #[serde(default)]
    pub complete_window_list: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail_error: Option<String>,
}

impl Snapshot {
    pub fn inventory_excludes(&self, id: &str) -> bool {
        match &self.credits {
            Some(list) => {
                Some(list.len() as u64) == self.available_count && !list.iter().any(|c| c.id == id)
            }
            None => self.available_count == Some(0),
        }
    }

    pub fn covered_durations(&self) -> &'static [i64] {
        match self.plan.as_deref() {
            Some("pro" | "prolite" | "promax") => &[10080],
            Some("plus" | "team" | "business") => &[300, 10080],
            _ => &[],
        }
    }

    /// A successful count-only reply is valid; a failed detail lookup is a
    /// separate condition that callers evaluating an expiry or spend must see.
    pub fn require_credit_details(&self) -> Result<()> {
        if let Some(error) = &self.detail_error {
            bail!("{error}");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Reset,
    AlreadyRedeemed,
    NothingToReset,
    NoCredit,
}

struct Target {
    access: Access,
    _lease: File,
}

impl Target {
    fn open(
        cli: &Cli,
        selected: &Account,
        authorize: impl FnOnce(&Store, &Account) -> Result<bool>,
    ) -> Result<Option<Self>> {
        let owner = require_registered_identity(selected.number, &selected.identity)?;
        let store = Store::open(cli)?;
        // Slots can move between a preview and its confirmation. Resolve the
        // actual subject and keep a shared home lease across the operation.
        let Some(saved) = store.account_for_identity(owner)? else {
            return Ok(None);
        };
        if !authorize(&store, &saved)? {
            return Ok(None);
        }
        let effective = store.effective_account(&saved, store.observe_live_account().as_ref());
        let lease = store.usage_lease(&effective.home)?;
        let access = Access::from_home(&effective.home, &saved.identity)?;
        Ok(Some(Self {
            access,
            _lease: lease,
        }))
    }
}

fn verify_report_owner(body: &Value, owner: &Identity) -> Result<()> {
    // The usage endpoint can echo the account plus membership identity; some
    // versions omit these fields. Always verify any supplied routing evidence.
    let user_id = owner.user_id.as_deref();
    let shared_user_id = user_id.is_some() && body["user_id"].is_string();
    for (key, expected) in [
        ("account_id", Some(owner.account_id.as_str())),
        ("user_id", user_id),
        (
            "email",
            if shared_user_id {
                None
            } else {
                owner.email.as_deref()
            },
        ),
    ] {
        if let Some(reported) = body.get(key).filter(|v| !v.is_null()) {
            let reported = reported.as_str().context("invalid Codex usage identity")?;
            if expected.is_some_and(|id| id != reported) {
                bail!("Codex returned usage for a different account");
            }
        }
    }
    Ok(())
}

fn usable_id(value: &str) -> bool {
    !value.trim().is_empty() && !value.chars().any(char::is_control)
}

fn available_credits(detail: &Value) -> Option<Vec<Credit>> {
    let mut seen = HashSet::new();
    let mut credits = Vec::new();
    for row in detail["credits"].as_array()? {
        if row["reset_type"] != "codex_rate_limits" || row["status"] != "available" {
            continue;
        }
        let Some(id) = row["id"].as_str().filter(|s| usable_id(s)) else {
            continue;
        };
        if !seen.insert(id) {
            // Conflicting representations of the same credit cannot safely
            // determine which expiry authorizes a timed redemption.
            return None;
        }
        let expiry = match row.get("expires_at") {
            Some(Value::Null) => Expiry::Never,
            Some(Value::String(timestamp)) => DateTime::parse_from_rfc3339(timestamp)
                .ok()
                .map(|dt| Expiry::At(dt.timestamp()))
                .unwrap_or(Expiry::Unknown),
            _ => Expiry::Unknown,
        };
        credits.push(Credit {
            id: id.to_owned(),
            expiry,
        });
    }
    credits.sort_by_key(|credit| match credit.expiry {
        Expiry::At(at) => (0, at),
        Expiry::Never => (1, 0),
        Expiry::Unknown => (2, 0),
    });
    Some(credits)
}

fn snapshot(mut usage: Response, detail_error: Option<String>) -> Result<Snapshot> {
    // Only the main rate_limit block is covered. An additional bucket may
    // even call itself "codex"; never allow its label to authorize spending.
    if let Some(body) = usage.body.as_object_mut() {
        body.remove("additional_rate_limits");
        body.remove("code_review_rate_limit");
    }
    let detail = &usage.body["rate_limit_reset_credits"];
    let credits = detail["available_count"]
        .as_u64()
        .and_then(|_| available_credits(detail));
    let rate = &usage.body["rate_limit"];
    let slots = [rate.get("primary_window"), rate.get("secondary_window")];
    let explicit_layout = slots.iter().all(Option::is_some);
    let reported = slots.into_iter().flatten().filter(|w| !w.is_null()).count();
    let usage = usage_model::parse(&usage, Utc::now())?;
    let windows = usage
        .windows
        .into_iter()
        .map(|w| QuotaWindow {
            duration_minutes: w
                .timing
                .window_seconds
                .filter(|s| s % 60 == 0)
                .map(|s| s / 60),
            remaining_percent: w.remaining_percent,
            resets_at: w.timing.resets_at_epoch_seconds,
        })
        .collect();
    let mut result = Snapshot {
        plan: usage.plan,
        available_count: usage.reset_credits_available,
        credits,
        windows,
        complete_window_list: false,
        detail_error,
    };
    let expected = result.covered_durations();
    result.complete_window_list = reported > 0
        && reported == result.windows.len()
        && usage.unmeasured_windows.is_empty()
        && result
            .windows
            .iter()
            .all(|w| w.duration_minutes.is_some() && w.resets_at.is_some())
        && (explicit_layout
            || (!expected.is_empty()
                && expected.iter().all(|period| {
                    result
                        .windows
                        .iter()
                        .any(|w| w.duration_minutes == Some(*period))
                })));
    Ok(result)
}

fn merge_credit_details(
    mut usage: Response,
    details: Result<Response>,
    owner: &Identity,
) -> Result<(Response, Option<String>)> {
    verify_report_owner(&usage.body, owner)?;
    let error = match details {
        Ok(detail) => {
            verify_report_owner(&detail.body, owner)?;
            let inventory = detail.body;
            if inventory["available_count"].as_u64().is_none() {
                "invalid available credit count".into()
            } else {
                let rows = &inventory["credits"];
                let valid = rows.is_null() || available_credits(&inventory).is_some();
                usage.body["rate_limit_reset_credits"] = inventory;
                if valid {
                    return Ok((usage, None));
                }
                "invalid or conflicting credit rows".into()
            }
        }
        Err(e) => format!("{e:#}"),
    };
    if let Some(summary) = usage.body["rate_limit_reset_credits"].as_object_mut() {
        // Keep the balance even if the separate lookup failed. Its placeholder
        // list cannot provide an identity or expiration for a credit.
        summary.remove("credits");
    }
    Ok((
        usage,
        Some(format!("Reset credit details unavailable: {error}")),
    ))
}

fn usage_with_details(
    access: &Access,
    client: &reqwest::blocking::Client,
) -> Result<(Response, Option<String>)> {
    let details = access.send(client.get(CREDITS_URL), "reset credit details");
    // Read the quota last, as close as possible to the execution decision.
    merge_credit_details(access.usage(client)?, details, &access.identity)
}

pub fn fetch_usage_with_credit_details(
    client: &reqwest::blocking::Client,
    home: &Path,
    expected: &Option<Identity>,
) -> Result<(Identity, Response, Option<String>)> {
    let access = Access::from_home(home, expected)?;
    fetch_usage_with_credit_details_for_access(client, access)
}

pub(crate) fn fetch_usage_with_credit_details_for_access(
    client: &reqwest::blocking::Client,
    access: Access,
) -> Result<(Identity, Response, Option<String>)> {
    let (response, detail_error) = usage_with_details(&access, client)?;
    Ok((access.identity, response, detail_error))
}

pub(crate) fn next_known_expiry(details: &Value) -> Option<i64> {
    if details["available_count"].as_u64()? == 0 {
        return None;
    }
    let now = Utc::now().timestamp();
    available_credits(details)?
        .iter()
        .filter_map(|c| match c.expiry {
            Expiry::At(at) if at > now => Some(at),
            _ => None,
        })
        .min()
}

fn read_target(target: &Target, client: &reqwest::blocking::Client) -> Result<Snapshot> {
    let (usage, detail_error) = usage_with_details(&target.access, client)?;
    snapshot(usage, detail_error)
}

pub fn read(cli: &Cli, account: &Account) -> Result<Snapshot> {
    let target = Target::open(cli, account, |_, _| Ok(true))?
        .context("reset account is no longer registered")?;
    read_target(&target, &usage_client::client()?)
}

fn consume_params(credit_id: &str, key: &str) -> Result<Value> {
    if !usable_id(credit_id) || !usable_id(key) {
        bail!("reset requires a specific credit and a nonempty redemption ID");
    }
    Ok(json!({"credit_id": credit_id, "redeem_request_id": key}))
}

fn parse_outcome(value: &Value) -> Result<Outcome> {
    serde_json::from_value(value["code"].clone()).map_err(|_| {
        anyhow::anyhow!(
            "Codex returned an unknown reset outcome; reconcile this redemption before retrying"
        )
    })
}

fn redeem_if_current(
    snapshot: &Snapshot,
    credit_id: &str,
    should_consume: impl FnOnce(&Snapshot) -> bool,
    submit: impl FnOnce() -> Result<Option<Outcome>>,
) -> Result<Option<Outcome>> {
    snapshot.require_credit_details()?;
    let still_available = snapshot.available_count.is_some_and(|count| count > 0)
        && snapshot.credits.as_ref().is_some_and(|credits| {
            credits.iter().any(|c| {
                c.id == credit_id
                    && !matches!(c.expiry, Expiry::At(at) if at <= Utc::now().timestamp())
            })
        });
    if !still_available || !should_consume(snapshot) {
        return Ok(None);
    }
    submit()
}

pub fn consume_if(
    cli: &Cli,
    account: &Account,
    credit_id: &str,
    key: &str,
    should_consume: impl FnOnce(&Snapshot) -> bool,
    authorize: impl FnOnce(&Store, &Account) -> Result<bool>,
    before_post: impl FnOnce() -> Result<()>,
) -> Result<Option<Outcome>> {
    let params = consume_params(credit_id, key)?;
    let Some(target) = Target::open(cli, account, |_, saved| Ok(saved.enabled))? else {
        return Ok(None);
    };
    let client = usage_client::client()?;
    let snapshot = read_target(&target, &client)?;
    let observed = Instant::now();
    let Target {
        access,
        _lease: lease,
    } = target;
    // Reacquire in registry -> home-lease order, never the reverse.
    drop(lease);
    let target = Target::open(cli, account, |store, saved| {
        if !saved.enabled {
            return Ok(false);
        }
        authorize(store, saved)
    })?;
    let Some(target) = target else {
        return Ok(None);
    };
    // Waiting for another registry operation must not turn a fresh decision
    // into a delayed redemption. A later tick can sample the new allowance.
    if observed.elapsed() > Duration::from_secs(10) || !access.same_credentials(&target.access) {
        return Ok(None);
    }
    redeem_if_current(&snapshot, credit_id, should_consume, || {
        let response = target.access.send_after(
            client.post(CONSUME_URL).json(&params),
            "reset redemption",
            before_post,
        )?;
        Ok(Some(parse_outcome(&response.body)?))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(mut usage: Response, details: Option<&Value>) -> Result<Snapshot> {
        if let Some(d) = details {
            usage.body["rate_limit_reset_credits"] = d.clone();
        }
        snapshot(usage, None)
    }

    fn wham(used: u8, count: Option<u64>) -> Response {
        Response {
            body: json!({
                "plan_type": "pro",
                "rate_limit": {"primary_window": {
                    "used_percent": used, "limit_window_seconds": 604800, "reset_at": 1999999999
                }},
                "rate_limit_reset_credits": {"available_count": count},
                "additional_rate_limits":[{"limit_name":"codex", "rate_limit":{
                    "primary_window":{"used_percent":100, "limit_window_seconds":18000}
                }}],
                "code_review_rate_limit":{"primary_window":{"used_percent":100}}
            }),
            headers: Default::default(),
        }
    }

    fn credit(id: &str) -> Value {
        json!({"id":id,"status":"available","reset_type":"codex_rate_limits",
               "granted_at":"2026-10-01T00:00:00Z"})
    }

    #[test]
    fn detailed_total_and_expiry_come_from_server_and_main_allowance_only() {
        let mut timed = credit("earliest");
        timed["expires_at"] = json!("2033-05-18T03:33:19Z");
        let mut never = credit("never");
        never["expires_at"] = Value::Null;
        let mut in_flight = credit("unusable");
        in_flight["status"] = json!("redeeming");
        let mut unknown_type = credit("future");
        unknown_type["reset_type"] = json!("future");
        let details = json!({"available_count":7, "credits":[never, timed, credit("unknown"), in_flight, unknown_type]});
        let s = fixture(wham(99, Some(8)), Some(&details)).unwrap();
        assert_eq!(s.available_count, Some(7));
        assert_eq!(s.windows.len(), 1);
        assert_eq!(s.windows[0].remaining_percent, 1.0);
        assert_eq!(s.windows[0].duration_minutes, Some(10080));
        assert_eq!(s.windows[0].resets_at, Some(1999999999));
        let credits = s.credits.unwrap();
        assert_eq!(credits.len(), 3);
        assert_eq!(credits[0].expiry, Expiry::At(1999999999));
        assert_eq!(credits[1].expiry, Expiry::Never);
        assert_eq!(credits[2].expiry, Expiry::Unknown);
    }

    #[test]
    fn replacement_evidence_requires_a_complete_measured_main_layout() {
        let core = wham(99, Some(2));
        assert!(fixture(core, None).unwrap().complete_window_list);
        let mut partial = wham(99, Some(2));
        partial.body["plan_type"] = json!("plus");
        assert!(!fixture(partial, None).unwrap().complete_window_list);
        for secondary in [
            json!({}),
            json!({"limit_window_seconds":18000}),
            json!({"used_percent":50}),
        ] {
            let mut incomplete = wham(99, Some(2));
            incomplete.body["rate_limit"]["secondary_window"] = secondary;
            assert!(!fixture(incomplete, None).unwrap().complete_window_list);
        }
        let mut explicit = wham(99, Some(2));
        explicit.body["plan_type"] = json!("plus");
        explicit.body["rate_limit"]["secondary_window"] = Value::Null;
        assert!(fixture(explicit, None).unwrap().complete_window_list);
    }

    #[test]
    fn preserves_zero_unknown_and_partial_detail_states() {
        let unknown = fixture(wham(99, None), None).unwrap();
        assert!(unknown.available_count.is_none() && unknown.credits.is_none());
        let summary = fixture(wham(99, Some(3)), None).unwrap();
        assert_eq!(summary.available_count, Some(3));
        assert!(summary.credits.is_none());
        for (rows, expected) in [(Value::Null, None), (json!([]), Some(vec![]))] {
            let d = json!({"available_count":0, "credits":rows});
            let s = fixture(wham(99, Some(3)), Some(&d)).unwrap();
            assert_eq!(s.available_count, Some(0));
            assert_eq!(s.credits, expected);
        }
        let d = json!({"available_count":2, "credits":[credit("one"),credit("one")]});
        let s = fixture(wham(99, None), Some(&d)).unwrap();
        assert_eq!(s.available_count, Some(2));
        assert!(s.credits.is_none());
    }

    #[test]
    fn failed_detail_read_keeps_summary_and_error_but_cannot_submit() {
        let owner = Identity {
            account_id: "test-account".into(),
            user_id: None,
            email: None,
            plan: None,
            legacy_hint_unusable: false,
        };
        let mut usage = wham(99, Some(2));
        usage.body["rate_limit_reset_credits"]["credits"] = json!([credit("stale")]);
        let (usage, error) = merge_credit_details(
            usage,
            Err(anyhow::anyhow!(
                "Codex reset credit details request failed (HTTP 503)"
            )),
            &owner,
        )
        .unwrap();
        let s = snapshot(usage, error).unwrap();
        assert_eq!(s.available_count, Some(2));
        assert_eq!(s.windows[0].remaining_percent, 1.0);
        assert!(s.credits.is_none());
        assert!(s
            .require_credit_details()
            .unwrap_err()
            .to_string()
            .contains("HTTP 503"));
        assert!(redeem_if_current(&s, "stale", |_| true, || panic!("sent")).is_err());

        let detail = |value| {
            Ok(Response {
                body: value,
                headers: Default::default(),
            })
        };
        for rows in [
            json!({"available_count": 2}),
            json!({"available_count": 2, "credits": null}),
        ] {
            let (usage, error) =
                merge_credit_details(wham(99, Some(1)), detail(rows), &owner).unwrap();
            let s = snapshot(usage, error).unwrap();
            assert_eq!(s.available_count, Some(2));
            assert!(s.credits.is_none() && s.require_credit_details().is_ok());
        }
        let malformed = json!({"available_count":2, "credits":"invalid"});
        let (usage, error) =
            merge_credit_details(wham(99, Some(1)), detail(malformed), &owner).unwrap();
        let s = snapshot(usage, error).unwrap();
        assert_eq!(s.available_count, Some(2));
        assert!(s.credits.is_none() && s.require_credit_details().is_err());
    }

    #[test]
    fn quota_recovery_skips_spending_even_when_previously_eligible() {
        let detail = json!({"available_count":1, "credits":[credit("selected")]});
        let guard = |snap: &Snapshot| snap.windows[0].remaining_percent <= 1.0;
        let original = fixture(wham(99, Some(1)), Some(&detail)).unwrap();
        assert!(guard(&original));
        let fresh = fixture(wham(93, Some(1)), Some(&detail)).unwrap();
        assert_eq!(
            redeem_if_current(&fresh, "selected", guard, || panic!("sent")).unwrap(),
            None
        );
        assert_eq!(
            redeem_if_current(&original, "other", guard, || panic!("sent")).unwrap(),
            None
        );
        assert_eq!(
            redeem_if_current(&original, "selected", guard, || Ok(Some(Outcome::Reset))).unwrap(),
            Some(Outcome::Reset)
        );
    }

    #[test]
    fn selector_only_shows_a_known_future_expiration_of_a_redeemable_credit() {
        let now = Utc::now().timestamp();
        let expiry = |seconds| {
            DateTime::from_timestamp(now + seconds, 0)
                .unwrap()
                .to_rfc3339()
        };
        let timed = |id: &str, seconds| {
            let mut d = credit(id);
            d["expires_at"] = json!(expiry(seconds));
            d
        };
        let mut spent = timed("spent", 10);
        spent["status"] = json!("redeemed");
        let mut other = timed("other", 20);
        other["reset_type"] = json!("future");
        let details = json!({"available_count": 8, "credits": [
            credit("unknown"), timed("later", 900), timed("first", 600), timed("past", -120), spent, other
        ]});
        assert_eq!(next_known_expiry(&details), Some(now + 600));
        assert_eq!(next_known_expiry(&json!({"available_count": 3})), None);
        assert_eq!(
            next_known_expiry(&json!({"available_count": 0, "credits": details["credits"]})),
            None
        );
    }

    #[test]
    fn consume_names_an_exact_credit_and_passes_through_one_redemption_id() {
        let key = "f80e7b01-38f3-4edd-9bc2-584251f4943e";
        let expected = json!({"credit_id":"a","redeem_request_id":key});
        assert_eq!(consume_params("a", key).unwrap(), expected);
        assert_eq!(consume_params("a", key).unwrap(), expected);
        assert!(consume_params("", key).is_err());
        assert!(consume_params("a", "").is_err());
        for (code, value) in [
            ("reset", Outcome::Reset),
            ("already_redeemed", Outcome::AlreadyRedeemed),
            ("nothing_to_reset", Outcome::NothingToReset),
            ("no_credit", Outcome::NoCredit),
        ] {
            assert_eq!(
                parse_outcome(&json!({"code":code,"windows_reset":1})).unwrap(),
                value
            );
        }
        assert!(parse_outcome(&json!({"code":"unknown"})).is_err());
    }

    #[test]
    fn rejects_different_member_in_same_workspace_or_wrong_workspace() {
        let owner = Identity {
            account_id: "one".into(),
            user_id: Some("user".into()),
            email: None,
            plan: None,
            legacy_hint_unusable: false,
        };
        assert!(
            verify_report_owner(&json!({"account_id":"other","user_id":"user"}), &owner).is_err()
        );
        assert!(
            verify_report_owner(&json!({"account_id":"one","user_id":"other"}), &owner).is_err()
        );
        assert!(verify_report_owner(&json!({"account_id":"one","user_id":"user"}), &owner).is_ok());
    }
}
