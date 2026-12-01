//! Grok: `grok agent stdio` (the CLI's ACP mode), `initialize`, then `_x.ai/billing`.
//!
//! The network request to xAI is grok's own, made with grok's own login; nothing here reads a
//! token. The method name needs the leading underscore: `x.ai/billing` answers
//! `Method not found` (measured on grok 1.0.92). Section 3 of the investigation notes.

use crate::child::{self, RunError};
use crate::model::{plausible_reset, Error, Provider, ProviderUsage, UsageWindow, WindowKind};
use crate::time;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

pub(crate) const SOURCE: &str = "grok.cli";

pub(crate) fn fetch(env: &HashMap<String, String>, work_dir: &Path, timeout: Duration) -> Result<ProviderUsage, Error> {
    let binary = child::resolve("grok", env).ok_or_else(|| Error::failed(Provider::Grok, "grok not found in PATH"))?;
    let lines = [
        json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
            "protocolVersion":1,
            "clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false},
            "clientInfo":{"name":"aiusagekit","version":env!("CARGO_PKG_VERSION")}}})
        .to_string(),
        json!({"jsonrpc":"2.0","id":1,"method":"_x.ai/billing","params":{}}).to_string(),
    ];
    let messages = child::converse(&binary, &["agent", "stdio"], env, work_dir, &lines, timeout, |m| m.get("id") == Some(&json!(1)))
        .map_err(|e| match e {
            RunError::Timeout => Error::timeout(Provider::Grok, format!("timed out after {}s", timeout.as_secs())),
            _ => Error::failed(Provider::Grok, "could not start grok"),
        })?;
    let answer = messages
        .iter()
        .find(|m| m.get("id") == Some(&json!(1)))
        .ok_or_else(|| Error::failed(Provider::Grok, "grok gave no billing answer"))?;
    if let Some(err) = answer.get("error") {
        let msg = err.get("message").and_then(Value::as_str).unwrap_or("error");
        // Only grok's short protocol message, never anything that could carry account detail.
        return Err(Error::failed(Provider::Grok, format!("grok billing refused: {}", msg.chars().take(80).collect::<String>())));
    }
    parse_billing(answer.get("result").ok_or_else(|| Error::failed(Provider::Grok, "grok gave no billing answer"))?, time::now())
}

/// `{"config":{"creditUsagePercent":19.0,"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY","start":…,"end":…}},
///   "subscription_tier":"SuperGrok"}` → one window.
pub(crate) fn parse_billing(result: &Value, now: f64) -> Result<ProviderUsage, Error> {
    let config = result.get("config").ok_or_else(|| Error::failed(Provider::Grok, "billing answer has no config"))?;
    let used = config.get("creditUsagePercent").and_then(Value::as_f64).filter(|x| x.is_finite());
    let period = config.get("currentPeriod");
    let text = |v: Option<&Value>| v.and_then(Value::as_str).and_then(time::parse_iso8601);
    let start = text(period.and_then(|p| p.get("start"))).or_else(|| text(config.get("billingPeriodStart")));
    let end = text(period.and_then(|p| p.get("end"))).or_else(|| text(config.get("billingPeriodEnd")));
    let kind_text = period.and_then(|p| p.get("type")).and_then(Value::as_str).unwrap_or("");
    let length = match (start, end) {
        (Some(s), Some(e)) if e > s => Some((e - s).round()),
        _ => None,
    };
    let weekly = kind_text.contains("WEEKLY") || length == Some(604_800.0);
    if used.is_none() && end.is_none() {
        return Err(Error::failed(Provider::Grok, "billing answer has no usage"));
    }
    let window = if weekly {
        UsageWindow {
            id: "grok.weekly".into(),
            title: "Weekly".into(),
            group: None,
            kind: WindowKind::Weekly,
            used_percent: used,
            resets_at: plausible_reset(end),
            window_seconds: Some(604_800.0),
        }
    } else {
        UsageWindow {
            id: "grok.primary".into(),
            title: "Primary".into(),
            group: None,
            kind: if length == Some(18_000.0) { WindowKind::Session } else { WindowKind::Other },
            used_percent: used,
            resets_at: plausible_reset(end),
            window_seconds: length,
        }
    };
    let plan = result.get("subscription_tier").or_else(|| result.get("subscriptionTier")).and_then(Value::as_str).map(str::to_string);
    Ok(ProviderUsage { provider: Provider::Grok, plan, windows: vec![window], fetched_at: now, source: SOURCE.into(), account_tag: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_measured_answer_into_the_existing_window() {
        // grok 1.0.92, 2026-12-01 (values replaced).
        let r: Value = serde_json::from_str(r#"{"config":{"creditUsagePercent":19.0,"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY","start":"2026-11-24T02:41:47.979+00:00","end":"2026-12-01T02:41:47.979+00:00"},"prepaidBalance":{"val":0},"isUnifiedBillingUser":true},"subscription_tier":"SuperGrok"}"#).unwrap();
        let u = parse_billing(&r, 5.0).unwrap();
        assert_eq!(u.plan.as_deref(), Some("SuperGrok"));
        assert_eq!(u.windows[0].id, "grok.weekly");
        assert_eq!(u.windows[0].title, "Weekly");
        assert_eq!(u.windows[0].used_percent, Some(19.0));
        assert_eq!(time::format_utc(u.windows[0].resets_at.unwrap()), "2026-12-01T02:41:47Z");
        assert!(parse_billing(&serde_json::json!({"config":{}}), 5.0).is_err());
    }
}
