//! Time values as tools take them: epoch seconds, RFC 3339, or a shorthand
//! relative to now (`now`, `now-15m`, `now+1h`).

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::adapters::utils::coerce_to_i64;

/// A duration shorthand (`30s`, `15m`, `2h`, `1d`, `1w`) in seconds.
pub fn duration_secs(s: &str) -> Result<i64, String> {
    let trimmed = s.trim();
    if trimmed.len() < 2 {
        return Err(format!("Invalid duration: '{s}'"));
    }
    let (number, unit) = trimmed.split_at(trimmed.len() - 1);
    let n: i64 = number
        .parse()
        .map_err(|_| format!("Invalid duration number in '{s}'"))?;
    let unit_secs = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 60 * 60 * 24,
        "w" => 60 * 60 * 24 * 7,
        other => return Err(format!("Unknown duration unit: '{other}'")),
    };
    n.checked_mul(unit_secs)
        .ok_or_else(|| format!("Duration out of range: '{s}'"))
}

/// `now`, `now-<duration>`, `now+<duration>` or a bare integer, as epoch
/// seconds against `now`.
pub fn relative_secs(s: &str, now: i64) -> Result<i64, String> {
    let trimmed = s.trim();
    let shifted = |rest: &str, sign: i64| {
        duration_secs(rest).and_then(|offset| {
            offset
                .checked_mul(sign)
                .and_then(|offset| now.checked_add(offset))
                .ok_or_else(|| format!("Time out of range: '{s}'"))
        })
    };
    match (trimmed.strip_prefix("now-"), trimmed.strip_prefix("now+")) {
        _ if trimmed == "now" => Ok(now),
        (Some(rest), _) => shifted(rest, -1),
        (_, Some(rest)) => shifted(rest, 1),
        _ => trimmed
            .parse::<i64>()
            .map_err(|_| format!("Unrecognised time value: '{s}'")),
    }
}

/// A tool's time value as an instant: epoch seconds (a number or a numeric
/// string), RFC 3339, or a shorthand relative to `now`.
pub fn instant(value: &Value, now: DateTime<Utc>) -> Result<DateTime<Utc>, String> {
    let secs = match (coerce_to_i64(value), value.as_str()) {
        (Some(secs), _) => secs,
        (None, Some(s)) => match DateTime::parse_from_rfc3339(s.trim()) {
            Ok(at) => return Ok(at.with_timezone(&Utc)),
            Err(_) => relative_secs(s, now.timestamp())?,
        },
        (None, None) => {
            return Err("Expected epoch seconds, RFC 3339 or a time like now-1h".to_string())
        }
    };
    DateTime::from_timestamp(secs, 0).ok_or_else(|| format!("Time out of range: {secs}"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn at(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, 0).unwrap()
    }

    #[test]
    fn durations_in_each_unit() {
        assert_eq!(duration_secs("30s").unwrap(), 30);
        assert_eq!(duration_secs("5m").unwrap(), 300);
        assert_eq!(duration_secs("2h").unwrap(), 7200);
        assert_eq!(duration_secs("1d").unwrap(), 86400);
        assert_eq!(duration_secs("1w").unwrap(), 604800);
    }

    #[test]
    fn a_duration_needs_a_number_and_a_known_unit() {
        for bad in ["5y", "abc", "", "   ", "m", "99999999999999999w"] {
            assert!(duration_secs(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn relative_times_shift_from_now() {
        assert_eq!(relative_secs("now", 1000).unwrap(), 1000);
        assert_eq!(relative_secs("now-15m", 1000).unwrap(), 100);
        assert_eq!(relative_secs(" now+1h ", 1000).unwrap(), 4600);
        assert_eq!(relative_secs("1700000000", 1000).unwrap(), 1_700_000_000);
        for bad in ["now-", "now+", "now-1x", "yesterday"] {
            assert!(relative_secs(bad, 1000).is_err(), "{bad}");
        }
        let huge = format!("now+{}s", i64::MAX);
        assert!(relative_secs(&huge, 1000).is_err());
        assert!(relative_secs(&format!("now-{}s", i64::MAX), -1000).is_err());
        assert!(relative_secs("now-1w", i64::MIN + 10).is_err());
        assert!(instant(&json!(format!("now+{}w", i64::MAX / 604_800)), at(0)).is_err());
    }

    #[test]
    fn an_instant_from_epoch_rfc3339_or_relative() {
        let now = at(1_800_000_000);
        assert_eq!(
            instant(&json!(1_700_000_000), now).unwrap(),
            at(1_700_000_000)
        );
        assert_eq!(
            instant(&json!("1700000000"), now).unwrap(),
            at(1_700_000_000)
        );
        assert_eq!(
            instant(&json!("2026-12-01T10:00:00+01:00"), now).unwrap(),
            DateTime::parse_from_rfc3339("2026-12-01T09:00:00Z")
                .unwrap()
                .with_timezone(&Utc)
        );
        assert_eq!(instant(&json!("now-1h"), now).unwrap(), at(1_799_996_400));
        assert!(instant(&json!(null), now).is_err());
        assert!(instant(&json!("soon"), now).is_err());
    }
}
