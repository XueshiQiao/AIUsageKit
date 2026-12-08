//! Antigravity: `agy usage --json`, agy's own usage command (~6 s, no model turn), on every read
//! the cache could not answer.
//!
//! There used to be two gates in front of it that started nothing: agy's status line file, and
//! "agy has been idle since our last snapshot, reuse it for up to an hour". Both dated from when
//! reading agy was costly and unreliable (the Swift CodexBarCore path asked agy's language server,
//! which since agy 1.2.2 demands a CSRF token nobody outside agy can get). Once agy had a usage
//! command of its own they only made the numbers go stale: the idle gate judged activity by this
//! Mac's agy files alone, so an account used elsewhere kept showing old numbers, and a snapshot it
//! reused kept its old time, so clients said "52m ago" for numbers that were current. Removed on
//! the owner's word, 2026-12-08; a five-minute refresh at most is the accepted cost.

use crate::child::{self, RunError};
use crate::model::{plausible_reset, Error, Provider, ProviderUsage, UsageWindow, WindowKind};
use crate::time::{self, Instant};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

pub(crate) const SOURCE: &str = "antigravity.cli";
/// What a signed-out agy prints, lowercased. `agy usage` says the second on stderr and exits 1
/// (measured, agy 1.5.22); the first is what `agy -p` printed before waiting for a sign-in nobody
/// here can give, kept in case an expired login still says it.
const SIGN_IN_PROMPTS: &[&str] = &["authentication required", "please sign in"];

// MARK: - which agy account a reading belongs to
//
// agy can be signed in to several Google accounts; `agy usage` is a fresh process and so always
// reports the account agy last signed in with. Which one that was is read from the
// `applyAuthResult: email=…` line agy writes into our `--log-file`, and kept on the snapshot.
//
// An account is only ever a tag: the first 16 hex digits of SHA-256 of the lower-cased e-mail.
// The e-mail stays in memory; no file and no log line holds it (owner's request). Swift `AgyAccount`.

pub(crate) fn account_tag(email: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(email.trim().to_lowercase().as_bytes());
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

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

    const A: &str = "user@example.com";
    const B: &str = "other@example.com";

    #[test]
    fn tag_is_the_same_digest_as_swift() {
        assert_eq!(account_tag(" User@Example.com "), "b4c9a289323b21a0");
        assert_ne!(account_tag(A), account_tag(B));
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
