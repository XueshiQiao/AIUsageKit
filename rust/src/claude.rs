//! Claude: ask the user's own `claude` with a `get_usage` control request.
//!
//! The Rust twin of Swift `ClaudeProbe.swift`; the arguments, environment, window ids and every
//! rule here must stay identical to it. Why each of them is there, and which switches were
//! measured to break things (`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC`), is section 2 of
//! `docs/investigation-provider-probes.md`.

use crate::child::{self, RunError};
use crate::model::{plausible_reset, Error, Provider, ProviderUsage, UsageWindow, WindowKind};
use crate::time::{self, Instant};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) const SOURCE: &str = "claude.get-usage";
pub(crate) const CACHE_SOURCE: &str = "claude.cache";
/// Claude Code (2.1.275+) shares one usage read per minute between its processes.
const CLAUDE_CACHE_FRESH_SECONDS: f64 = 60.0;
const REQUEST_ID: &str = "aiusage";
pub(crate) const REQUEST_LINE: &str =
    r#"{"type":"control_request","request_id":"aiusage","request":{"subtype":"get_usage","skip_behaviors":true}}"#;

/// Routed to API billing, `claude` reports token cost instead of plan limits.
const ROUTING: [&str; 6] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
];

const OVERRIDES: [&str; 15] = [
    "DISABLE_AUTOUPDATER",
    "DISABLE_UPDATES",
    "DISABLE_TELEMETRY",
    "DISABLE_ERROR_REPORTING",
    "DISABLE_INSTALLATION_CHECKS",
    "CLAUDE_CODE_DISABLE_AUTO_MEMORY",
    "CLAUDE_CODE_DISABLE_CLAUDE_MDS",
    "CLAUDE_CODE_DISABLE_BUNDLED_SKILLS",
    "CLAUDE_CODE_DISABLE_TERMINAL_TITLE",
    "CLAUDE_CODE_DISABLE_FILE_CHECKPOINTING",
    "CLAUDE_CODE_DISABLE_BACKGROUND_TASKS",
    "CLAUDE_CODE_DISABLE_CRON",
    "CLAUDE_CODE_SKIP_PLUGIN_MCP_SERVERS",
    "CLAUDE_CODE_SKIP_PLUGIN_MCP_BUNDLES",
    "CLAUDE_CODE_SKIP_PLUGIN_LOCAL_MCP_SERVERS",
];

/// Set by a Claude Code session in what it starts; and the one switch that makes reads stale.
const REMOVED: [&str; 3] = ["CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"];

pub(crate) fn arguments() -> Vec<String> {
    let blanked: Vec<String> = ROUTING.iter().map(|k| format!("\"{k}\":\"\"")).collect();
    let mut a: Vec<String> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--no-session-persistence",
        "--strict-mcp-config",
        "--mcp-config",
        r#"{"mcpServers":{}}"#,
        "--tools",
        "",
        "--disable-slash-commands",
        "--setting-sources",
        "user",
        "--max-turns",
        "1",
        "--settings",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    a.push(format!("{{\"disableAllHooks\":true,\"env\":{{{}}}}}", blanked.join(",")));
    a
}

pub(crate) fn child_environment(base: &HashMap<String, String>) -> HashMap<String, String> {
    let mut env = base.clone();
    for k in REMOVED.iter().chain(ROUTING.iter()) {
        env.remove(*k);
    }
    for k in OVERRIDES {
        env.insert(k.into(), "1".into());
    }
    env
}

pub(crate) fn fetch(
    env: &HashMap<String, String>,
    previous_plan: Option<String>,
    work_dir: &Path,
    timeout: Duration,
) -> Result<ProviderUsage, Error> {
    let config = claude_config_path(env);
    if let Some((fetched_at, util)) = read_claude_cache(&config) {
        if time::now() - fetched_at < CLAUDE_CACHE_FRESH_SECONDS {
            if let Ok(u) = usage(&util, previous_plan.clone(), fetched_at, CACHE_SOURCE, true) {
                return Ok(u);
            }
        }
    }
    let binary = child::resolve("claude", env).ok_or_else(|| Error::failed(Provider::Claude, "claude not found in PATH"))?;
    let args = arguments();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let input = format!("{REQUEST_LINE}\n");
    let out = child::run_to_exit(&binary, &args, &child_environment(env), work_dir, Some(input.as_bytes()), timeout, None)
        .map_err(|e| match e {
            RunError::Timeout => Error::timeout(Provider::Claude, format!("timed out after {}s", timeout.as_secs())),
            _ => Error::failed(Provider::Claude, "could not start claude"),
        })?;
    let (rate_limits, subscription) = parse_reply(&out)?;
    let mut fetched_at = time::now();
    if let Some((cached_at, util)) = read_claude_cache(&config) {
        if same_reading(&util, &rate_limits) {
            fetched_at = cached_at;
        }
    }
    usage(&rate_limits, plan_name(subscription.as_deref()), fetched_at, SOURCE, false)
}

/// Find the answer to our request; refuse anything that looks like a model turn.
pub(crate) fn parse_reply(stdout: &[u8]) -> Result<(Value, Option<String>), Error> {
    let mut reply = None;
    let mut failure = None;
    for line in stdout.split(|b| *b == b'\n') {
        let Ok(event) = serde_json::from_slice::<Value>(line) else { continue };
        let kind = event.get("type").and_then(Value::as_str);
        if kind == Some("assistant") {
            let model = event.pointer("/message/model").and_then(Value::as_str);
            if event.get("message").is_some() && model != Some("<synthetic>") {
                return Err(Error::failed(Provider::Claude, "claude started a model turn"));
            }
        }
        if kind == Some("result") && event.get("num_turns").and_then(Value::as_i64).is_some_and(|n| n > 0) {
            return Err(Error::failed(Provider::Claude, "claude started a model turn"));
        }
        let Some(response) = event.get("response").filter(|_| kind == Some("control_response")) else { continue };
        if response.get("request_id").and_then(Value::as_str) != Some(REQUEST_ID) {
            continue;
        }
        let body = response.get("response").filter(|_| response.get("subtype").and_then(Value::as_str) == Some("success"));
        let Some(body) = body else {
            failure = Some("claude refused the usage request");
            continue;
        };
        let limits = body.get("rate_limits").filter(|v| v.is_object());
        match (body.get("rate_limits_available").and_then(Value::as_bool), limits) {
            (Some(true), Some(l)) => {
                reply = Some((l.clone(), body.get("subscription_type").and_then(Value::as_str).map(str::to_string)))
            }
            _ => failure = Some("claude reports no plan limits (not signed in to a Claude subscription?)"),
        }
    }
    reply.ok_or_else(|| Error::failed(Provider::Claude, failure.unwrap_or("claude gave no usage answer")))
}

fn number(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|x| x.is_finite())
}

fn date(v: Option<&Value>) -> Option<Instant> {
    plausible_reset(v.and_then(Value::as_str).and_then(time::parse_iso8601))
}

/// `rate_limits` (or claude's cached `utilization`, same shape) → windows. Only `five_hour`,
/// `seven_day` and the per-model weekly rows are read; the thirty-odd code-named keys are not.
pub(crate) fn usage(
    rl: &Value,
    plan: Option<String>,
    fetched_at: Instant,
    source: &str,
    require_model_rows: bool,
) -> Result<ProviderUsage, Error> {
    let (Some(five), Some(seven)) = (rl.get("five_hour").filter(|v| v.is_object()), rl.get("seven_day").filter(|v| v.is_object()))
    else {
        return Err(Error::failed(Provider::Claude, "usage answer has no 5-hour or weekly window"));
    };
    let mut windows = vec![
        UsageWindow {
            id: "claude.session".into(),
            title: "5-hour".into(),
            group: None,
            kind: WindowKind::Session,
            used_percent: number(five.get("utilization")),
            resets_at: date(five.get("resets_at")),
            window_seconds: Some(5.0 * 3600.0),
        },
        UsageWindow {
            id: "claude.weekly".into(),
            title: "Weekly".into(),
            group: None,
            kind: WindowKind::Weekly,
            used_percent: number(seven.get("utilization")),
            resets_at: date(seven.get("resets_at")),
            window_seconds: Some(7.0 * 86400.0),
        },
    ];
    let mut models: Vec<(String, Option<f64>, Option<Instant>)> = vec![];
    if let Some(scoped) = rl.get("model_scoped").and_then(Value::as_array) {
        for e in scoped {
            if let Some(name) = e.get("display_name").and_then(Value::as_str).filter(|n| !n.is_empty()) {
                models.push((name.into(), number(e.get("utilization")), date(e.get("resets_at"))));
            }
        }
    } else if let Some(limits) = rl.get("limits").and_then(Value::as_array) {
        for e in limits.iter().filter(|e| e.get("kind").and_then(Value::as_str) == Some("weekly_scoped")) {
            if let Some(name) = e.pointer("/scope/model/display_name").and_then(Value::as_str).filter(|n| !n.is_empty()) {
                models.push((name.into(), number(e.get("percent")), date(e.get("resets_at"))));
            }
        }
    } else if require_model_rows {
        return Err(Error::failed(Provider::Claude, "cached usage lacks model rows"));
    }
    for (name, used, resets) in models {
        let id = format!("claude.weekly.{}", slug(&name));
        if windows.iter().any(|w| w.id == id) {
            continue;
        }
        windows.push(UsageWindow {
            id,
            title: format!("{name} only"),
            group: Some(name),
            kind: WindowKind::Weekly,
            used_percent: used,
            resets_at: resets,
            window_seconds: Some(7.0 * 86400.0),
        });
    }
    Ok(ProviderUsage { provider: Provider::Claude, plan, windows, fetched_at, source: source.into(), account_tag: None })
}

/// `Fable` → `fable`, `Opus 4` → `opus-4`.
pub(crate) fn slug(name: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            if dash && !out.is_empty() {
                out.push('-');
            }
            dash = false;
            out.push(c);
        } else {
            dash = true;
        }
    }
    if out.is_empty() { "model".into() } else { out }
}

/// `max` → `Max`.
pub(crate) fn plan_name(raw: Option<&str>) -> Option<String> {
    let raw = raw?.trim();
    let mut chars = raw.chars();
    let first = chars.next()?;
    Some(first.to_uppercase().collect::<String>() + chars.as_str())
}

pub(crate) fn claude_config_path(env: &HashMap<String, String>) -> PathBuf {
    match env.get("CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
        Some(d) => Path::new(d).join(".claude.json"),
        None => crate::platform::home().join(".claude.json"),
    }
}

/// `cachedUsageUtilization` from claude's config, only for the signed-in account. An internal
/// file with no format promise: anything unexpected is `None` and the caller starts `claude`.
pub(crate) fn read_claude_cache(path: &Path) -> Option<(Instant, Value)> {
    let root: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let cache = root.get("cachedUsageUtilization")?;
    let at = cache.get("fetchedAtMs")?.as_f64()? / 1000.0;
    let util = cache.get("utilization").filter(|v| v.is_object())?.clone();
    let account = root.pointer("/oauthAccount/accountUuid")?.as_str()?;
    (cache.get("accountUuid")?.as_str()? == account).then_some((at, util))
}

/// Same reading when both reset times (to the microsecond, different on every read) agree.
pub(crate) fn same_reading(a: &Value, b: &Value) -> bool {
    ["five_hour", "seven_day"].iter().all(|k| {
        let x = a.get(*k).and_then(|w| w.get("resets_at")).and_then(Value::as_str);
        let y = b.get(*k).and_then(|w| w.get("resets_at")).and_then(Value::as_str);
        x.is_some() && x == y
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPLY: &str = r#"{"type":"system","subtype":"init","session_id":"s"}
{"type":"control_response","response":{"subtype":"success","request_id":"aiusage","response":{"subscription_type":"max","rate_limits_available":true,"behaviors":null,"session":{},"rate_limits":{"five_hour":{"utilization":22,"resets_at":"2026-12-01T04:00:00.648483+00:00"},"seven_day":{"utilization":50,"resets_at":"2026-12-02T21:00:00.648503+00:00"},"model_scoped":[{"display_name":"Fable","utilization":18,"resets_at":"2026-12-02T20:59:59.648668+00:00"}],"tangelo":null}}}}"#;

    #[test]
    fn same_ids_as_swift() {
        let (rl, sub) = parse_reply(REPLY.as_bytes()).unwrap();
        let u = usage(&rl, plan_name(sub.as_deref()), 1.0, SOURCE, false).unwrap();
        assert_eq!(u.plan.as_deref(), Some("Max"));
        let ids: Vec<&str> = u.windows.iter().map(|w| w.id.as_str()).collect();
        assert_eq!(ids, ["claude.session", "claude.weekly", "claude.weekly.fable"]);
        assert_eq!(u.window("claude.weekly.fable").unwrap().title, "Fable only");
        assert_eq!(u.window("claude.session").unwrap().used_percent, Some(22.0));
    }

    #[test]
    fn model_turns_and_missing_limits_fail() {
        let turn = format!("{REPLY}\n{}", r#"{"type":"assistant","message":{"model":"claude-fable-5-2"}}"#);
        assert!(parse_reply(turn.as_bytes()).is_err());
        let result = format!("{REPLY}\n{}", r#"{"type":"result","num_turns":1}"#);
        assert!(parse_reply(result.as_bytes()).is_err());
        let none = r#"{"type":"control_response","response":{"subtype":"success","request_id":"aiusage","response":{"rate_limits_available":false}}}"#;
        assert!(parse_reply(none.as_bytes()).is_err());
    }

    #[test]
    fn cache_rows_from_limits_and_untrusted_without_model_rows() {
        let cache: Value = serde_json::from_str(r#"{"five_hour":{"utilization":5,"resets_at":"2026-12-01T04:00:00+00:00"},"seven_day":{"utilization":40,"resets_at":"2026-12-02T21:00:00+00:00"},"limits":[{"kind":"weekly_scoped","percent":9,"resets_at":"2026-12-02T20:59:59+00:00","scope":{"model":{"display_name":"Opus 4"}}}]}"#).unwrap();
        let u = usage(&cache, None, 1.0, CACHE_SOURCE, true).unwrap();
        assert_eq!(u.windows[2].id, "claude.weekly.opus-4");
        let bare: Value = serde_json::from_str(r#"{"five_hour":{"utilization":5},"seven_day":{"utilization":40}}"#).unwrap();
        assert!(usage(&bare, None, 1.0, CACHE_SOURCE, true).is_err());
        assert_eq!(usage(&bare, None, 1.0, SOURCE, false).unwrap().windows.len(), 2);
    }

    #[test]
    fn environment_and_arguments_match_swift() {
        let base: HashMap<String, String> = [("PATH", "/bin"), ("CLAUDECODE", "1"), ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"), ("ANTHROPIC_API_KEY", "k")]
            .into_iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect();
        let env = child_environment(&base);
        assert_eq!(env.get("PATH").map(String::as_str), Some("/bin"));
        assert!(!env.contains_key("CLAUDECODE") && !env.contains_key("ANTHROPIC_API_KEY"));
        assert!(!env.contains_key("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"));
        assert_eq!(env.get("DISABLE_TELEMETRY").map(String::as_str), Some("1"));
        let args = arguments();
        assert!(args.iter().any(|a| a == "--disable-slash-commands"));
        assert!(args.last().unwrap().starts_with(r#"{"disableAllHooks":true,"env":{"ANTHROPIC_API_KEY":"""#));
        assert_eq!(slug("Sonnet 4.5"), "sonnet-4-5");
    }

    #[test]
    fn claude_cache_only_for_the_signed_in_account() {
        let dir = std::env::temp_dir().join(format!("aiusagekit-claudecfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(".claude.json");
        let write = |cache: &str, me: &str| {
            std::fs::write(&p, format!(r#"{{"oauthAccount":{{"accountUuid":"{me}"}},"cachedUsageUtilization":{{"fetchedAtMs":1796000000000,"accountUuid":"{cache}","utilization":{{"five_hour":{{}}}}}}}}"#)).unwrap()
        };
        write("a", "a");
        assert_eq!(read_claude_cache(&p).unwrap().0, 1_796_000_000.0);
        write("a", "b");
        assert!(read_claude_cache(&p).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
