//! The shared cache and the single-flight lock: `~/Library/Caches/AIUsageKit/v1/<provider>.json`
//! and `<provider>.lock`. Byte-for-byte the Swift `SharedCache` contract:
//!
//! - one record per provider, never an e-mail in it;
//! - `storedAt` (this machine's wall clock at the write) decides freshness and "just reset",
//!   never the provider's `fetchedAt`;
//! - a failed fetch keeps the old snapshot and sets `retryAfter`, so peers queued on the lock do
//!   not rerun the failing CLI in the same second;
//! - writes go to a temp file and `rename`; the lock is `flock(LOCK_EX|LOCK_NB)` polled every
//!   150 ms on an `O_CLOEXEC` descriptor, so no child CLI ever inherits it.
//!
//! The file is written the way Swift's `JSONEncoder([.prettyPrinted, .sortedKeys], .iso8601)`
//! writes it (`"key" : value`, `\/`, whole numbers without `.0`, dates without fractions), so a
//! file written here is indistinguishable from one written by Swift. The fraction rule is the one
//! that matters: Swift's `.iso8601` decoder rejects `…:10.5Z` and would drop the whole record.

use crate::log;
use crate::model::{Provider, UsageWindow};
use crate::time::{self, Instant};
use serde_json::{Map, Value};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) const FAILURE_BACKOFF: f64 = 20.0;
pub(crate) const ANTIGRAVITY_FAILURE_BACKOFF: f64 = 120.0;
const MAX_RECORD_BYTES: u64 = 256 * 1024;

pub(crate) fn failure_backoff(p: Provider) -> f64 {
    match p {
        Provider::Antigravity => ANTIGRAVITY_FAILURE_BACKOFF,
        _ => FAILURE_BACKOFF,
    }
}

pub(crate) fn v1_dir(base: &Path) -> PathBuf {
    let d = base.join("v1");
    log::ensure_directory(&d);
    d
}

pub(crate) fn cache_file(base: &Path, p: Provider) -> PathBuf {
    v1_dir(base).join(format!("{}.json", p.raw()))
}

fn lock_file(base: &Path, p: Provider) -> PathBuf {
    v1_dir(base).join(format!("{}.lock", p.raw()))
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DiskRecord {
    pub provider: Provider,
    pub plan: Option<String>,
    pub windows: Vec<UsageWindow>,
    pub fetched_at: Option<Instant>,
    pub stored_at: Option<Instant>,
    pub source: Option<String>,
    pub fetched_by: Option<String>,
    pub last_attempt_at: Option<Instant>,
    pub retry_after: Option<Instant>,
    /// Only `failed` / `timeout` / `busy`, never error text.
    pub last_error_kind: Option<String>,
    /// Antigravity: the agy account of the snapshot (a digest, not the e-mail). Older writers omit it.
    pub account_tag: Option<String>,
}

impl DiskRecord {
    pub fn empty(provider: Provider) -> Self {
        DiskRecord {
            provider,
            plan: None,
            windows: vec![],
            fetched_at: None,
            stored_at: None,
            source: None,
            fetched_by: None,
            last_attempt_at: None,
            retry_after: None,
            last_error_kind: None,
            account_tag: None,
        }
    }

    pub fn has_snapshot(&self) -> bool {
        self.stored_at.is_some() && self.fetched_at.is_some() && self.source.is_some()
    }

    pub fn to_usage(&self) -> Option<crate::ProviderUsage> {
        self.stored_at?;
        Some(crate::ProviderUsage {
            provider: self.provider,
            plan: self.plan.clone(),
            windows: self.windows.clone(),
            fetched_at: self.fetched_at?,
            source: self.source.clone()?,
            account_tag: self.account_tag.clone(),
        })
    }

    /// An Antigravity record with no quota in it (the old offline fallback, or empty) is never
    /// a usable snapshot.
    pub fn is_empty_antigravity(&self) -> bool {
        self.provider == Provider::Antigravity
            && (self.source.as_deref() == Some("antigravity.offline") || self.windows.is_empty())
    }

    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        let date = |t: Option<Instant>| t.map(|t| Value::from(time::format_utc(t)));
        let mut put = |k: &str, v: Option<Value>| {
            if let Some(v) = v {
                m.insert(k.into(), v);
            }
        };
        put("accountTag", self.account_tag.clone().map(Value::from));
        put("fetchedAt", date(self.fetched_at));
        put("fetchedBy", self.fetched_by.clone().map(Value::from));
        put("lastAttemptAt", date(self.last_attempt_at));
        put("lastErrorKind", self.last_error_kind.clone().map(Value::from));
        put("plan", self.plan.clone().map(Value::from));
        put("provider", Some(Value::from(self.provider.raw())));
        put("retryAfter", date(self.retry_after));
        put("source", self.source.clone().map(Value::from));
        put("storedAt", date(self.stored_at));
        put("windows", Some(Value::Array(self.windows.iter().map(UsageWindow::to_json).collect())));
        Value::Object(m)
    }

    /// Like Swift's `Codable` decode: `provider` and `windows` are required, a date that is
    /// present but unparsable fails the whole record.
    pub fn from_json(v: &Value) -> Option<Self> {
        let date = |k: &str| -> Option<Option<Instant>> {
            match v.get(k) {
                None | Some(Value::Null) => Some(None),
                Some(Value::String(s)) => time::parse_iso8601(s).map(Some),
                _ => None,
            }
        };
        let text = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let windows = v.get("windows")?.as_array()?.iter().map(UsageWindow::from_json).collect::<Option<Vec<_>>>()?;
        Some(DiskRecord {
            provider: Provider::from_raw(v.get("provider")?.as_str()?)?,
            plan: text("plan"),
            windows,
            fetched_at: date("fetchedAt")?,
            stored_at: date("storedAt")?,
            source: text("source"),
            fetched_by: text("fetchedBy"),
            last_attempt_at: date("lastAttemptAt")?,
            retry_after: date("retryAfter")?,
            last_error_kind: text("lastErrorKind"),
            account_tag: text("accountTag"),
        })
    }
}

// MARK: - Swift-compatible JSON text

fn escape(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '/' => out.push_str("\\/"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_value(v: &Value, indent: usize, out: &mut String) {
    let pad = |n: usize| " ".repeat(n);
    match v {
        Value::Object(m) if m.is_empty() => out.push_str("{\n\n}"),
        Value::Object(m) => {
            out.push_str("{\n");
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            for (i, k) in keys.iter().enumerate() {
                out.push_str(&pad(indent + 2));
                escape(k, out);
                out.push_str(" : ");
                write_value(&m[*k], indent + 2, out);
                out.push_str(if i + 1 < keys.len() { ",\n" } else { "\n" });
            }
            out.push_str(&pad(indent));
            out.push('}');
        }
        Value::Array(a) if a.is_empty() => out.push_str("[\n\n]"),
        Value::Array(a) => {
            out.push_str("[\n");
            for (i, x) in a.iter().enumerate() {
                out.push_str(&pad(indent + 2));
                write_value(x, indent + 2, out);
                out.push_str(if i + 1 < a.len() { ",\n" } else { "\n" });
            }
            out.push_str(&pad(indent));
            out.push(']');
        }
        Value::String(s) => escape(s, out),
        other => out.push_str(&other.to_string()),
    }
}

pub(crate) fn swift_json(v: &Value) -> String {
    let mut out = String::new();
    write_value(v, 0, &mut out);
    out
}

// MARK: - lock-free read, atomic write

pub(crate) fn read_record(base: &Path, p: Provider) -> Option<DiskRecord> {
    let path = cache_file(base, p);
    let meta = std::fs::metadata(&path).ok()?;
    if meta.len() == 0 || meta.len() > MAX_RECORD_BYTES {
        return None;
    }
    let v: Value = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
    DiskRecord::from_json(&v).filter(|r| r.provider == p)
}

pub(crate) fn write_success(base: &Path, usage: &crate::ProviderUsage, now: Instant) {
    let record = DiskRecord {
        provider: usage.provider,
        plan: usage.plan.clone(),
        windows: usage.windows.clone(),
        fetched_at: Some(usage.fetched_at),
        stored_at: Some(now),
        source: Some(usage.source.clone()),
        fetched_by: Some(log::process_tag()),
        last_attempt_at: Some(now),
        retry_after: None,
        last_error_kind: None,
        account_tag: usage.account_tag.clone(),
    };
    write_record(base, &record);
}

pub(crate) fn write_failure(base: &Path, p: Provider, kind: &str, now: Instant, backoff: f64) {
    let mut record = read_record(base, p).unwrap_or_else(|| DiskRecord::empty(p));
    record.last_attempt_at = Some(now);
    record.retry_after = Some(now + backoff);
    record.last_error_kind = Some(kind.to_string());
    write_record(base, &record);
}

fn write_record(base: &Path, record: &DiskRecord) {
    let dir = v1_dir(base);
    let target = dir.join(format!("{}.json", record.provider.raw()));
    let nonce = format!("{:x}{:x}", (time::now() * 1e6) as u64, std::process::id());
    let temp = dir.join(format!(".{}.json.tmp.{}.{nonce}", record.provider.raw(), std::process::id()));
    let text = swift_json(&record.to_json());
    let Ok(c) = CString::new(temp.as_os_str().as_bytes()) else { return };
    let wrote = unsafe {
        let fd = libc::open(c.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_CLOEXEC, 0o600);
        if fd < 0 {
            return;
        }
        libc::fchmod(fd, 0o600);
        let n = libc::write(fd, text.as_ptr().cast(), text.len());
        libc::close(fd);
        n == text.len() as isize
    };
    if !wrote || std::fs::rename(&temp, &target).is_err() {
        let _ = std::fs::remove_file(&temp);
    }
}

// MARK: - freshness

/// Whether a window takes part in "is this snapshot usable / did a window just reset".
/// Antigravity's Claude/GPT (3p) windows never do (owner's ruling, 2026-11-30): an account with no
/// 3p quota reports a 1970 reset there, which made every fetch look like a fresh reset.
pub(crate) fn counts_for_reset_decisions(w: &UsageWindow) -> bool {
    !is_antigravity_third_party(&w.id)
}

pub(crate) fn is_antigravity_third_party(id: &str) -> bool {
    id.starts_with("antigravity.3p-")
}

#[derive(Debug, PartialEq)]
pub(crate) enum Freshness {
    Fresh { age: f64, suppressed_reset: Option<String> },
    Stale(String),
}

/// Swift `SharedCache.evaluate`, rule for rule (reasons are logged and must read the same).
pub(crate) fn evaluate(record: Option<&DiskRecord>, max_age: f64, now: Instant) -> Freshness {
    if max_age <= 0.0 {
        return Freshness::Stale("force_refresh(maxAge=0)".into());
    }
    let Some(record) = record.filter(|r| r.has_snapshot()) else {
        return Freshness::Stale("missing".into());
    };
    let stored = record.stored_at.unwrap_or(0.0);
    if record.is_empty_antigravity() {
        return Freshness::Stale("empty_antigravity_snapshot".into());
    }
    let age = (now - stored).max(0.0);
    if age >= max_age {
        return Freshness::Stale(format!("expired(age={age:.1}s>=maxAge={max_age:.1}s)"));
    }
    let last_attempt = record.last_attempt_at.unwrap_or(stored);
    let mut suppressed = None;
    for w in record.windows.iter().filter(|w| counts_for_reset_decisions(w)) {
        let Some(reset) = w.resets_at.filter(|r| *r <= now) else { continue };
        if stored < reset && last_attempt < reset {
            return Freshness::Stale(format!("window_reset({})", w.id));
        } else if suppressed.is_none() {
            suppressed = Some(w.id.clone());
        }
    }
    Freshness::Fresh { age, suppressed_reset: suppressed }
}

// MARK: - cross-process lock

pub(crate) struct FileLock {
    provider: Provider,
    fd: i32,
    acquired: Instant,
    base: PathBuf,
    released: bool,
}

impl FileLock {
    pub fn unlock(mut self) {
        self.release(true);
    }

    fn release(&mut self, log_it: bool) {
        if self.released {
            return;
        }
        self.released = true;
        unsafe {
            libc::flock(self.fd, libc::LOCK_UN);
            libc::close(self.fd);
        }
        if log_it {
            let held = ((time::now() - self.acquired) * 1000.0) as i64;
            log::log(&self.base, self.provider, "LOCK_RELEASE", &[("heldMs", held.to_string())]);
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        self.release(false);
    }
}

pub(crate) fn acquire_lock(base: &Path, p: Provider, timeout: f64) -> Option<FileLock> {
    let path = lock_file(base, p);
    let c = CString::new(path.as_os_str().as_bytes()).ok()?;
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_CREAT | libc::O_RDWR | libc::O_CLOEXEC, 0o600) };
    if fd < 0 {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        log::log(base, p, "LOCK_OPEN_ERROR", &[("errno", errno.to_string())]);
        return None;
    }
    unsafe { libc::fchmod(fd, 0o600) };
    let lock = |acquired| FileLock { provider: p, fd, acquired, base: base.to_path_buf(), released: false };
    let start = time::now();
    if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        log::log(base, p, "LOCK_ACQUIRED", &[("mode", "immediate".into()), ("waitMs", "0".into())]);
        return Some(lock(time::now()));
    }
    let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
    if errno != libc::EWOULDBLOCK && errno != libc::EAGAIN {
        unsafe { libc::close(fd) };
        log::log(base, p, "LOCK_ERROR", &[("errno", errno.to_string())]);
        return None;
    }
    log::log(base, p, "LOCK_WAIT", &[("reason", "peer_holding_lock".into())]);
    let deadline = start + timeout.max(1.0);
    while time::now() < deadline {
        std::thread::sleep(Duration::from_millis(150));
        if unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            let now = time::now();
            let waited = ((now - start) * 1000.0) as i64;
            log::log(base, p, "LOCK_ACQUIRED", &[("mode", "after_wait".into()), ("waitMs", waited.to_string())]);
            return Some(lock(now));
        }
    }
    let waited = ((time::now() - start) * 1000.0) as i64;
    unsafe { libc::close(fd) };
    log::log(base, p, "LOCK_TIMEOUT", &[("waitMs", waited.to_string())]);
    None
}

pub(crate) fn post_update(base: &Path, p: Provider, is_default_base: bool) {
    // A test directory never broadcasts: it would reach the real apps running on this Mac.
    if !is_default_base {
        return;
    }
    log::log(base, p, "NOTIFY_POST", &[("object", p.raw().into())]);
    crate::platform::post_did_update(p.raw());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::WindowKind;

    pub(crate) fn temp_base(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("aiusagekit-{tag}-{}-{}", std::process::id(), (time::now() * 1e6) as u64));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Bytes as written by the Swift package on 2026-12-01 (values replaced).
    const SWIFT_WRITTEN: &str = r#"{
  "fetchedAt" : "2026-12-01T04:00:10Z",
  "fetchedBy" : "aiusage:78112",
  "lastAttemptAt" : "2026-12-01T04:00:10Z",
  "plan" : "Max",
  "provider" : "claude",
  "source" : "claude.get-usage",
  "storedAt" : "2026-12-01T04:00:10Z",
  "windows" : [
    {
      "id" : "claude.session",
      "kind" : "session",
      "resetsAt" : "2026-12-01T09:00:00Z",
      "title" : "5-hour",
      "usedPercent" : 0,
      "windowSeconds" : 18000
    },
    {
      "group" : "Fable",
      "id" : "claude.weekly.fable",
      "kind" : "weekly",
      "resetsAt" : "2026-12-02T20:59:59Z",
      "title" : "Fable only",
      "usedPercent" : 18.5,
      "windowSeconds" : 604800
    }
  ]
}"#;

    #[test]
    fn reads_swift_bytes_and_writes_them_back_identically() {
        let v: Value = serde_json::from_str(SWIFT_WRITTEN).unwrap();
        let r = DiskRecord::from_json(&v).unwrap();
        assert_eq!(r.provider, Provider::Claude);
        assert_eq!(r.windows[1].group.as_deref(), Some("Fable"));
        assert_eq!(r.windows[1].used_percent, Some(18.5));
        assert_eq!(r.windows[0].kind, WindowKind::Session);
        assert_eq!(swift_json(&r.to_json()), SWIFT_WRITTEN);
    }

    #[test]
    fn slashes_are_escaped_like_swift_and_epoch_resets_become_none() {
        let v: Value = serde_json::from_str(
            r#"{"provider":"antigravity","windows":[{"id":"antigravity.3p-5h","title":"Claude\/GPT 5-hour","group":"Claude\/GPT","kind":"session","resetsAt":"1970-01-01T00:00:00Z","usedPercent":0}]}"#,
        )
        .unwrap();
        let r = DiskRecord::from_json(&v).unwrap();
        assert_eq!(r.windows[0].resets_at, None);
        assert!(swift_json(&r.to_json()).contains(r#""group" : "Claude\/GPT""#));
    }

    #[test]
    fn a_fractional_date_fails_the_record_as_in_swift() {
        // What Rust must never write: Swift's .iso8601 decoder rejects the fraction.
        let v: Value = serde_json::from_str(r#"{"provider":"grok","windows":[],"storedAt":"bad"}"#).unwrap();
        assert!(DiskRecord::from_json(&v).is_none());
        assert!(!time::format_utc(1.5).contains('.'));
    }

    #[test]
    fn evaluate_matches_swift_rules() {
        let now = 1_000_000.0;
        let mut r = DiskRecord::empty(Provider::Claude);
        assert_eq!(evaluate(Some(&r), 180.0, now), Freshness::Stale("missing".into()));
        r.stored_at = Some(now - 10.0);
        r.fetched_at = Some(now - 10.0);
        r.source = Some("claude.get-usage".into());
        r.windows = vec![UsageWindow {
            id: "claude.session".into(),
            title: "5-hour".into(),
            group: None,
            kind: WindowKind::Session,
            used_percent: Some(1.0),
            resets_at: Some(now - 5.0),
            window_seconds: Some(18000.0),
        }];
        assert_eq!(evaluate(Some(&r), 0.0, now), Freshness::Stale("force_refresh(maxAge=0)".into()));
        assert_eq!(evaluate(Some(&r), 180.0, now), Freshness::Stale("window_reset(claude.session)".into()));
        r.last_attempt_at = Some(now - 1.0);
        assert_eq!(
            evaluate(Some(&r), 180.0, now),
            Freshness::Fresh { age: 10.0, suppressed_reset: Some("claude.session".into()) }
        );
        assert_eq!(evaluate(Some(&r), 5.0, now), Freshness::Stale("expired(age=10.0s>=maxAge=5.0s)".into()));
    }

    #[test]
    fn write_read_and_failure_keep_the_snapshot() {
        let base = temp_base("cache");
        let usage = crate::ProviderUsage {
            provider: Provider::Grok,
            plan: Some("SuperGrok".into()),
            windows: vec![],
            fetched_at: 1_796_000_000.25,
            source: "grok.cli".into(),
            account_tag: None,
        };
        write_success(&base, &usage, 1_796_000_001.9);
        let r = read_record(&base, Provider::Grok).unwrap();
        assert_eq!(r.stored_at, Some(1_796_000_001.0));
        write_failure(&base, Provider::Grok, "timeout", 1_796_000_010.0, 20.0);
        let r = read_record(&base, Provider::Grok).unwrap();
        assert_eq!(r.plan.as_deref(), Some("SuperGrok"));
        assert_eq!(r.retry_after, Some(1_796_000_030.0));
        assert_eq!(r.last_error_kind.as_deref(), Some("timeout"));
        assert!(read_record(&base, Provider::Claude).is_none());
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn lock_is_exclusive_across_descriptors() {
        let base = temp_base("lock");
        let first = acquire_lock(&base, Provider::Claude, 1.0).unwrap();
        let t = time::now();
        assert!(acquire_lock(&base, Provider::Claude, 1.0).is_none());
        assert!(time::now() - t >= 0.9);
        assert!(acquire_lock(&base, Provider::Grok, 1.0).is_some());
        first.unlock();
        assert!(acquire_lock(&base, Provider::Claude, 1.0).is_some());
        let _ = std::fs::remove_dir_all(base);
    }
}
