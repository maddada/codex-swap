use crate::usage_model::WindowTiming;
use chrono::DateTime;
use chrono_tz::America::Los_Angeles;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct ResetTime {
    pub(super) label: String,
    pub(super) next_change: Option<i64>,
}

/// Live frames pass the wall clock. Snapshots pass the time that account was read.
pub(super) fn reset_time(window: &WindowTiming, as_of: i64) -> Option<ResetTime> {
    deadline_time(window.resets_at_epoch_seconds?, as_of, false)
}

pub(super) fn deadline_time(epoch: i64, as_of: i64, expiry: bool) -> Option<ResetTime> {
    let deadline = DateTime::from_timestamp(epoch, 0)?.with_timezone(&Los_Angeles);
    let seconds = epoch.saturating_sub(as_of);
    let prefix = if expiry {
        "Expires in"
    } else {
        "Quota refills in"
    };
    // The floored minute or hour changes one second past its exact boundary.
    let next_boundary = |unit| as_of.checked_add(seconds % unit + 1);
    let (when, next_change) = match seconds {
        ..=0 => (
            if expiry {
                "Expired"
            } else {
                "Quota refill due"
            }
            .into(),
            None,
        ),
        1..60 => (format!("{prefix} <1m"), Some(epoch)),
        60..3600 => (format!("{prefix} {}m", seconds / 60), next_boundary(60)),
        3600..86400 => (
            format!("{prefix} {}h {}m", seconds / 3600, seconds % 3600 / 60),
            next_boundary(60),
        ),
        _ => (
            format!("{prefix} {}d {}h", seconds / 86400, seconds % 86400 / 3600),
            next_boundary(3600),
        ),
    };
    let label = if expiry {
        format!("{when} · {}", deadline.format("%Y-%m-%d %H:%M %Z"))
    } else {
        format!("{when} ({})", deadline.format("%m-%d %H:%M %Z"))
    };
    Some(ResetTime { label, next_change })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(epoch: Option<i64>) -> WindowTiming {
        WindowTiming {
            scope: "codex".into(),
            kind: "weekly".into(),
            window_seconds: Some(604_800),
            resets_at: None,
            resets_at_epoch_seconds: epoch,
            reset_after_seconds: None,
        }
    }

    #[test]
    fn distinguishes_same_local_time_across_fall_back() {
        let first = DateTime::parse_from_rfc3339("2026-11-01T08:30:00Z")
            .unwrap()
            .timestamp();
        assert_eq!(
            reset_time(&window(Some(first)), first - 5400)
                .unwrap()
                .label,
            "Quota refills in 1h 30m (11-01 01:30 PDT)"
        );
        let second = first + 3600;
        assert_eq!(
            reset_time(&window(Some(second)), first - 5400)
                .unwrap()
                .label,
            "Quota refills in 2h 30m (11-01 01:30 PST)"
        );
    }

    #[test]
    fn handles_missing_and_out_of_range_deadlines() {
        assert_eq!(reset_time(&window(None), 0), None);
        assert_eq!(reset_time(&window(Some(i64::MAX)), 0), None);
    }

    #[test]
    fn formats_countdown_boundaries_and_expired_windows() {
        let as_of = 1_800_000_000;
        for (seconds, expected, until_change) in [
            (-1, "Quota refill due", None),
            (0, "Quota refill due", None),
            (1, "Quota refills in <1m", Some(1)),
            (59, "Quota refills in <1m", Some(59)),
            (60, "Quota refills in 1m", Some(1)),
            (3_599, "Quota refills in 59m", Some(60)),
            (3_600, "Quota refills in 1h 0m", Some(1)),
            (86_399, "Quota refills in 23h 59m", Some(60)),
            (86_400, "Quota refills in 1d 0h", Some(1)),
            (5 * 86_400 + 2 * 3_600, "Quota refills in 5d 2h", Some(1)),
        ] {
            let time = reset_time(&window(Some(as_of + seconds)), as_of).unwrap();
            assert_eq!(time.label.split(" (").next(), Some(expected));
            assert_eq!(time.next_change, until_change.map(|delta| as_of + delta));
        }
    }
}
