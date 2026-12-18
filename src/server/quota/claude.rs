//! Claude Code's plan limits, from the `get_usage` control request.
//!
//! The request is undocumented, so every field is optional here and a reply
//! with no readable limit is [`QuotaError::Unreadable`], never a guess.

use std::time::SystemTime;

use serde_json::Value;

use super::{plan_of, reset_of, used_percent, Reading, Window};
use crate::protocol::{clean_quota_text, QuotaError, MAX_QUOTA_WINDOWS};

/// The flags keep the user's hooks, plugins and MCP servers from starting, and
/// leave no session file.
pub const ARGS: &[&str] = &[
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--strict-mcp-config",
    "--setting-sources",
    "",
    "--no-session-persistence",
];

/// `skip_behaviors` leaves out an analysis for which the CLI reads every
/// transcript of the last seven days.
pub const REQUESTS: &[&str] = &[
    r#"{"type":"control_request","request_id":"1","request":{"subtype":"initialize"}}"#,
    r#"{"type":"control_request","request_id":"2","request":{"subtype":"get_usage","skip_behaviors":true}}"#,
];

/// `None` means "not the answer, keep reading".
pub fn parse_reply(line: &str, now: SystemTime) -> Option<Result<Reading, QuotaError>> {
    let msg: Value = serde_json::from_str(line).ok()?;
    if msg.get("type")?.as_str()? != "control_response" {
        return None;
    }
    let response = msg.get("response")?;
    if response.get("request_id")?.as_str()? != "2" {
        return None;
    }
    if response.get("subtype").and_then(Value::as_str) != Some("success") {
        return Some(Err(QuotaError::Unreadable));
    }
    Some(read_usage(response.get("response"), now))
}

fn read_usage(usage: Option<&Value>, now: SystemTime) -> Result<Reading, QuotaError> {
    let usage = usage.ok_or(QuotaError::Unreadable)?;
    if usage.get("rate_limits_available").and_then(Value::as_bool) == Some(false) {
        return Ok(Reading::SignedOut);
    }
    let limits = usage.get("rate_limits").ok_or(QuotaError::Unreadable)?;
    let mut windows: Vec<Window> = limits
        .get("limits")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|limit| window(label_of(limit)?, limit, now))
        .take(MAX_QUOTA_WINDOWS)
        .collect();
    if windows.is_empty() {
        windows = [("five_hour", "5h"), ("seven_day", "week")]
            .into_iter()
            .filter_map(|(key, label)| window(label.to_string(), limits.get(key)?, now))
            .collect();
    }
    if windows.is_empty() {
        return Err(QuotaError::Unreadable);
    }
    Ok(Reading::Limits {
        plan: plan_of(usage.get("subscription_type")),
        windows,
    })
}

fn window(label: String, limit: &Value, now: SystemTime) -> Option<Window> {
    let used = limit
        .get("utilization")
        .and_then(Value::as_f64)
        .or_else(|| limit.get("percent").and_then(Value::as_f64))?;
    Some(Window {
        label,
        used_percent: used_percent(used),
        resets_in: reset_of(limit.get("resets_at"), now),
    })
}

fn label_of(limit: &Value) -> Option<String> {
    let kind = limit.get("kind")?.as_str()?;
    let weekly =
        kind.starts_with("weekly") || limit.get("group").and_then(Value::as_str) == Some("weekly");
    let label = match kind {
        "session" => "5h".to_string(),
        "weekly_all" => "week".to_string(),
        _ if weekly => match scope_name(limit.get("scope")) {
            Some(name) => format!("week {name}"),
            None => "week (other)".to_string(),
        },
        _ => kind.to_string(),
    };
    clean_quota_text(&label)
}

/// The name of what a scoped limit covers. No reply with a scoped limit has
/// been recorded, so every place a name may plausibly be is tried.
fn scope_name(scope: Option<&Value>) -> Option<&str> {
    let scope = scope?;
    [
        "",
        "/display_name",
        "/name",
        "/model/display_name",
        "/model",
    ]
    .into_iter()
    .filter_map(|place| scope.pointer(place)?.as_str())
    .find(|name| !name.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::super::tests::{at, no_prefix_panics};
    use super::*;
    use std::time::Duration;

    /// The `session` and `weekly_all` entries have the shape of a recorded
    /// reply. The scoped and unknown ones are hypothetical.
    const LIMITS: &str = r#"{"type":"control_response","response":{"subtype":"success","request_id":"2","response":{"session":{"total_cost_usd":0},"subscription_type":"max","rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":99,"resets_at":null},"limits":[{"kind":"session","percent":31.7,"resets_at":"2027-01-15T10:10:00.123456+00:00","scope":null},{"kind":"weekly_all","percent":92,"resets_at":"2027-01-18T08:00:00Z"},{"kind":"weekly_scoped","percent":5,"resets_at":null,"scope":{"model":{"id":null,"display_name":"Opus"}}},{"kind":"weekly_scoped","percent":6,"scope":null},{"kind":"monthly_thing","percent":1}]}}}}"#;

    const PLAIN: &str = r#"{"type":"control_response","response":{"subtype":"success","request_id":"2","response":{"subscription_type":"pro","rate_limits_available":true,"rate_limits":{"five_hour":{"utilization":12.0,"resets_at":"2027-01-15T09:00:00Z"},"seven_day":{"utilization":40,"resets_at":"2027-01-15T11:00:00+02:00"},"seven_day_opus":null}}}}"#;

    const SIGNED_OUT: &str = r#"{"type":"control_response","response":{"subtype":"success","request_id":"2","response":{"subscription_type":null,"rate_limits_available":false,"rate_limits":null}}}"#;

    fn now() -> SystemTime {
        at("2027-01-15T08:00:00Z")
    }

    fn windows(line: &str) -> (Option<String>, Vec<Window>) {
        match parse_reply(line, now()) {
            Some(Ok(Reading::Limits { plan, windows })) => (plan, windows),
            other => panic!("{other:?}"),
        }
    }

    fn reply(usage: &str) -> Option<Result<Reading, QuotaError>> {
        parse_reply(
            &format!(
                r#"{{"type":"control_response","response":{{"subtype":"success","request_id":"2","response":{usage}}}}}"#
            ),
            now(),
        )
    }

    #[test]
    fn the_limits_list_is_read_in_order_and_wins_over_the_fixed_windows() {
        let (plan, windows) = windows(LIMITS);
        assert_eq!(plan.as_deref(), Some("max"));
        let got: Vec<(&str, u8)> = windows
            .iter()
            .map(|w| (w.label.as_str(), w.used_percent))
            .collect();
        assert_eq!(
            got,
            [
                ("5h", 31),
                ("week", 92),
                ("week Opus", 5),
                ("week (other)", 6),
                ("monthly_thing", 1)
            ]
        );
        assert_eq!(windows[0].resets_in, Some(Duration::from_secs(7800)));
        assert_eq!(windows[1].resets_in, Some(Duration::from_secs(3 * 86400)));
        assert_eq!(windows[2].resets_in, None);
    }

    #[test]
    fn without_a_limits_list_the_fixed_windows_are_read() {
        let (plan, windows) = windows(PLAIN);
        assert_eq!(plan.as_deref(), Some("pro"));
        assert_eq!(windows.len(), 2);
        assert_eq!(
            (windows[0].label.as_str(), windows[0].used_percent),
            ("5h", 12)
        );
        assert_eq!(windows[1].resets_in, Some(Duration::from_secs(3600)));
    }

    #[test]
    fn a_signed_out_reply_is_an_answer_and_not_a_failure() {
        assert_eq!(parse_reply(SIGNED_OUT, now()), Some(Ok(Reading::SignedOut)));
    }

    #[test]
    fn other_messages_are_not_the_answer() {
        for line in [
            "",
            "not json",
            "[1]",
            r#"{"type":"system","subtype":"init"}"#,
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"1","response":{}}}"#,
        ] {
            assert_eq!(parse_reply(line, now()), None, "{line}");
        }
    }

    #[test]
    fn a_reply_without_a_readable_limit_is_unreadable() {
        for usage in [
            "null",
            "{}",
            "[]",
            r#"{"rate_limits_available":true,"rate_limits":null}"#,
            r#"{"rate_limits_available":true,"rate_limits":{"five_hour":null,"seven_day":null}}"#,
            r#"{"rate_limits_available":"yes","rate_limits":{"limits":{"kind":"session"}}}"#,
            r#"{"rate_limits":{"limits":[{"kind":7,"percent":1},{"kind":"session","percent":"31"},3]}}"#,
        ] {
            assert_eq!(reply(usage), Some(Err(QuotaError::Unreadable)), "{usage}");
        }
        assert_eq!(
            parse_reply(
                r#"{"type":"control_response","response":{"subtype":"error","request_id":"2","error":"unknown"}}"#,
                now()
            ),
            Some(Err(QuotaError::Unreadable))
        );
    }

    #[test]
    fn a_scoped_weekly_limit_is_named_wherever_the_name_is() {
        for (limit, want) in [
            (r#""kind":"weekly_x","scope":"Opus""#, "week Opus"),
            (r#""kind":"weekly_x","scope":{"name":"Opus"}"#, "week Opus"),
            (r#""kind":"weekly_x","scope":{"model":"Opus"}"#, "week Opus"),
            (
                r#""kind":"x","group":"weekly","scope":{"id":1}"#,
                "week (other)",
            ),
        ] {
            let usage = format!(r#"{{"rate_limits":{{"limits":[{{{limit},"percent":1}}]}}}}"#);
            match reply(&usage) {
                Some(Ok(Reading::Limits { windows, .. })) => {
                    assert_eq!(windows[0].label, want, "{limit}");
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn a_label_from_the_reply_is_cleaned() {
        let usage = r#"{"rate_limits":{"limits":[{"kind":"weekly_x","percent":1,"scope":"a\u001b[31m\u0007b and a very long name indeed"}]}}"#;
        match reply(usage) {
            Some(Ok(Reading::Limits { windows, .. })) => {
                assert_eq!(windows[0].label, "week a[31mb and a very l");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_reply_with_endless_limits_is_cut_off() {
        let limits = vec![r#"{"kind":"session","percent":1}"#; 500].join(",");
        match reply(&format!(r#"{{"rate_limits":{{"limits":[{limits}]}}}}"#)) {
            Some(Ok(Reading::Limits { windows, .. })) => assert_eq!(windows.len(), 16),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn no_truncated_reply_panics() {
        for line in [LIMITS, PLAIN, SIGNED_OUT] {
            no_prefix_panics(line, |part| {
                let _ = parse_reply(part, now());
            });
        }
    }
}
