//! `aiusage`, the Rust build. Same arguments and the same output as the Swift `aiusage`, so a
//! caller (the Attaché TUI parses `--json`) can use either:
//!
//!   aiusage                      # all three (reuse a snapshot up to 180 s old), as a table
//!   aiusage --fresh              # force a run (still shared with other programs asking now)
//!   aiusage --max-age 60         # reuse a snapshot up to this many seconds old
//!   aiusage claude grok          # only these
//!   aiusage --json antigravity   # JSON, with elapsedPercent
//!   aiusage --timeout 10         # per-run timeout in seconds (default 60)

use aiusagekit::{fetch_all, time, Provider, DEFAULT_CACHE_MAX_AGE, DEFAULT_TIMEOUT};
use serde_json::{Map, Value};
use std::time::Duration;

fn take_flag(args: &mut Vec<String>, flag: &str) -> bool {
    let had = args.iter().any(|a| a == flag);
    args.retain(|a| a != flag);
    had
}

fn take_number(args: &mut Vec<String>, flag: &str) -> Option<f64> {
    let i = args.iter().position(|a| a == flag)?;
    let v = args.get(i + 1)?.parse::<f64>().ok().filter(|x| x.is_finite() && *x >= 0.0)?;
    args.drain(i..=i + 1);
    Some(v)
}

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let json = take_flag(&mut args, "--json");
    let fresh = take_flag(&mut args, "--fresh");
    let mut max_age = if fresh { Duration::ZERO } else { DEFAULT_CACHE_MAX_AGE };
    if let Some(m) = take_number(&mut args, "--max-age") {
        max_age = Duration::from_secs_f64(m);
    }
    let timeout = take_number(&mut args, "--timeout").map(Duration::from_secs_f64).unwrap_or(DEFAULT_TIMEOUT);
    let mut providers = vec![];
    for a in &args {
        match Provider::from_raw(a) {
            Some(p) => providers.push(p),
            None => {
                let all: Vec<&str> = Provider::ALL.iter().map(|p| p.raw()).collect();
                eprintln!("unknown provider: {a}. choose from: {}", all.join(", "));
                std::process::exit(2);
            }
        }
    }
    if providers.is_empty() {
        providers = Provider::ALL.to_vec();
    }

    let results = fetch_all(&providers, max_age, timeout);
    let now = time::now();

    if json {
        let out: Vec<Value> = results
            .iter()
            .map(|(p, r)| {
                let mut m = Map::new();
                m.insert("provider".into(), p.raw().into());
                match r {
                    Ok(u) => {
                        if let Some(plan) = &u.plan {
                            m.insert("plan".into(), plan.clone().into());
                        }
                        m.insert("source".into(), u.source.clone().into());
                        m.insert("fetchedAt".into(), time::format_utc(u.fetched_at).into());
                        let windows = u
                            .windows
                            .iter()
                            .map(|w| {
                                let mut v = aiusagekit_window_json(w);
                                if let (Some(e), Value::Object(o)) = (w.elapsed_percent(now), &mut v) {
                                    o.insert("elapsedPercent".into(), Value::from(e));
                                }
                                v
                            })
                            .collect();
                        m.insert("windows".into(), Value::Array(windows));
                    }
                    Err(e) => {
                        m.insert("windows".into(), Value::Array(vec![]));
                        m.insert("error".into(), e.message.clone().into());
                    }
                }
                Value::Object(m)
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&Value::Array(out)).unwrap_or_default());
        return;
    }

    let pct = |v: Option<f64>| v.map_or("  -  ".to_string(), |x| format!("{:4.0}%", x));
    for (p, r) in &results {
        match r {
            Ok(u) => {
                println!("{}  [{}]  via {}", p.display_name(), u.plan.as_deref().unwrap_or("?"), u.source);
                for w in &u.windows {
                    let title: String = format!("{:<22}", w.title).chars().take(22).collect();
                    let reset = w.resets_at.map_or("-".to_string(), local_short);
                    println!("  {title} 已用 {}   时间已过 {}   重置 {reset}   id={}", pct(w.used_percent), pct(w.elapsed_percent(now)), w.id);
                }
            }
            Err(e) => println!("{}  失败：{}", p.display_name(), e.message),
        }
    }
}

/// The window as the cache file holds it (the same keys the Swift `--json` prints).
fn aiusagekit_window_json(w: &aiusagekit::UsageWindow) -> Value {
    let mut m = Map::new();
    if let Some(g) = &w.group {
        m.insert("group".into(), g.clone().into());
    }
    m.insert("id".into(), w.id.clone().into());
    m.insert(
        "kind".into(),
        match w.kind {
            aiusagekit::WindowKind::Session => "session",
            aiusagekit::WindowKind::Weekly => "weekly",
            aiusagekit::WindowKind::Other => "other",
        }
        .into(),
    );
    if let Some(r) = w.resets_at {
        m.insert("resetsAt".into(), time::format_utc(r).into());
    }
    m.insert("title".into(), w.title.clone().into());
    if let Some(u) = w.used_percent {
        m.insert("usedPercent".into(), Value::from(u));
    }
    if let Some(s) = w.window_seconds {
        m.insert("windowSeconds".into(), Value::from(s));
    }
    Value::Object(m)
}

/// `MM-dd HH:mm` in local time, as the Swift table prints it.
fn local_short(t: f64) -> String {
    let s = time::format_local_millis(t);
    // 2026-12-01T12:00:10.955+08:00 → 12-01 12:00
    format!("{} {}", &s[5..10], &s[11..16])
}
