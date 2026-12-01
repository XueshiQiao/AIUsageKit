//! Real subscription usage of Claude, Antigravity and Grok, read through each provider's own CLI.
//!
//! The Rust twin of the Swift package in this repository, and interchangeable with it on the same
//! Mac: the same cache files (`~/Library/Caches/AIUsageKit/v1/<provider>.json`), the same
//! per-provider `flock` single-flight with the double-check after the lock and the rule of never
//! starting a second CLI when the lock wait times out, the same `me.xueshi.AIUsageKit.didUpdate`
//! notification after every write, and the same log. A Swift app and a Rust program asking at
//! the same moment cost one CLI run between them.
//!
//! How each provider is read, and why, is `docs/investigation-provider-probes.md`.
//! macOS only for now; what a Linux port would change is confined to `platform.rs`.

mod antigravity;
mod cache;
mod child;
mod claude;
mod grok;
mod log;
mod model;
mod platform;
pub mod time;

pub use model::{plausible_reset, Error, ErrorKind, Provider, ProviderUsage, UsageWindow, WindowKind};
pub use platform::DID_UPDATE;

use cache::Freshness;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

/// Reuse a snapshot any process wrote within this long (Swift `AIUsage.defaultCacheMaxAge`).
pub const DEFAULT_CACHE_MAX_AGE: Duration = Duration::from_secs(180);
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// `~/Library/Caches/AIUsageKit/v1/<provider>.json`.
pub fn cache_file(p: Provider) -> PathBuf {
    cache::cache_file(&platform::default_base_directory(), p)
}

/// `~/Library/Caches/AIUsageKit/logs/usage.log`.
pub fn log_file() -> PathBuf {
    log::default_log_file()
}

/// The last snapshot any process wrote, without a lock and without starting anything.
pub fn cached(p: Provider) -> Option<ProviderUsage> {
    let r = cache::read_record(&platform::default_base_directory(), p)?;
    if r.is_empty_antigravity() {
        return None;
    }
    r.to_usage()
}

/// One provider: a fresh-enough snapshot from any process, or one CLI run shared with every
/// other program asking at the same time. `max_age` zero forces a run (still single-flight).
pub fn fetch(p: Provider, max_age: Duration, timeout: Duration) -> Result<ProviderUsage, Error> {
    let ctx = Context::default_for_machine();
    let live = |c: &Context| live_with_retry(c, p, timeout);
    fetch_coordinated(&ctx, p, max_age.as_secs_f64(), timeout.as_secs_f64(), &live)
}

/// Several providers side by side; one failing does not affect the others.
pub fn fetch_all(providers: &[Provider], max_age: Duration, timeout: Duration) -> Vec<(Provider, Result<ProviderUsage, Error>)> {
    let handles: Vec<_> = providers.iter().map(|&p| (p, std::thread::spawn(move || fetch(p, max_age, timeout)))).collect();
    handles
        .into_iter()
        .map(|(p, h)| (p, h.join().unwrap_or_else(|_| Err(Error::failed(p, "fetch thread panicked")))))
        .collect()
}

pub(crate) struct Context {
    base: PathBuf,
    /// Only the real folder broadcasts; a test folder must not reach the apps on this Mac.
    is_default: bool,
    statusline: Option<PathBuf>,
    activity: Vec<PathBuf>,
    /// agy's own logs, where its current account is read from; `None` disables the account check.
    agy_logs: Option<PathBuf>,
}

impl Context {
    fn default_for_machine() -> Self {
        Context {
            base: platform::default_base_directory(),
            is_default: true,
            statusline: Some(antigravity::default_statusline()),
            activity: antigravity::default_activity_files(),
            agy_logs: Some(antigravity::default_agy_logs()),
        }
    }

    fn probe_dir(&self, name: &str) -> PathBuf {
        let d = self.base.join(name);
        log::ensure_directory(&d);
        d
    }

    fn log(&self, p: Provider, event: &str, fields: &[(&str, String)]) {
        log::log(&self.base, p, event, fields);
    }
}

/// One in-process gate per provider, so this process opens each lock file once at a time;
/// a second caller waits here and then takes the double-check below.
static IN_PROCESS: [Mutex<()>; 3] = [Mutex::new(()), Mutex::new(()), Mutex::new(())];

fn effective_live_timeout(p: Provider, timeout: f64) -> f64 {
    match p {
        Provider::Antigravity => timeout.min(20.0),
        _ => timeout,
    }
}

fn live_once(ctx: &Context, p: Provider, timeout: Duration) -> Result<ProviderUsage, Error> {
    let env = child::environment();
    let t = Duration::from_secs_f64(effective_live_timeout(p, timeout.as_secs_f64()));
    match p {
        Provider::Claude => {
            let plan = cache::read_record(&ctx.base, p).and_then(|r| r.plan);
            claude::fetch(&env, plan, &ctx.probe_dir("claude-probe"), t)
        }
        Provider::Grok => grok::fetch(&env, &ctx.probe_dir("grok-probe"), t),
        Provider::Antigravity => antigravity::fetch(&env, &ctx.probe_dir("agy-probe"), t),
    }
}

/// Grok alone gets one retry after a second (its billing call is quick and occasionally slow
/// under load); Claude and Antigravity are not restarted on failure.
fn live_with_retry(ctx: &Context, p: Provider, timeout: Duration) -> Result<ProviderUsage, Error> {
    match live_once(ctx, p, timeout) {
        Err(e) if p == Provider::Grok && e.kind == ErrorKind::Failed => {
            ctx.log(p, "CLI_RETRY", &[("delaySec", "1".into())]);
            std::thread::sleep(Duration::from_secs(1));
            live_once(ctx, p, timeout)
        }
        other => other,
    }
}

/// An Antigravity reading with no quota in it never overwrites a good snapshot.
fn validate(ctx: &Context, u: &ProviderUsage, preserved: usize) -> Result<(), Error> {
    if u.provider == Provider::Antigravity && (u.source == "antigravity.offline" || u.windows.is_empty()) {
        let reason = if u.source == "antigravity.offline" { "offline_strategy" } else { "empty_windows" };
        ctx.log(
            u.provider,
            "OFFLINE_GUARD_REJECTED",
            &[
                ("strategyID", u.source.clone()),
                ("reason", reason.into()),
                ("windowsCount", u.windows.len().to_string()),
                ("preservedCachedWindows", preserved.to_string()),
            ],
        );
        return Err(Error::failed(u.provider, "no quota windows returned"));
    }
    Ok(())
}

/// Swift `AIUsage.fetchCoordinated`, step for step and log event for log event.
pub(crate) fn fetch_coordinated(
    ctx: &Context,
    p: Provider,
    max_age: f64,
    timeout: f64,
    live: &dyn Fn(&Context) -> Result<ProviderUsage, Error>,
) -> Result<ProviderUsage, Error> {
    let summary = |u: &ProviderUsage| log::windows_summary(&u.windows);
    let request_start = time::now();
    ctx.log(p, "FETCH_START", &[("maxAge", format!("{max_age:.0}s")), ("timeout", format!("{timeout:.0}s"))]);

    // Step 1: lock-free fast path.
    let initial = cache::read_record(&ctx.base, p);
    match cache::evaluate(initial.as_ref(), max_age, request_start) {
        Freshness::Fresh { age, suppressed_reset } => {
            if let Some(u) = initial.as_ref().and_then(|r| r.to_usage()) {
                let mut f = vec![
                    ("mode", "fast_path".to_string()),
                    ("age", format!("{age:.1}s")),
                    ("fetchedBy", initial.as_ref().and_then(|r| r.fetched_by.clone()).unwrap_or_else(|| "unknown".into())),
                    ("windows", summary(&u)),
                ];
                if let Some(id) = suppressed_reset {
                    f.push(("note", format!("window_reset_suppressed:{id}")));
                }
                ctx.log(p, "CACHE_HIT", &f);
                return Ok(u);
            }
        }
        Freshness::Stale(reason) => ctx.log(p, "CACHE_MISS", &[("reason", reason)]),
    }

    // Step 2: one caller per provider in this process, then the cross-process lock.
    let _gate = IN_PROCESS[p.index()].lock().unwrap_or_else(|e| e.into_inner());
    let Some(lock) = cache::acquire_lock(&ctx.base, p, timeout) else {
        // Never start a second CLI because the holder is slow: that is how a stuck CLI becomes many.
        if let Some(u) = cache::read_record(&ctx.base, p).filter(|r| !r.is_empty_antigravity()).and_then(|r| r.to_usage()) {
            ctx.log(p, "CACHE_FALLBACK_ON_LOCK_TIMEOUT", &[("windows", summary(&u))]);
            return Ok(u);
        }
        return Err(Error::timeout(p, "lock acquisition timed out"));
    };

    // Step 3: double-check after the lock, then the gates.
    let after_lock = time::now();
    let record = cache::read_record(&ctx.base, p);
    if let Some(r) = &record {
        // 3a. Someone wrote while we waited (or just before we asked): use it even on a forced refresh.
        if !r.is_empty_antigravity() && r.stored_at.is_some_and(|s| s >= request_start - 1.0) {
            if let Some(u) = r.to_usage() {
                let age = (after_lock - r.stored_at.unwrap_or(after_lock)).max(0.0);
                ctx.log(
                    p,
                    "CACHE_HIT_AFTER_WAIT",
                    &[
                        ("reason", "peer_just_updated".into()),
                        ("age", format!("{age:.2}s")),
                        ("fetchedBy", r.fetched_by.clone().unwrap_or_else(|| "unknown".into())),
                        ("windows", summary(&u)),
                    ],
                );
                lock.unlock();
                return Ok(u);
            }
        }
        // 3b. Ordinary freshness, re-evaluated.
        if let Freshness::Fresh { age, suppressed_reset } = cache::evaluate(Some(r), max_age, after_lock) {
            if let Some(u) = r.to_usage() {
                let mut f = vec![
                    ("reason", "fresh_on_recheck".to_string()),
                    ("age", format!("{age:.1}s")),
                    ("fetchedBy", r.fetched_by.clone().unwrap_or_else(|| "unknown".into())),
                    ("windows", summary(&u)),
                ];
                if let Some(id) = suppressed_reset {
                    f.push(("note", format!("window_reset_suppressed:{id}")));
                }
                ctx.log(p, "CACHE_HIT_AFTER_WAIT", &f);
                lock.unlock();
                return Ok(u);
            }
        }
    }

    // 3c. Antigravity gate 1: the status line file.
    let mut statusline_miss = "not_checked".to_string();
    // agy's current account: both gates accept only its data.
    let current_account = if p == Provider::Antigravity {
        ctx.agy_logs.as_deref().and_then(|d| antigravity::current_account(d, after_lock))
    } else {
        None
    };
    if p == Provider::Antigravity {
        match &ctx.statusline {
            Some(file) => {
                let t0 = time::now();
                let cached_tag = record.as_ref().and_then(|r| r.account_tag.as_deref());
                match antigravity::evaluate_statusline(
                    max_age,
                    record.as_ref().and_then(|r| r.stored_at),
                    cached_tag,
                    current_account.as_deref(),
                    file,
                    after_lock,
                ) {
                    antigravity::StatusLine::Hit { usage, trigger, file_age } => {
                        cache::write_success(&ctx.base, &usage, after_lock);
                        ctx.log(
                            p,
                            "STATUSLINE_HIT",
                            &[
                                ("trigger", trigger.into()),
                                ("fileAge", format!("{file_age:.1}s")),
                                ("plan", usage.plan.as_ref().map_or("none".into(), |x| format!("\"{x}\""))),
                                ("elapsedMs", (((time::now() - t0) * 1000.0) as i64).to_string()),
                                ("windows", summary(&usage)),
                            ],
                        );
                        ctx.log(p, "CACHE_WRITE", &[("file", format!("{}.json", p.raw()))]);
                        lock.unlock();
                        cache::post_update(&ctx.base, p, ctx.is_default);
                        return Ok(usage);
                    }
                    antigravity::StatusLine::Miss(reason) => statusline_miss = reason,
                }
            }
            None => statusline_miss = "disabled".into(),
        }
    }

    // 3d. A peer just failed: do not hammer the CLI again before `retryAfter` (unless forced).
    if max_age > 0.0 {
        if let Some((retry, kind)) = record.as_ref().and_then(|r| Some((r.retry_after?, r.last_error_kind.clone()))) {
            if after_lock < retry {
                let remaining = retry - after_lock;
                ctx.log(
                    p,
                    "BACKOFF_SKIP",
                    &[("remaining", format!("{remaining:.1}s")), ("lastErrorKind", kind.unwrap_or_else(|| "failed".into()))],
                );
                lock.unlock();
                return Err(Error::failed(p, format!("backed off after recent failure (retry in {}s)", remaining.ceil() as i64)));
            }
        }
    }

    // 3e. Antigravity gate 2: idle reuse (does not touch storedAt, so the one-hour ceiling advances).
    if p == Provider::Antigravity {
        let t0 = time::now();
        match antigravity::evaluate_idle(record.as_ref(), max_age, &ctx.activity, current_account.as_deref(), after_lock) {
            antigravity::Idle::Reuse { usage, cache_age, delta, file, next_reset_in } => {
                ctx.log(
                    p,
                    "IDLE_REUSE",
                    &[
                        ("action", "skip_agy".into()),
                        ("cacheAge", format!("{cache_age:.1}s")),
                        ("summaryDbMtimeDelta", delta.map_or("no_files".into(), |d| format!("{d:+.1}s"))),
                        ("summaryFile", file.unwrap_or_else(|| "none".into())),
                        ("nextResetIn", next_reset_in.map_or("none".into(), |r| format!("{r:.0}s"))),
                        ("elapsedMs", (((time::now() - t0) * 1000.0) as i64).to_string()),
                        ("windows", summary(&usage)),
                    ],
                );
                lock.unlock();
                return Ok(usage);
            }
            antigravity::Idle::Bypass(reason) => {
                let stripped = child::stripped_ssh_variable_names();
                ctx.log(
                    p,
                    "LIVE_SPAWN_REASON",
                    &[
                        ("reason", reason),
                        ("statusline", statusline_miss),
                        ("sshVarsStripped", if stripped.is_empty() { "none".into() } else { stripped.join(",") }),
                        ("timeoutCap", format!("{}s", effective_live_timeout(p, timeout) as i64)),
                    ],
                );
            }
        }
    }

    // Step 4: the one CLI run.
    let cli_start = time::now();
    let result = live(ctx).and_then(|u| validate(ctx, &u, record.as_ref().map_or(0, |r| r.windows.len())).map(|_| u));
    let completed = time::now();
    let ms = (((completed - cli_start) * 1000.0) as i64).to_string();

    // Step 5: write (storedAt after the child is gone) → unlock → notify.
    match result {
        Ok(u) => {
            cache::write_success(&ctx.base, &u, completed);
            ctx.log(p, "CLI_SUCCESS", &[("source", u.source.clone()), ("elapsedMs", ms.clone()), ("durationMs", ms), ("windows", summary(&u))]);
            ctx.log(p, "CACHE_WRITE", &[("file", format!("{}.json", p.raw()))]);
            lock.unlock();
            cache::post_update(&ctx.base, p, ctx.is_default);
            Ok(u)
        }
        Err(e) => {
            let backoff = cache::failure_backoff(p);
            cache::write_failure(&ctx.base, p, e.kind.raw(), completed, backoff);
            // Never the error text in the log: it can carry paths or account hints.
            ctx.log(
                p,
                "CLI_FAILURE",
                &[("kind", e.kind.raw().into()), ("elapsedMs", ms.clone()), ("durationMs", ms), ("backoffSec", (backoff as i64).to_string())],
            );
            lock.unlock();
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn ctx(tag: &str) -> Context {
        let base = std::env::temp_dir().join(format!("aiusagekit-coord-{tag}-{}-{}", std::process::id(), (time::now() * 1e6) as u64));
        std::fs::create_dir_all(&base).unwrap();
        Context { base, is_default: false, statusline: None, activity: vec![], agy_logs: None }
    }

    fn grok_usage() -> ProviderUsage {
        ProviderUsage {
            provider: Provider::Grok,
            plan: Some("SuperGrok".into()),
            windows: vec![UsageWindow {
                id: "grok.weekly".into(),
                title: "Weekly".into(),
                group: None,
                kind: WindowKind::Weekly,
                used_percent: Some(3.0),
                resets_at: Some(time::now() + 86400.0),
                window_seconds: Some(604_800.0),
            }],
            fetched_at: time::now(),
            source: "grok.cli".into(),
            account_tag: None,
        }
    }

    #[test]
    fn concurrent_callers_cost_one_cli_run() {
        let c = Arc::new(ctx("single"));
        let runs = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let (c, runs) = (c.clone(), runs.clone());
                std::thread::spawn(move || {
                    let live = |_: &Context| {
                        runs.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(300));
                        Ok(grok_usage())
                    };
                    fetch_coordinated(&c, Provider::Grok, 0.0, 10.0, &live).unwrap()
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1, "forced refreshes at the same moment share one run");
        let _ = std::fs::remove_dir_all(&c.base);
    }

    #[test]
    fn failure_keeps_snapshot_and_backs_off() {
        let c = ctx("backoff");
        let ok = |_: &Context| Ok(grok_usage());
        fetch_coordinated(&c, Provider::Grok, 0.0, 5.0, &ok).unwrap();
        // Rule 3a would hand a write from the last second straight back, forced or not; storedAt
        // is whole seconds on disk, so step past it.
        std::thread::sleep(Duration::from_millis(2100));
        let fail = |_: &Context| Err(Error::failed(Provider::Grok, "nope"));
        assert!(fetch_coordinated(&c, Provider::Grok, 0.0, 5.0, &fail).is_err());
        let r = cache::read_record(&c.base, Provider::Grok).unwrap();
        assert_eq!(r.windows.len(), 1, "old snapshot kept");
        assert_eq!(r.last_error_kind.as_deref(), Some("failed"));
        // Not forced and inside retryAfter (and the snapshot is past maxAge): refused without a run.
        let runs = AtomicUsize::new(0);
        let counting = |_: &Context| {
            runs.fetch_add(1, Ordering::SeqCst);
            Ok(grok_usage())
        };
        let e = fetch_coordinated(&c, Provider::Grok, 0.001, 5.0, &counting).unwrap_err();
        assert!(e.message.starts_with("backed off"));
        assert_eq!(runs.load(Ordering::SeqCst), 0);
        let _ = std::fs::remove_dir_all(&c.base);
    }

    #[test]
    fn empty_antigravity_reading_never_overwrites() {
        let c = ctx("guard");
        let empty = |_: &Context| {
            Ok(ProviderUsage { provider: Provider::Antigravity, plan: None, windows: vec![], fetched_at: time::now(), source: "antigravity.cli".into(), account_tag: None })
        };
        assert!(fetch_coordinated(&c, Provider::Antigravity, 0.0, 5.0, &empty).is_err());
        assert!(cached_in(&c, Provider::Antigravity).is_none());
        let _ = std::fs::remove_dir_all(&c.base);
    }

    fn cached_in(c: &Context, p: Provider) -> Option<ProviderUsage> {
        cache::read_record(&c.base, p).filter(|r| !r.is_empty_antigravity()).and_then(|r| r.to_usage())
    }
}

/// Real runs against this Mac's CLIs: `cargo test -- --ignored --nocapture live_`. Not part of
/// the normal test run, since each starts a provider's CLI and asks its servers.
#[cfg(test)]
mod live {
    use super::*;

    fn probe(p: Provider) {
        let base = platform::default_base_directory();
        let ctx = Context { base, is_default: false, statusline: None, activity: vec![], agy_logs: None };
        let t0 = time::now();
        let r = live_once(&ctx, p, Duration::from_secs(60));
        println!("{} in {:.2}s: {:#?}", p.raw(), time::now() - t0, r.as_ref().map(|u| (&u.plan, &u.source, &u.windows)));
        assert!(r.is_ok(), "{r:?}");
    }

    #[test]
    #[ignore]
    fn live_claude() {
        probe(Provider::Claude);
    }

    #[test]
    #[ignore]
    fn live_grok() {
        probe(Provider::Grok);
    }

    #[test]
    #[ignore]
    fn live_antigravity() {
        probe(Provider::Antigravity);
    }
}
