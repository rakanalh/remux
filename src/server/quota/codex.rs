//! Codex's plan limits, from its app server's `account/rateLimits/read`.

use std::time::SystemTime;

use serde_json::Value;

use super::{plan_of, reset_of, used_percent, Reading, Window};
use crate::protocol::QuotaError;

pub const ARGS: &[&str] = &["app-server"];

pub const REQUESTS: &[&str] = &[
    r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"remux","version":"0"}}}"#,
    r#"{"method":"initialized"}"#,
    r#"{"id":2,"method":"account/rateLimits/read"}"#,
];

/// `None` means "not the answer, keep reading".
pub fn parse_reply(line: &str, now: SystemTime) -> Option<Result<Reading, QuotaError>> {
    let msg: Value = serde_json::from_str(line).ok()?;
    // A request FROM the app server has its own id space and carries a method.
    if msg.get("id")?.as_i64()? != 2 || msg.get("method").is_some() {
        return None;
    }
    if let Some(error) = msg.get("error") {
        let signed_out = error
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|m| m.contains("authentication required"));
        return Some(if signed_out {
            Ok(Reading::SignedOut)
        } else {
            Err(QuotaError::Unreadable)
        });
    }
    Some(read_limits(&msg, now))
}

fn read_limits(msg: &Value, now: SystemTime) -> Result<Reading, QuotaError> {
    let limits = msg
        .get("result")
        .and_then(|r| r.get("rateLimits"))
        .ok_or(QuotaError::Unreadable)?;
    let windows: Vec<Window> = ["primary", "secondary"]
        .into_iter()
        .filter_map(|key| window(limits.get(key)?, now))
        .collect();
    if windows.is_empty() {
        return Err(QuotaError::Unreadable);
    }
    Ok(Reading::Limits {
        plan: plan_of(limits.get("planType")),
        windows,
    })
}

fn window(limit: &Value, now: SystemTime) -> Option<Window> {
    Some(Window {
        label: label_of(limit.get("windowDurationMins").and_then(Value::as_u64)),
        used_percent: used_percent(limit.get("usedPercent")?.as_f64()?),
        resets_in: reset_of(limit.get("resetsAt"), now),
    })
}

/// Named by the window's length and never by its position: a free plan's
/// `primary` is a month, a paid plan's is five hours.
fn label_of(minutes: Option<u64>) -> String {
    match minutes {
        None | Some(0) => "limit".to_string(),
        Some(10080) => "week".to_string(),
        Some(m) if m % 1440 == 0 => format!("{}d", m / 1440),
        Some(m) if m % 60 == 0 => format!("{}h", m / 60),
        Some(m) => format!("{m}m"),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{at, no_prefix_panics};
    use super::*;
    use std::time::Duration;

    const FREE: &str = r#"{"id":2,"result":{"ordinaryUsageAllowed":true,"rateLimits":{"limitId":"codex","primary":{"usedPercent":0,"windowDurationMins":43200,"resetsAt":1800003600},"secondary":null,"planType":"free"},"accountId":"00000000-made-up"}}"#;
    const PAID: &str = r#"{"id":2,"result":{"rateLimits":{"primary":{"usedPercent":99.6,"windowDurationMins":300,"resetsAt":1800000060},"secondary":{"usedPercent":140,"windowDurationMins":10080,"resetsAt":1700000000},"planType":"plus"}}}"#;
    const SIGNED_OUT: &str = r#"{"id":2,"error":{"code":-32600,"message":"codex account authentication required to read rate limits"}}"#;

    fn now() -> SystemTime {
        at("2027-01-15T08:00:00Z")
    }

    fn windows(line: &str) -> (Option<String>, Vec<Window>) {
        match parse_reply(line, now()) {
            Some(Ok(Reading::Limits { plan, windows })) => (plan, windows),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_free_plan_has_one_month_window() {
        let (plan, windows) = windows(FREE);
        assert_eq!(plan.as_deref(), Some("free"));
        assert_eq!(
            windows,
            [Window {
                label: "30d".into(),
                used_percent: 0,
                resets_in: Some(Duration::from_secs(3600)),
            }]
        );
    }

    #[test]
    fn a_percent_is_rounded_down_and_clamped() {
        let (_, windows) = windows(PAID);
        assert_eq!(windows[0].used_percent, 99);
        assert_eq!(windows[1].used_percent, 100);
        assert_eq!(windows[1].label, "week");
        assert_eq!(windows[1].resets_in, Some(Duration::ZERO));
    }

    #[test]
    fn a_window_is_named_by_its_length() {
        for (minutes, want) in [
            (Some(300), "5h"),
            (Some(10080), "week"),
            (Some(43200), "30d"),
            (Some(90), "90m"),
            (Some(0), "limit"),
            (None, "limit"),
        ] {
            assert_eq!(label_of(minutes), want);
        }
    }

    #[test]
    fn a_missing_login_is_an_answer_and_another_error_is_not() {
        assert_eq!(parse_reply(SIGNED_OUT, now()), Some(Ok(Reading::SignedOut)));
        assert_eq!(
            parse_reply(r#"{"id":2,"error":{"message":"boom"}}"#, now()),
            Some(Err(QuotaError::Unreadable))
        );
        assert_eq!(
            parse_reply(r#"{"id":2,"error":null}"#, now()),
            Some(Err(QuotaError::Unreadable))
        );
    }

    #[test]
    fn other_messages_are_not_the_answer() {
        for line in [
            "",
            "{",
            r#"{"id":1,"result":{}}"#,
            r#"{"id":"2","result":{}}"#,
            r#"{"method":"remoteControl/status/changed","params":{}}"#,
            r#"{"id":2,"method":"item/approval","params":{}}"#,
        ] {
            assert_eq!(parse_reply(line, now()), None, "{line}");
        }
    }

    #[test]
    fn wrong_types_and_missing_windows_are_unreadable() {
        for line in [
            r#"{"id":2}"#,
            r#"{"id":2,"result":null}"#,
            r#"{"id":2,"result":{"rateLimits":{"primary":null,"secondary":null}}}"#,
            r#"{"id":2,"result":{"rateLimits":{"primary":{"usedPercent":"9"}}}}"#,
            r#"{"id":2,"result":{"rateLimits":[]}}"#,
        ] {
            assert_eq!(
                parse_reply(line, now()),
                Some(Err(QuotaError::Unreadable)),
                "{line}"
            );
        }
    }

    #[test]
    fn no_truncated_reply_panics() {
        for line in [FREE, PAID, SIGNED_OUT] {
            no_prefix_panics(line, |part| {
                let _ = parse_reply(part, now());
            });
        }
    }
}
