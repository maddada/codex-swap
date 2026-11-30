use crate::usage_client::Response;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    #[serde(deserialize_with = "Option::deserialize")]
    pub plan: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub allowed: Option<bool>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub limit_reached: Option<bool>,
    pub windows: Vec<Window>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmeasured_windows: Vec<WindowTiming>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub credits: Option<Credits>,
    /// Account-wide count of available manual rate-limit resets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_credits_available: Option<u64>,
    /// Earliest known expiry among the available credit rows returned by Codex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_known_credit_expiry_epoch_seconds: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Credits {
    #[serde(deserialize_with = "Option::deserialize")]
    pub balance: Option<f64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub has_credits: Option<bool>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub unlimited: Option<bool>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Window {
    #[serde(flatten)]
    pub timing: WindowTiming,
    pub used_percent: f64,
    pub remaining_percent: f64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub pacing: Option<Pacing>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowTiming {
    pub scope: String,
    pub kind: String,
    #[serde(deserialize_with = "Option::deserialize")]
    pub window_seconds: Option<i64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub resets_at: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub resets_at_epoch_seconds: Option<i64>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub reset_after_seconds: Option<i64>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Pacing {
    pub status: String,
    pub elapsed_percent: f64,
    pub projected_used_percent: f64,
    pub projected_remaining_percent: f64,
    #[serde(deserialize_with = "Option::deserialize")]
    pub exhausts_in_seconds: Option<i64>,
}

pub fn timestamp(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        .filter(|value| value.is_finite())
}

fn integer(value: &Value, field: &str) -> Result<Option<i64>> {
    if value.is_null() {
        return Ok(None);
    }
    let value = number(value).with_context(|| format!("invalid Codex usage {field}"))?;
    if value < 0.0 || value >= i64::MAX as f64 || value.fract() != 0.0 {
        bail!("invalid Codex usage {field}");
    }
    Ok(Some(value as i64))
}

/// OpenUsage's pacing model projects the current window's burn rate, waiting at least 60 seconds or 1% of the window before projecting.
fn pace(used: f64, seconds: i64, reset: i64, now: i64) -> Option<Pacing> {
    let elapsed = seconds as f64 - (reset - now) as f64;
    if seconds <= 0 || used <= 0.0 || now >= reset || elapsed < 60.0_f64.max(seconds as f64 * 0.01)
    {
        return None;
    }
    let projected = used / elapsed * seconds as f64;
    let status = if used >= 100.0 || projected > 100.0 {
        "behind"
    } else if projected > 90.0 {
        "on_track"
    } else {
        "ahead"
    };
    let eta = (100.0 - used) / (used / elapsed);
    Some(Pacing {
        status: status.into(),
        elapsed_percent: elapsed / seconds as f64 * 100.0,
        projected_used_percent: projected,
        projected_remaining_percent: (100.0 - projected).max(0.0),
        exhausts_in_seconds: (status == "behind" && eta > 0.0 && eta < (reset - now) as f64)
            .then_some(eta.ceil() as i64),
    })
}

fn window_timing(
    scope: &str,
    slot: &str,
    value: &Value,
    now: DateTime<Utc>,
) -> Result<WindowTiming> {
    let seconds = integer(&value["limit_window_seconds"], "window duration")?;
    if seconds == Some(0) {
        bail!("Codex usage window duration must be positive");
    }
    let reset = match integer(&value["reset_at"], "reset time")? {
        Some(reset) => Some(reset),
        None => integer(&value["reset_after_seconds"], "reset duration")?
            .map(|seconds| {
                now.timestamp()
                    .checked_add(seconds)
                    .context("Codex usage reset time is too large")
            })
            .transpose()?,
    };
    let resets_at = reset
        .map(|reset| {
            DateTime::from_timestamp(reset, 0)
                .map(timestamp)
                .context("Codex usage reset time is outside the supported range")
        })
        .transpose()?;
    // CDXC:AgentProviders 2026-09-06 WHY:
    // Codex can put a sole weekly quota in primary_window, so the reported duration owns its label; missing durations stay unknown instead of inventing a five-hour window.
    let kind = match seconds {
        Some(18_000) => "session",
        Some(604_800) => "weekly",
        _ => slot,
    };
    Ok(WindowTiming {
        scope: scope.to_owned(),
        kind: kind.to_owned(),
        window_seconds: seconds,
        resets_at,
        resets_at_epoch_seconds: reset,
        reset_after_seconds: reset.map(|reset| (reset - now.timestamp()).max(0)),
    })
}

fn windows(
    scope: &str,
    rate: &Value,
    response: Option<&Response>,
    now: DateTime<Utc>,
) -> Result<(Vec<Window>, Vec<WindowTiming>)> {
    if !rate.is_null() && !rate.is_object() {
        bail!("Codex usage contains an invalid rate limit");
    }
    let mut windows = Vec::new();
    let mut unmeasured = Vec::new();
    for slot in ["primary", "secondary"] {
        let value = &rate[format!("{slot}_window")];
        if !value.is_null() && !value.is_object() {
            bail!("Codex usage contains an invalid quota window");
        }
        let used = number(&value["used_percent"]).or_else(|| {
            response.and_then(|response| {
                response
                    .headers
                    .get(format!("x-codex-{slot}-used-percent"))?
                    .to_str()
                    .ok()?
                    .parse::<f64>()
                    .ok()
            })
        });
        let Some(used) = used else {
            if !value["used_percent"].is_null() {
                bail!("Codex usage contains an invalid used percentage");
            }
            // Keep a server-reported period/reset even when its percentage is unknown.
            // Older reports omitted these entries, including ones with unusable timing.
            if let Ok(timing) = window_timing(scope, slot, value, now) {
                if timing.window_seconds.is_some() || timing.resets_at.is_some() {
                    unmeasured.push(timing);
                }
            }
            continue;
        };
        if !used.is_finite() || used < 0.0 {
            bail!("Codex usage contains an invalid used percentage");
        }
        let timing = window_timing(scope, slot, value, now)?;
        let pacing = timing
            .window_seconds
            .zip(timing.resets_at_epoch_seconds)
            .and_then(|(seconds, reset)| pace(used, seconds, reset, now.timestamp()));
        windows.push(Window {
            timing,
            used_percent: used,
            remaining_percent: (100.0 - used).max(0.0),
            pacing,
        });
    }
    Ok((windows, unmeasured))
}

pub fn parse(response: &Response, now: DateTime<Utc>) -> Result<Usage> {
    let body = &response.body;
    let rate = &body["rate_limit"];
    let (mut all, mut unmeasured_windows) = windows("codex", rate, Some(response), now)?;
    let mut warnings = Vec::new();
    if let Some(limits) = body["additional_rate_limits"].as_array() {
        for (index, limit) in limits.iter().enumerate() {
            if !limit.is_object() || limit["rate_limit"].is_null() {
                warnings.push(format!(
                    "Skipped additional_rate_limits entry {}: missing or invalid rate limit",
                    index + 1
                ));
                continue;
            }
            let scope = limit["limit_name"]
                .as_str()
                .or_else(|| limit["metered_feature"].as_str())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("additional_{}", index + 1));
            match windows(&scope, &limit["rate_limit"], None, now) {
                Ok((windows, unmeasured)) => {
                    all.extend(windows);
                    unmeasured_windows.extend(unmeasured);
                }
                Err(error) => warnings.push(format!(
                    "Skipped additional_rate_limits entry {}: {error}",
                    index + 1
                )),
            }
        }
    } else if !body["additional_rate_limits"].is_null() {
        warnings.push("Skipped additional_rate_limits: expected an array".into());
    }
    let (review, unmeasured) = windows("code_review", &body["code_review_rate_limit"], None, now)?;
    all.extend(review);
    unmeasured_windows.extend(unmeasured);
    let has_credits = body["credits"]["has_credits"].as_bool();
    let unlimited = body["credits"]["unlimited"].as_bool();
    let balance = number(&body["credits"]["balance"])
        .or_else(|| (has_credits == Some(false)).then_some(0.0))
        .or_else(|| {
            let header = response
                .headers
                .get("x-codex-credits-balance")?
                .to_str()
                .ok()?;
            number(&Value::String(header.to_owned()))
        });
    let has_credit_data = balance.is_some() || has_credits.is_some() || unlimited.is_some();
    let credits = (body["credits"].is_object() || has_credit_data).then_some(Credits {
        balance,
        has_credits,
        unlimited,
    });
    // The detail list can be omitted or capped. Only available_count is authoritative.
    let reset_summary = &body["rate_limit_reset_credits"];
    let reset_credits_available = reset_summary["available_count"]
        .as_i64()
        .and_then(|n| u64::try_from(n).ok());
    if !reset_summary.is_null() && reset_credits_available.is_none() {
        warnings.push("Reset credits: valid available count not reported".into());
    }
    if all.is_empty()
        && unmeasured_windows.is_empty()
        && !has_credit_data
        && !rate.is_object()
        && reset_credits_available.is_none()
    {
        bail!("Codex usage API returned no recognized usage data");
    }
    Ok(Usage {
        plan: body["plan_type"].as_str().map(str::to_owned),
        allowed: rate["allowed"].as_bool(),
        limit_reached: rate["limit_reached"].as_bool(),
        windows: all,
        unmeasured_windows,
        credits,
        reset_credits_available,
        next_known_credit_expiry_epoch_seconds: crate::reset_client::next_known_expiry(
            reset_summary,
        ),
        warnings,
    })
}

#[cfg(test)]
mod additional_limit_regressions {
    use super::*;
    use reqwest::header::HeaderMap;
    use serde_json::json;

    fn rate(used: f64) -> Value {
        json!({"primary_window": {
            "used_percent": used,
            "limit_window_seconds": 18_000,
            "reset_after_seconds": 9_000
        }})
    }

    fn limit(scope: &str, used: f64) -> Value {
        json!({"limit_name": scope, "rate_limit": rate(used)})
    }

    fn parse_body(body: Value) -> Result<Usage> {
        parse(
            &Response {
                headers: HeaderMap::new(),
                body,
            },
            DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
        )
    }

    #[test]
    fn reset_credit_summary_uses_the_server_count_including_zero() {
        for count in [0_u64, 3, 9_007_199_254_740_993] {
            let usage = parse_body(json!({
                "rate_limit_reset_credits": {"available_count": count, "credits": []}
            }))
            .unwrap();
            assert_eq!(usage.reset_credits_available, Some(count));
            let snapshot = serde_json::to_value(&usage).unwrap();
            assert_eq!(snapshot["resetCreditsAvailable"], count);
            assert_eq!(
                serde_json::from_value::<Usage>(snapshot)
                    .unwrap()
                    .reset_credits_available,
                Some(count)
            );
        }
    }

    #[test]
    fn missing_or_malformed_reset_count_preserves_other_usage() {
        let old =
            parse_body(json!({"rate_limit": rate(20.0), "credits":{"balance":"18"}})).unwrap();
        let snapshot = serde_json::to_value(&old).unwrap();
        assert!(snapshot.get("resetCreditsAvailable").is_none());
        assert!(
            serde_json::from_value::<Usage>(snapshot)
                .unwrap()
                .reset_credits_available
                .is_none()
        );
        for summary in [
            json!(null),
            json!({"credits": []}),
            json!({"available_count": -1}),
            json!({"available_count": 1.5}),
            json!({"available_count": "4"}),
        ] {
            let usage = parse_body(json!({
                "rate_limit": rate(20.0), "rate_limit_reset_credits": summary,
                "credits": {"balance":"18"}
            }))
            .unwrap();
            assert_eq!(usage.reset_credits_available, None);
            assert_eq!(usage.windows[0].remaining_percent, 80.0);
            assert_eq!(usage.credits.unwrap().balance, Some(18.0));
            assert_eq!(usage.warnings.is_empty(), summary.is_null());
        }
    }

    fn invalid_rates() -> Vec<Value> {
        let mut invalid = vec![
            json!("invalid"),
            json!({"primary_window": "invalid"}),
            json!({"primary_window": rate(30.0)["primary_window"], "secondary_window": false}),
        ];
        for (field, value) in [
            ("used_percent", json!("NaN")),
            ("used_percent", json!("Infinity")),
            ("used_percent", json!("SYNTHETIC_PRIVATE_MARKER\n")),
            ("used_percent", json!(-1)),
            ("limit_window_seconds", json!(0)),
            ("limit_window_seconds", json!(-1)),
            ("limit_window_seconds", json!(1.5)),
            ("reset_after_seconds", json!(9_223_372_036_854_774_784_u64)),
            ("reset_at", json!(300_000_000_000_000_i64)),
        ] {
            let mut bad = rate(30.0);
            bad["primary_window"][field] = value;
            invalid.push(bad);
        }
        invalid
    }

    #[test]
    fn additional_limits_skip_null_and_nonobject_entries_around_healthy_siblings() {
        let usage = parse_body(json!({
            "rate_limit": rate(20.0),
            "additional_rate_limits": [
                null,
                limit("GPT-5.3-Codex-Spark", 30.0),
                "invalid",
                12,
                false,
                limit("other-model", 40.0)
            ]
        }))
        .unwrap();
        assert_eq!(usage.windows.len(), 3);
        assert_eq!(usage.warnings.len(), 4);
        for (window, (scope, used)) in usage.windows.iter().zip([
            ("codex", 20.0),
            ("GPT-5.3-Codex-Spark", 30.0),
            ("other-model", 40.0),
        ]) {
            assert_eq!(window.timing.scope, scope);
            assert_eq!(window.used_percent, used);
            assert_eq!(window.timing.window_seconds, Some(18_000));
            assert_eq!(window.timing.resets_at_epoch_seconds, Some(1_800_009_000));
            assert_eq!(window.timing.reset_after_seconds, Some(9_000));
        }
    }

    #[test]
    fn additional_limits_bound_nested_validation_errors_to_each_entry() {
        let mut bad_entries = vec![json!({}), json!({"rate_limit": null})];
        bad_entries.extend(
            invalid_rates().into_iter().map(
                |rate| json!({"limit_name": "SYNTHETIC_PRIVATE_MARKER\n", "rate_limit": rate}),
            ),
        );
        for bad in bad_entries {
            let usage = parse_body(json!({
                "rate_limit": rate(20.0),
                "additional_rate_limits": [
                    bad.clone(), limit("healthy-one", 30.0), bad, limit("healthy-two", 40.0)
                ]
            }))
            .unwrap();
            assert_eq!(usage.windows.len(), 3);
            assert_eq!(usage.windows[0].used_percent, 20.0);
            assert_eq!(usage.windows[1].timing.scope, "healthy-one");
            assert_eq!(usage.windows[1].used_percent, 30.0);
            assert_eq!(usage.windows[2].timing.scope, "healthy-two");
            assert_eq!(usage.windows[2].used_percent, 40.0);
            assert_eq!(usage.warnings.len(), 2);
            assert!(usage.warnings[0].contains("entry 1"));
            assert!(usage.warnings[1].contains("entry 3"));
            assert!(
                !usage
                    .warnings
                    .join(" ")
                    .contains("SYNTHETIC_PRIVATE_MARKER")
            );
        }
    }

    #[test]
    fn additional_limits_optional_field_shapes_preserve_core_and_code_review() {
        for optional in [
            None,
            Some(Value::Null),
            Some(json!({})),
            Some(json!("invalid")),
            Some(json!(false)),
        ] {
            let warns = optional.as_ref().is_some_and(|value| !value.is_null());
            let mut body = json!({"rate_limit": rate(20.0), "code_review_rate_limit": rate(50.0)});
            if let Some(optional) = optional {
                body["additional_rate_limits"] = optional;
            }
            let usage = parse_body(body).unwrap();
            assert_eq!(usage.windows.len(), 2);
            assert_eq!(usage.windows[0].timing.scope, "codex");
            assert_eq!(usage.windows[1].timing.scope, "code_review");
            assert_eq!(usage.warnings.len(), usize::from(warns));
        }
    }

    #[test]
    fn timed_unmeasured_core_and_model_windows_keep_resets_without_inventing_usage() {
        let usage = parse_body(json!({
            "rate_limit": {"primary_window": {"used_percent": null,"limit_window_seconds": 604800, "reset_after_seconds": 100}},
            "additional_rate_limits": [
                limit("measured", 100.0),
                {"metered_feature": "unmeasured", "rate_limit": {"secondary_window": {"reset_after_seconds": 120}}}
            ]
        })).unwrap();
        assert_eq!(usage.windows.len(), 1);
        assert_eq!(usage.windows[0].remaining_percent, 0.0);
        assert_eq!(usage.unmeasured_windows.len(), 2);
        let core = &usage.unmeasured_windows[0];
        assert_eq!(
            (&*core.scope, &*core.kind, core.reset_after_seconds),
            ("codex", "weekly", Some(100))
        );
        let model = &usage.unmeasured_windows[1];
        assert_eq!(
            (&*model.scope, &*model.kind, model.reset_after_seconds),
            ("unmeasured", "secondary", Some(120))
        );
        let value = serde_json::to_value(usage).unwrap();
        assert_eq!(value["windows"][0]["scope"], "measured");
        assert!(
            value["unmeasuredWindows"][0]
                .get("remainingPercent")
                .is_none()
        );
    }

    #[test]
    fn additional_limits_keep_scope_precedence_and_original_ordinals() {
        let usage = parse_body(json!({"additional_rate_limits": [
            null,
            {"rate_limit": rate(20.0)},
            {"metered_feature": "feature", "rate_limit": rate(30.0)},
            {"limit_name": "named", "metered_feature": "feature", "rate_limit": rate(40.0)}
        ]}))
        .unwrap();
        let scopes: Vec<_> = usage
            .windows
            .iter()
            .map(|window| window.timing.scope.as_str())
            .collect();
        assert_eq!(scopes, ["additional_2", "feature", "named"]);
    }

    #[test]
    fn additional_limits_do_not_hide_malformed_core_or_code_review() {
        for bad in invalid_rates() {
            for key in ["rate_limit", "code_review_rate_limit"] {
                let mut body = json!({
                    "rate_limit": rate(20.0),
                    "additional_rate_limits": [limit("healthy", 30.0)]
                });
                body[key] = bad.clone();
                assert!(parse_body(body).is_err(), "malformed {key} must fail");
            }
        }
    }

    #[test]
    fn additional_limits_unusable_response_still_has_no_recognized_data() {
        for optional in [
            json!("invalid"),
            json!([null, "invalid", {}, {"rate_limit": null}]),
            json!([{ "rate_limit": {"primary_window": {"used_percent": "NaN"}} }]),
            json!([{ "rate_limit": {"primary_window": null} }]),
        ] {
            let error = parse_body(json!({"additional_rate_limits": optional}))
                .err()
                .expect("no usable windows or account data must fail");
            assert!(error.to_string().contains("no recognized usage data"));
        }
    }

    #[test]
    fn additional_limits_absent_windows_do_not_invent_usage_or_warnings() {
        let usage = parse_body(json!({
            "rate_limit": rate(20.0),
            "additional_rate_limits": [
                {"rate_limit": {}},
                {"rate_limit": {"primary_window": null}},
                {"rate_limit": {"primary_window": {"used_percent": null}}},
                {"rate_limit": {"primary_window": {"limit_window_seconds": 18_000}}}
            ]
        }))
        .unwrap();
        assert_eq!(usage.windows.len(), 1);
        assert_eq!(usage.windows[0].used_percent, 20.0);
        assert!(usage.warnings.is_empty());
        assert!(
            serde_json::to_value(usage)
                .unwrap()
                .get("warnings")
                .is_none()
        );
    }
}

#[cfg(test)]
mod credit_header_regressions {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue};
    use serde_json::json;

    const INVALID_HEADERS: [Option<&str>; 9] = [
        None,
        Some(""),
        Some(" "),
        Some("invalid"),
        Some("NaN"),
        Some("inf"),
        Some("-inf"),
        Some("Infinity"),
        Some("1e999"),
    ];

    fn response(body: Value, header: Option<&str>) -> Response {
        let mut headers = HeaderMap::new();
        if let Some(header) = header {
            headers.insert("x-codex-credits-balance", header.parse().unwrap());
        }
        Response { body, headers }
    }

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap()
    }

    #[test]
    fn credit_header_is_retained_beside_core_quota() {
        let usage = parse(
            &response(
                json!({"rate_limit": {"primary_window": {
                    "used_percent": 20,
                    "limit_window_seconds": 18000,
                    "reset_after_seconds": 9000
                }}}),
                Some("12.5"),
            ),
            now(),
        )
        .unwrap();
        assert_eq!(usage.windows.len(), 1);
        assert_eq!(usage.windows[0].timing.kind, "session");
        assert_eq!(usage.windows[0].remaining_percent, 80.0);
        let credits = usage.credits.unwrap();
        assert_eq!(credits.balance, Some(12.5));
        assert_eq!(credits.has_credits, None);
        assert_eq!(credits.unlimited, None);
    }

    #[test]
    fn credit_header_counts_as_recognized_usage() {
        let usage = parse(&response(json!({}), Some("12.5")), now()).unwrap();
        assert!(usage.windows.is_empty());
        assert_eq!(usage.credits.unwrap().balance, Some(12.5));
    }

    #[test]
    fn valid_body_balance_wins_over_header_and_false_flag() {
        for (balance, expected) in [
            (json!(0), 0.0),
            (json!(12.75), 12.75),
            (json!("-12.75"), -12.75),
            (json!("1e20"), 1e20),
        ] {
            let usage = parse(
                &response(
                    json!({"credits": {
                        "balance": balance,
                        "has_credits": false,
                        "unlimited": true
                    }}),
                    Some("99"),
                ),
                now(),
            )
            .unwrap();
            let credits = usage.credits.unwrap();
            assert_eq!(credits.balance, Some(expected));
            assert_eq!(credits.has_credits, Some(false));
            assert_eq!(credits.unlimited, Some(true));
        }
    }

    #[test]
    fn credit_header_preserves_body_flags() {
        let usage = parse(
            &response(
                json!({"credits": {"has_credits": true, "unlimited": false}}),
                Some("12.5"),
            ),
            now(),
        )
        .unwrap();
        let credits = usage.credits.unwrap();
        assert_eq!(credits.balance, Some(12.5));
        assert_eq!(credits.has_credits, Some(true));
        assert_eq!(credits.unlimited, Some(false));
    }

    #[test]
    fn credit_header_fills_missing_or_unusable_body_balance() {
        for body in [
            json!({}),
            json!({"credits": null}),
            json!({"credits": {}}),
            json!({"credits": {"balance": null}}),
            json!({"credits": {"balance": false}}),
            json!({"credits": {"balance": {}}}),
            json!({"credits": {"balance": "invalid"}}),
            json!({"credits": {"balance": "NaN"}}),
            json!({"credits": {"balance": "Infinity"}}),
            json!({"credits": {"balance": "1e999"}}),
        ] {
            let usage = parse(&response(body, Some("12.5")), now()).unwrap();
            assert_eq!(usage.credits.unwrap().balance, Some(12.5));
        }
    }

    #[test]
    fn explicit_false_supplies_zero_before_credit_header() {
        for balance in [json!(null), json!("invalid"), json!("NaN")] {
            let usage = parse(
                &response(
                    json!({"credits": {
                        "balance": balance,
                        "has_credits": false,
                        "unlimited": false
                    }}),
                    Some("99"),
                ),
                now(),
            )
            .unwrap();
            let credits = usage.credits.unwrap();
            assert_eq!(credits.balance, Some(0.0));
            assert_eq!(credits.has_credits, Some(false));
            assert_eq!(credits.unlimited, Some(false));
        }
    }

    #[test]
    fn meaningful_flags_preserve_unknown_balance() {
        for (body, has_credits, unlimited) in [
            (json!({"credits": {"has_credits": true}}), Some(true), None),
            (json!({"credits": {"unlimited": true}}), None, Some(true)),
            (json!({"credits": {"unlimited": false}}), None, Some(false)),
        ] {
            let usage = parse(&response(body, Some("NaN")), now()).unwrap();
            let credits = usage.credits.unwrap();
            assert_eq!(credits.balance, None);
            assert_eq!(credits.has_credits, has_credits);
            assert_eq!(credits.unlimited, unlimited);
        }
    }

    #[test]
    fn header_balances_preserve_raw_decimal_values() {
        for (header, expected) in [("12.75", 12.75), ("-12.75", -12.75), ("1e20", 1e20)] {
            let usage = parse(&response(json!({}), Some(header)), now()).unwrap();
            assert_eq!(usage.credits.unwrap().balance, Some(expected));
        }
    }

    #[test]
    fn invalid_headers_do_not_invent_credit_balance() {
        for header in INVALID_HEADERS {
            let usage = parse(
                &response(
                    json!({"rate_limit": {"primary_window": {"used_percent": 20}}}),
                    header,
                ),
                now(),
            )
            .unwrap();
            assert!(usage.credits.is_none(), "header {header:?}");
        }
    }

    #[test]
    fn missing_or_invalid_header_without_meaningful_data_is_rejected() {
        for header in INVALID_HEADERS {
            for body in [
                json!({}),
                json!({"credits": {}}),
                json!({"credits": {"balance": "NaN", "has_credits": "false", "unlimited": 1}}),
            ] {
                let error = parse(&response(body, header), now())
                    .err()
                    .expect("no recognized data");
                assert_eq!(
                    error.to_string(),
                    "Codex usage API returned no recognized usage data"
                );
            }
        }
    }

    #[test]
    fn non_text_credit_header_is_not_recognized() {
        let mut response = response(json!({}), None);
        response.headers.insert(
            "x-codex-credits-balance",
            HeaderValue::from_bytes(b"\xff").unwrap(),
        );
        assert!(parse(&response, now()).is_err());
    }
}
