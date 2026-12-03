//! Antigravity: two gates that start nothing, then `agy usage --json`.
//!
//! 1. agy's status line wrote `/tmp/agy_statusline_input.json` recently → use it.
//! 2. agy has been idle (its conversation databases unchanged since our last snapshot), no window
//!    has reset, and the snapshot is under an hour old → reuse it.
//! 3. Otherwise run agy's own usage command (~6 s, no model turn).
//!
//! The Swift CodexBarCore path first asks agy's local language server, which since agy 1.2.2
//! demands a CSRF token nobody outside agy can get, so those attempts always fail before falling
//! back to the same report. They are left out here. Section 4 of the investigation notes; the
//! gate rules are Swift `SharedCache.evaluateAntigravityStatusLine` / `evaluateIdleAntigravityCache`.

use crate::cache::{self, DiskRecord};
use crate::child::{self, RunError};
use crate::model::{plausible_reset, Error, Provider, ProviderUsage, UsageWindow, WindowKind};
use crate::time::{self, Instant};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

pub(crate) const SOURCE: &str = "antigravity.cli";
pub(crate) const STATUSLINE_SOURCE: &str = "antigravity.statusline-file";
const IDLE_CEILING: f64 = 3600.0;
const ACTIVITY_GRACE: f64 = 3.0;
/// What a signed-out agy prints, lowercased. `agy usage` says the second on stderr and exits 1
/// (measured, agy 1.5.22); the first is what `agy -p` printed before waiting for a sign-in nobody
/// here can give, kept in case an expired login still says it.
const SIGN_IN_PROMPTS: &[&str] = &["authentication required", "please sign in"];

// MARK: - which agy account a reading belongs to
//
// agy can be signed in to several Google accounts; switching affects only agy processes started
// afterwards, while running sessions keep the old one (owner, 2026-12-01). The status line file is
// written by a running session and `agy usage` is a fresh one, so the two can report different
// accounts (measured: 65% vs 30% weekly, different resets, at the same moment). Both gates only
// accept data of the *current* account: the one agy last signed in with, read from the
// `applyAuthResult: email=…` line agy writes to `~/.gemini/antigravity-cli/log/cli-*.log`.
//
// An account is only ever a tag: the first 16 hex digits of SHA-256 of the lower-cased e-mail.
// The e-mail stays in memory; no file and no log line holds it (owner's request). agy has no other
// account id: its log and its status line name an account only by e-mail. Swift `AgyAccount`.

pub(crate) fn account_tag(email: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(email.trim().to_lowercase().as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn default_agy_logs() -> PathBuf {
    crate::platform::home().join(".gemini/antigravity-cli/log")
}

const RECENT_LOG_WINDOW: f64 = 2.0 * 86400.0;
const RECENT_LOG_LIMIT: usize = 8;
const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;

/// The last `applyAuthResult` line of a glog text: `(when, tag)`. The year is the file's.
pub(crate) fn last_auth(text: &str, file_modified: Instant) -> Option<(Instant, String)> {
    let year = time::local_year(file_modified);
    let mut last: Option<(Instant, String)> = None;
    for line in text.lines() {
        let Some(pos) = line.find("applyAuthResult: email=") else { continue };
        let email: String = line[pos + "applyAuthResult: email=".len()..].chars().take_while(|c| *c != ',' && !c.is_whitespace()).collect();
        let b = line.as_bytes();
        if email.is_empty() || b.len() < 21 || b[5] != b' ' {
            continue;
        }
        let num = |r: std::ops::Range<usize>| std::str::from_utf8(&b[r]).ok()?.parse::<i32>().ok();
        let (Some(mo), Some(d), Some(h), Some(mi), Some(s)) = (num(1..3), num(3..5), num(6..8), num(9..11), num(12..14)) else { continue };
        let mut at = time::local_to_instant(year, mo, d, h, mi, s);
        // A December line in a January file is last year's.
        if at.is_some_and(|t| t > file_modified + 86400.0) {
            at = time::local_to_instant(year - 1, mo, d, h, mi, s);
        }
        let Some(at) = at else { continue };
        if last.as_ref().is_none_or(|(t, _)| at >= *t) {
            last = Some((at, account_tag(&email)));
        }
    }
    last
}

fn read_log(path: &Path) -> Option<(String, Instant)> {
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > MAX_LOG_BYTES {
        return None;
    }
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs_f64();
    Some((String::from_utf8_lossy(&std::fs::read(path).ok()?).into_owned(), modified))
}

/// The account in one log file (the one `agy --log-file … usage` wrote).
pub(crate) fn tag_in_log_file(path: &Path) -> Option<String> {
    let (text, modified) = read_log(path)?;
    last_auth(&text, modified).map(|(_, t)| t)
}

/// The account agy last signed in with; `None` when no recent log says (the gates then fall back).
pub(crate) fn current_account(dir: &Path, now: Instant) -> Option<String> {
    let mut recent: Vec<(PathBuf, Instant)> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.starts_with("cli-") && n.ends_with(".log")))
        .filter_map(|e| Some((e.path(), mtime(&e.path())?)))
        .filter(|(_, m)| now - m <= RECENT_LOG_WINDOW)
        .collect();
    recent.sort_by(|a, b| b.1.total_cmp(&a.1));
    recent
        .iter()
        .take(RECENT_LOG_LIMIT)
        .filter_map(|(p, _)| read_log(p).and_then(|(text, m)| last_auth(&text, m)))
        .max_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, t)| t)
}

pub(crate) fn default_statusline() -> PathBuf {
    PathBuf::from("/tmp/agy_statusline_input.json")
}

pub(crate) fn default_activity_files() -> Vec<PathBuf> {
    let d = crate::platform::home().join(".gemini/antigravity-cli");
    ["conversation_summaries.db-wal", "conversation_summaries.db", "jetbox_summaries_proto.pb"]
        .iter()
        .map(|f| d.join(f))
        .collect()
}

struct Bucket {
    key: &'static str,
    id: &'static str,
    title: &'static str,
    group: &'static str,
    kind: WindowKind,
    seconds: f64,
}

/// The bucket ids agy reports, and the window ids/titles the cache has always held for them.
const BUCKETS: [Bucket; 5] = [
    Bucket { key: "gemini-5h", id: "antigravity.gemini-5h", title: "Gemini 5-hour", group: "Gemini", kind: WindowKind::Session, seconds: 18_000.0 },
    Bucket { key: "gemini-weekly", id: "antigravity.gemini-weekly", title: "Gemini weekly", group: "Gemini", kind: WindowKind::Weekly, seconds: 604_800.0 },
    Bucket { key: "3p-5h", id: "antigravity.3p-5h", title: "Claude/GPT 5-hour", group: "Claude/GPT", kind: WindowKind::Session, seconds: 18_000.0 },
    Bucket { key: "3p-weekly", id: "antigravity.3p-weekly", title: "Claude/GPT weekly", group: "Claude/GPT", kind: WindowKind::Weekly, seconds: 604_800.0 },
    Bucket { key: "gemini-argon-wtu-weekly", id: "antigravity.argon-weekly", title: "Gemini 4 Argon weekly", group: "Gemini 4 Argon", kind: WindowKind::Weekly, seconds: 604_800.0 },
];

fn mtime(p: &Path) -> Option<Instant> {
    std::fs::metadata(p).ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs_f64())
}

fn remaining_fraction(obj: &Value) -> Option<f64> {
    obj.get("remaining_fraction")
        .or_else(|| obj.get("remainingFraction"))
        .and_then(Value::as_f64)
        .filter(|x| x.is_finite() && *x >= 0.0 && *x <= 1.5)
}

fn reset_time(obj: &Value) -> Option<Instant> {
    obj.get("reset_time").or_else(|| obj.get("resetTime")).and_then(Value::as_str).and_then(time::parse_iso8601)
}

fn used_from_remaining(r: f64) -> f64 {
    ((1.0 - r.min(1.0)) * 100.0).round().max(0.0)
}

// MARK: - gate 1: the status line file

pub(crate) enum StatusLine {
    Hit { usage: ProviderUsage, trigger: &'static str, file_age: f64 },
    Miss(String),
}

/// `current_tag`: agy's current account; the file comes from some running session, which may still
/// be on the account from before a switch. Unknown → compare with the cached snapshot's account;
/// both unknown → no comparison.
pub(crate) fn evaluate_statusline(
    max_age: f64,
    cached_stored_at: Option<Instant>,
    cached_tag: Option<&str>,
    current_tag: Option<&str>,
    file: &Path,
    now: Instant,
) -> StatusLine {
    let Some(mt) = mtime(file) else { return StatusLine::Miss("file_missing".into()) };
    let file_age = (now - mt).max(0.0);
    let window = max_age.max(300.0);
    let within = now - mt <= window;
    let newer = cached_stored_at.is_some_and(|s| mt > s);
    if !within && !newer {
        return StatusLine::Miss(format!("stale(fileAge={file_age:.1}s>{window:.0}s)"));
    }
    let Some(parsed) = std::fs::read(file).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
        return StatusLine::Miss("invalid_json".into());
    };
    let Some(quota) = parsed.get("quota").filter(|q| q.is_object()) else {
        return StatusLine::Miss("invalid_json".into());
    };
    let statusline_tag = parsed.get("email").and_then(Value::as_str).filter(|e| !e.is_empty()).map(account_tag);
    if let Some(expected) = current_tag.or(cached_tag) {
        match &statusline_tag {
            None => return StatusLine::Miss("no_account".into()),
            Some(t) if t != expected => return StatusLine::Miss("other_account".into()),
            _ => {}
        }
    }
    let plan = parsed.get("plan_tier").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    let mut windows = vec![];
    for b in &BUCKETS {
        let Some(obj) = quota.get(b.key).filter(|o| o.is_object()) else { continue };
        // The 3p buckets never decide whether the file is usable (owner's ruling, 2026-11-30).
        let decides = !cache::is_antigravity_third_party(b.id);
        let remaining = remaining_fraction(obj);
        if decides && remaining.is_none() {
            return StatusLine::Miss(format!("invalid_fraction({})", b.id));
        }
        let parsed_reset = reset_time(obj);
        if decides && parsed_reset.is_none() {
            return StatusLine::Miss(format!("invalid_reset({})", b.id));
        }
        let reset = plausible_reset(parsed_reset);
        if decides && reset.is_some_and(|r| r <= now) {
            return StatusLine::Miss(format!("reset_passed({})", b.id));
        }
        windows.push(UsageWindow {
            id: b.id.into(),
            title: b.title.into(),
            group: Some(b.group.into()),
            kind: b.kind,
            used_percent: remaining.map(used_from_remaining),
            resets_at: reset,
            window_seconds: Some(b.seconds),
        });
    }
    let has = |id: &str| windows.iter().any(|w| w.id == id);
    if !has("antigravity.gemini-5h") || !has("antigravity.gemini-weekly") {
        return StatusLine::Miss(format!("insufficient_buckets({})", windows.len()));
    }
    StatusLine::Hit {
        usage: ProviderUsage {
            provider: Provider::Antigravity,
            plan,
            windows,
            fetched_at: mt,
            source: STATUSLINE_SOURCE.into(),
            account_tag: statusline_tag,
        },
        trigger: if within { "fresh" } else { "newer_than_cache" },
        file_age,
    }
}

// MARK: - gate 2: idle reuse

pub(crate) enum Idle {
    Reuse { usage: ProviderUsage, cache_age: f64, delta: Option<f64>, file: Option<String>, next_reset_in: Option<f64> },
    Bypass(String),
}

/// `current_tag`: after an account switch an idle agy must not keep serving the old account's
/// snapshot; a snapshot with no account (an older writer) is not reused either. Unknown → no check.
pub(crate) fn evaluate_idle(record: Option<&DiskRecord>, max_age: f64, activity: &[PathBuf], current_tag: Option<&str>, now: Instant) -> Idle {
    if max_age <= 0.0 {
        return Idle::Bypass("force_refresh(maxAge=0)".into());
    }
    let Some((record, stored, usage)) = record
        .filter(|r| r.provider == Provider::Antigravity)
        .and_then(|r| Some((r, r.stored_at?, r.to_usage()?)))
    else {
        return Idle::Bypass("no_cache".into());
    };
    if record.is_empty_antigravity() {
        return Idle::Bypass("empty_cache".into());
    }
    if let Some(current) = current_tag {
        match record.account_tag.as_deref() {
            None => return Idle::Bypass("account_unknown".into()),
            Some(t) if t != current => return Idle::Bypass("account_switched".into()),
            _ => {}
        }
    }
    let mut next_reset_in: Option<f64> = None;
    for w in usage.windows.iter().filter(|w| cache::counts_for_reset_decisions(w)) {
        let Some(r) = w.resets_at else { continue };
        if r <= now {
            return Idle::Bypass(format!("reset_passed(window={})", w.id));
        }
        next_reset_in = Some(next_reset_in.map_or(r - now, |m| m.min(r - now)));
    }
    let cache_age = (now - stored).max(0.0);
    if cache_age >= IDLE_CEILING {
        return Idle::Bypass(format!("idle_ceiling_60m(cacheAge={cache_age:.0}s)"));
    }
    let latest = activity
        .iter()
        .filter_map(|p| Some((p.file_name()?.to_string_lossy().into_owned(), mtime(p)?)))
        .fold(None::<(String, f64)>, |best, (n, t)| match best {
            Some((_, bt)) if bt >= t => best,
            _ => Some((n, t)),
        });
    let delta = latest.as_ref().map(|(_, t)| t - stored);
    if let Some((name, t)) = &latest {
        if *t > stored + ACTIVITY_GRACE {
            return Idle::Bypass(format!("activity_detected(file={name},delta={:+.1}s)", t - stored));
        }
    }
    Idle::Reuse { usage, cache_age, delta, file: latest.map(|(n, _)| n), next_reset_in }
}

// MARK: - live: agy usage

pub(crate) fn fetch(env: &HashMap<String, String>, work_dir: &Path, timeout: Duration) -> Result<ProviderUsage, Error> {
    let binary = child::resolve("agy", env).ok_or_else(|| Error::failed(Provider::Antigravity, "agy not found in PATH"))?;
    let mut env = env.clone();
    // No self-update, no browser sign-in, no interactive sign-in (hemsoft-dev/codexbar, agy 1.4.10+).
    env.insert("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "true".into());
    env.insert("AGY_CLI_NONINTERACTIVE_HEADLESS".into(), "true".into());
    env.insert("AGY_CLI_INTERACTIVE_HEADLESS".into(), "false".into());
    let log_file = work_dir.join(format!("agy-{}.log", std::process::id()));
    let log_arg = log_file.to_string_lossy().into_owned();
    // agy's own deadline sits inside ours, so a slow report ends as agy's error, not our kill.
    let print_timeout = format!("{}s", timeout.as_secs().saturating_sub(2).max(5));
    // `--log-file` and `--print-timeout` are agy's own flags and must come before `usage`: after it,
    // agy exits 2 with "flags provided but not defined" (agy 1.5.22).
    let args = ["--log-file", log_arg.as_str(), "--print-timeout", print_timeout.as_str(), "usage", "--json"];
    let result = child::run_to_exit(&binary, &args, &env, work_dir, None, timeout, SIGN_IN_PROMPTS);
    let signed_out = std::fs::read_to_string(&log_file).is_ok_and(|t| {
        let t = t.to_lowercase();
        SIGN_IN_PROMPTS.iter().any(|p| t.contains(p))
    });
    // Which account this reading is: agy wrote `applyAuthResult` into our `--log-file`. Only the tag is kept.
    let tag = tag_in_log_file(&log_file);
    let _ = std::fs::remove_file(&log_file);
    let out = match result {
        Ok(out) => out,
        Err(RunError::Aborted) => return Err(Error::failed(Provider::Antigravity, "agy is signed out")),
        Err(RunError::Timeout) if signed_out => return Err(Error::failed(Provider::Antigravity, "agy is signed out")),
        Err(RunError::Timeout) => return Err(Error::timeout(Provider::Antigravity, format!("timed out after {}s", timeout.as_secs()))),
        Err(RunError::Spawn) => return Err(Error::failed(Provider::Antigravity, "could not start agy")),
    };
    parse_report(&out, time::now())
        .map(|u| ProviderUsage { account_tag: tag, ..u })
        .map_err(|e| if signed_out { Error::failed(Provider::Antigravity, "agy is signed out") } else { e })
}

/// `{"status":"SUCCESS","num_turns":0,"command":{"name":"usage","data":{"groups":[{"name":…,"buckets":[…]}]}}}`
pub(crate) fn parse_report(stdout: &[u8], now: Instant) -> Result<ProviderUsage, Error> {
    let fail = |m: &str| Error::failed(Provider::Antigravity, m);
    let v: Value = serde_json::from_slice(stdout).map_err(|_| fail("agy gave no usage report"))?;
    if v.get("num_turns").and_then(Value::as_i64).is_some_and(|n| n > 0) {
        return Err(fail("agy started a model turn"));
    }
    if v.get("status").and_then(Value::as_str) != Some("SUCCESS") || v.pointer("/command/name").and_then(Value::as_str) != Some("usage") {
        return Err(fail("agy gave no usage report (signed out?)"));
    }
    let groups = v.pointer("/command/data/groups").and_then(Value::as_array).ok_or_else(|| fail("agy usage report has no groups"))?;
    let mut windows = vec![];
    for g in groups {
        let short = short_group(g.get("name").and_then(Value::as_str).unwrap_or(""));
        for b in g.get("buckets").and_then(Value::as_array).into_iter().flatten() {
            let Some(key) = b.get("id").and_then(Value::as_str) else { continue };
            let window_kind = b.get("window").and_then(Value::as_str).unwrap_or("");
            let (id, title, group, kind, seconds) = match BUCKETS.iter().find(|k| k.key == key) {
                Some(k) => (k.id.to_string(), k.title.to_string(), k.group.to_string(), k.kind, Some(k.seconds)),
                None => {
                    let (kind, label, secs) = match window_kind {
                        "5h" => (WindowKind::Session, "5-hour", Some(18_000.0)),
                        "weekly" => (WindowKind::Weekly, "weekly", Some(604_800.0)),
                        _ => (WindowKind::Other, window_kind, None),
                    };
                    (format!("antigravity.{key}"), format!("{short} {label}"), short.clone(), kind, secs)
                }
            };
            if windows.iter().any(|w: &UsageWindow| w.id == id) {
                continue;
            }
            windows.push(UsageWindow {
                id,
                title,
                group: Some(group),
                kind,
                used_percent: remaining_fraction(b).map(used_from_remaining),
                resets_at: plausible_reset(reset_time(b)),
                window_seconds: seconds,
            });
        }
    }
    if windows.is_empty() {
        return Err(fail("no quota windows returned"));
    }
    Ok(ProviderUsage { provider: Provider::Antigravity, plan: None, windows, fetched_at: now, source: SOURCE.into(), account_tag: None })
}

/// `Gemini Models` → `Gemini`, `Claude and GPT models` → `Claude/GPT`.
fn short_group(name: &str) -> String {
    let base = name.trim_end_matches(" Models").trim_end_matches(" models");
    if base.eq_ignore_ascii_case("Claude and GPT") { "Claude/GPT".into() } else { base.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// agy 1.5.20, 2026-12-01 (values and descriptions replaced).
    const REPORT: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"…","duration_seconds":0,"num_turns":0,"usage":{"total_tokens":0},
    "command":{"name":"usage","data":{"description":"…","groups":[
      {"name":"Gemini Models","description":"…","buckets":[
        {"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.3472771942615509,"reset_time":"2026-12-03T22:00:40Z"},
        {"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.9241616725921631,"reset_time":"2026-12-01T04:30:04Z"}]},
      {"name":"Claude and GPT models","buckets":[
        {"id":"3p-weekly","window":"weekly","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},
        {"id":"3p-5h","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},
        {"id":"new-bucket","window":"5h","remaining_fraction":0.5,"reset_time":"2026-12-01T04:30:04Z"}]}]}}}"#;

    #[test]
    fn report_maps_to_the_existing_ids() {
        let u = parse_report(REPORT.as_bytes(), 1.0).unwrap();
        let w = |id: &str| u.window(id).unwrap().clone();
        assert_eq!(w("antigravity.gemini-weekly").used_percent, Some(65.0));
        assert_eq!(w("antigravity.gemini-5h").used_percent, Some(8.0));
        assert_eq!(w("antigravity.gemini-5h").title, "Gemini 5-hour");
        assert_eq!(w("antigravity.3p-5h").group.as_deref(), Some("Claude/GPT"));
        assert_eq!(w("antigravity.3p-5h").resets_at, None, "1970 means no reset time");
        assert_eq!(w("antigravity.new-bucket").title, "Claude/GPT 5-hour");
        assert_eq!(u.source, "antigravity.cli");
    }

    #[test]
    fn model_turns_and_failures_are_errors() {
        assert!(parse_report(br#"{"status":"SUCCESS","num_turns":1,"command":{"name":"usage","data":{"groups":[]}}}"#, 1.0).is_err());
        assert!(parse_report(br#"{"status":"ERROR","response":"Please sign in"}"#, 1.0).is_err());
        assert!(parse_report(b"not json", 1.0).is_err());
    }

    fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, text).unwrap();
        p
    }

    #[test]
    fn statusline_gate_follows_swift_rules() {
        let dir = std::env::temp_dir().join(format!("aiusagekit-sl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let now = time::now();
        let reset = time::format_utc(now + 3600.0);
        let ok = format!(r#"{{"plan_tier":" Google AI Pro ","quota":{{"gemini-5h":{{"remaining_fraction":0.9,"reset_time":"{reset}"}},"gemini-weekly":{{"remaining_fraction":0.5,"reset_time":"{reset}"}},"3p-5h":{{"remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}}}}}}"#);
        let p = write(&dir, "sl.json", &ok);
        match evaluate_statusline(120.0, None, None, None, &p, now) {
            StatusLine::Hit { usage, trigger, .. } => {
                assert_eq!(trigger, "fresh");
                assert_eq!(usage.plan.as_deref(), Some("Google AI Pro"));
                assert_eq!(usage.window("antigravity.gemini-5h").unwrap().used_percent, Some(10.0));
                assert_eq!(usage.window("antigravity.3p-5h").unwrap().resets_at, None);
            }
            StatusLine::Miss(r) => panic!("{r}"),
        }
        let past = time::format_utc(now - 10.0);
        let p = write(&dir, "sl2.json", &ok.replacen(&reset, &past, 1));
        assert!(matches!(evaluate_statusline(120.0, None, None, None, &p, now), StatusLine::Miss(r) if r == "reset_passed(antigravity.gemini-5h)"));
        assert!(matches!(evaluate_statusline(120.0, None, None, None, &dir.join("none"), now), StatusLine::Miss(r) if r == "file_missing"));
        assert!(matches!(evaluate_statusline(120.0, None, None, None, &p, now + 1000.0), StatusLine::Miss(r) if r.starts_with("stale(")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn idle_gate_reuses_until_activity_reset_or_ceiling() {
        let dir = std::env::temp_dir().join(format!("aiusagekit-idle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = write(&dir, "conversation_summaries.db", "x");
        let db_time = mtime(&db).unwrap();
        let now = db_time + 100.0;
        let mut r = DiskRecord::empty(Provider::Antigravity);
        r.stored_at = Some(db_time + 10.0);
        r.fetched_at = r.stored_at;
        r.source = Some(SOURCE.into());
        r.windows = vec![UsageWindow {
            id: "antigravity.gemini-5h".into(),
            title: "Gemini 5-hour".into(),
            group: Some("Gemini".into()),
            kind: WindowKind::Session,
            used_percent: Some(1.0),
            resets_at: Some(now + 50.0),
            window_seconds: Some(18_000.0),
        }];
        let files = vec![db.clone()];
        assert!(matches!(evaluate_idle(Some(&r), 180.0, &files, None, now), Idle::Reuse { .. }));
        assert!(matches!(evaluate_idle(Some(&r), 0.0, &files, None, now), Idle::Bypass(x) if x.starts_with("force_refresh")));
        assert!(matches!(evaluate_idle(Some(&r), 180.0, &files, None, now + 60.0), Idle::Bypass(x) if x.starts_with("reset_passed")));
        r.stored_at = Some(db_time - 10.0);
        assert!(matches!(evaluate_idle(Some(&r), 180.0, &files, None, now), Idle::Bypass(x) if x.starts_with("activity_detected")));
        r.stored_at = Some(now - 4000.0);
        r.windows[0].resets_at = Some(now + 5000.0);
        assert!(matches!(evaluate_idle(Some(&r), 180.0, &[], None, now), Idle::Bypass(x) if x.starts_with("idle_ceiling_60m")));
        let _ = std::fs::remove_dir_all(dir);
    }

    const A: &str = "user@example.com";
    const B: &str = "other@example.com";

    #[test]
    fn tag_is_the_same_digest_as_swift() {
        assert_eq!(account_tag(" User@Example.com "), "b4c9a289323b21a0");
        assert_ne!(account_tag(A), account_tag(B));
    }

    #[test]
    fn current_account_is_the_latest_login_across_recent_logs() {
        let dir = std::env::temp_dir().join(format!("aiusagekit-agylogs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        write(&dir, "cli-20261127_093414.log", &format!("I1201 08:00:00.000000 1 x.go:1] applyAuthResult: email={B}, authMethod=consumer\n"));
        write(&dir, "cli-20261201_122130.log", &format!("I1201 09:00:00.000000 1 x.go:1] applyAuthResult: email={B}, authMethod=consumer\nI1201 12:21:30.678628 1 x.go:1] applyAuthResult: email={A}, authMethod=consumer\n"));
        write(&dir, "other.txt", "unrelated");
        assert_eq!(current_account(&dir, time::now()), Some(account_tag(A)));
        assert_eq!(current_account(&dir.join("missing"), time::now()), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn both_gates_only_accept_the_current_account() {
        let dir = std::env::temp_dir().join(format!("aiusagekit-agyacct-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let now = time::now();
        let reset = time::format_utc(now + 3600.0);
        let p = write(&dir, "sl.json", &format!(r#"{{"email":"{B}","quota":{{"gemini-5h":{{"remaining_fraction":0.9,"reset_time":"{reset}"}},"gemini-weekly":{{"remaining_fraction":0.5,"reset_time":"{reset}"}}}}}}"#));
        let (a, b) = (account_tag(A), account_tag(B));
        assert!(matches!(evaluate_statusline(120.0, None, None, Some(&a), &p, now), StatusLine::Miss(r) if r == "other_account"));
        assert!(matches!(evaluate_statusline(120.0, None, Some(&a), None, &p, now), StatusLine::Miss(_)));
        match evaluate_statusline(120.0, None, None, Some(&b), &p, now) {
            StatusLine::Hit { usage, .. } => assert_eq!(usage.account_tag.as_deref(), Some(b.as_str())),
            StatusLine::Miss(r) => panic!("{r}"),
        }
        let mut r = DiskRecord::empty(Provider::Antigravity);
        r.stored_at = Some(now - 60.0);
        r.fetched_at = r.stored_at;
        r.source = Some(SOURCE.into());
        r.windows = vec![UsageWindow { id: "antigravity.gemini-5h".into(), title: "Gemini 5-hour".into(), group: Some("Gemini".into()), kind: WindowKind::Session, used_percent: Some(1.0), resets_at: Some(now + 600.0), window_seconds: Some(18_000.0) }];
        assert!(matches!(evaluate_idle(Some(&r), 180.0, &[], Some(&a), now), Idle::Bypass(x) if x == "account_unknown"));
        r.account_tag = Some(b.clone());
        assert!(matches!(evaluate_idle(Some(&r), 180.0, &[], Some(&a), now), Idle::Bypass(x) if x == "account_switched"));
        r.account_tag = Some(a.clone());
        assert!(matches!(evaluate_idle(Some(&r), 180.0, &[], Some(&a), now), Idle::Reuse { .. }));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A stand-in `agy` that answers only the argument order the real one accepts (agy 1.5.22 exits 2
    /// on `usage --json --log-file …`), and, when `signed-out` exists beside it, does what a
    /// signed-out `agy usage` does: nothing on stdout, one line on stderr, exit 1. The real one writes
    /// the line and exits together; this one closes stdout first and says it 0.2 s later, the harder
    /// order, so a reader that stops at stdout's EOF misses it every time.
    fn fake_agy(dir: &Path) -> HashMap<String, String> {
        use std::os::unix::fs::PermissionsExt;
        let script = r#"#!/bin/sh
here=$(dirname "$0")
if [ $# -ne 6 ] || [ "$1" != --log-file ] || [ "$3" != --print-timeout ] || [ "$5" != usage ] || [ "$6" != --json ]; then
  echo "Error: flags provided but not defined: $*" >&2; exit 2
fi
if [ -f "$here/signed-out" ]; then
  exec 1>&-; sleep 0.2
  echo 'Error: Please sign in to view account usage. Launch the CLI without arguments to sign in.' >&2; exit 1
fi
cat "$here/report.json"
"#;
        let agy = dir.join("agy");
        std::fs::write(&agy, script).unwrap();
        std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.join("report.json"), REPORT).unwrap();
        HashMap::from([("PATH".to_string(), format!("{}:/usr/bin:/bin", dir.display()))])
    }

    #[test]
    fn fetch_runs_agy_usage_and_tells_signed_out_from_stderr() {
        let dir = std::env::temp_dir().join(format!("aiusagekit-agyusage-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let env = fake_agy(&dir);
        let u = fetch(&env, &dir, Duration::from_secs(10)).unwrap();
        assert_eq!(u.window("antigravity.gemini-5h").unwrap().used_percent, Some(8.0));
        std::fs::write(dir.join("signed-out"), "").unwrap();
        for _ in 0..5 {
            let e = fetch(&env, &dir, Duration::from_secs(10)).unwrap_err();
            assert_eq!(e.message, "agy is signed out");
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
