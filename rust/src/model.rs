//! The public types. Field names, ids and meanings are those of the Swift `Models.swift`.

use crate::time::{self, Instant};
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Provider {
    Claude,
    Antigravity,
    Grok,
}

impl Provider {
    pub const ALL: [Provider; 3] = [Provider::Claude, Provider::Antigravity, Provider::Grok];

    /// `claude` / `antigravity` / `grok`: file names, log tags and the notification object.
    pub fn raw(self) -> &'static str {
        match self {
            Provider::Claude => "claude",
            Provider::Antigravity => "antigravity",
            Provider::Grok => "grok",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Provider::Claude => "Claude",
            Provider::Antigravity => "Antigravity",
            Provider::Grok => "Grok",
        }
    }

    pub fn from_raw(s: &str) -> Option<Provider> {
        Provider::ALL.into_iter().find(|p| p.raw() == s)
    }

    pub(crate) fn index(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowKind {
    Session,
    Weekly,
    Other,
}

impl WindowKind {
    fn raw(self) -> &'static str {
        match self {
            WindowKind::Session => "session",
            WindowKind::Weekly => "weekly",
            WindowKind::Other => "other",
        }
    }
    fn from_raw(s: &str) -> Option<Self> {
        match s {
            "session" => Some(Self::Session),
            "weekly" => Some(Self::Weekly),
            "other" => Some(Self::Other),
            _ => None,
        }
    }
}

/// One quota window, e.g. "Claude 5-hour", "Gemini weekly", "Fable only".
#[derive(Clone, Debug, PartialEq)]
pub struct UsageWindow {
    /// `claude.session`, `claude.weekly`, `claude.weekly.fable`, `antigravity.gemini-5h`, `grok.weekly`, ...
    pub id: String,
    pub title: String,
    pub group: Option<String>,
    pub kind: WindowKind,
    /// 0–100. `None` when the provider gave no number (show neither 0 nor 100).
    pub used_percent: Option<f64>,
    pub resets_at: Option<Instant>,
    pub window_seconds: Option<f64>,
}

/// Reset times before 2000-01-01 mean "no reset time", not "reset long ago": Antigravity reports
/// 1970-01-01 for a group the account has never used. Same rule as Swift `plausibleResetDate`.
pub fn plausible_reset(t: Option<Instant>) -> Option<Instant> {
    t.filter(|t| *t >= 946_684_800.0)
}

impl UsageWindow {
    /// Percentage of the window already elapsed, 0–100.
    pub fn elapsed_percent(&self, now: Instant) -> Option<f64> {
        let (reset, len) = (self.resets_at?, self.window_seconds?);
        if len <= 0.0 {
            return None;
        }
        Some(((now - (reset - len)) / len * 100.0).clamp(0.0, 100.0))
    }

    pub fn is_past_reset(&self, now: Instant) -> bool {
        self.resets_at.is_some_and(|r| now >= r)
    }

    pub(crate) fn to_json(&self) -> Value {
        let mut m = Map::new();
        if let Some(g) = &self.group {
            m.insert("group".into(), Value::from(g.clone()));
        }
        m.insert("id".into(), Value::from(self.id.clone()));
        m.insert("kind".into(), Value::from(self.kind.raw()));
        if let Some(r) = self.resets_at {
            m.insert("resetsAt".into(), Value::from(time::format_utc(r)));
        }
        m.insert("title".into(), Value::from(self.title.clone()));
        if let Some(u) = self.used_percent {
            m.insert("usedPercent".into(), number(u));
        }
        if let Some(s) = self.window_seconds {
            m.insert("windowSeconds".into(), number(s));
        }
        Value::Object(m)
    }

    /// Decoding goes through `plausible_reset` too, like Swift's `init(from:)`: old files may hold 1970.
    pub(crate) fn from_json(v: &Value) -> Option<Self> {
        Some(UsageWindow {
            id: v.get("id")?.as_str()?.to_string(),
            title: v.get("title")?.as_str()?.to_string(),
            group: v.get("group").and_then(Value::as_str).map(str::to_string),
            kind: WindowKind::from_raw(v.get("kind")?.as_str()?)?,
            used_percent: v.get("usedPercent").and_then(Value::as_f64),
            resets_at: plausible_reset(v.get("resetsAt").and_then(Value::as_str).and_then(time::parse_iso8601)),
            window_seconds: v.get("windowSeconds").and_then(Value::as_f64),
        })
    }
}

/// Whole numbers are written without `.0`, as Swift's `JSONEncoder` writes them.
pub(crate) fn number(x: f64) -> Value {
    if x.fract() == 0.0 && x.abs() < 9.0e15 {
        Value::from(x as i64)
    } else {
        Value::from(x)
    }
}

/// One provider's reading.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderUsage {
    pub provider: Provider,
    /// `Max`, `SuperGrok`, `Google AI Pro`...
    pub plan: Option<String>,
    pub windows: Vec<UsageWindow>,
    /// When the provider produced these numbers (not when this program asked).
    pub fetched_at: Instant,
    /// Which path produced it: `claude.get-usage`, `claude.cache`, `grok.cli`, `antigravity.cli`
    /// (`antigravity.statusline-file` in snapshots written before 2026-12-08).
    pub source: String,
    /// Antigravity only: which agy account the reading belongs to, as a digest of the e-mail
    /// (`antigravity::account_tag`), never the e-mail. Stored in the cache as `accountTag`.
    pub account_tag: Option<String>,
}

impl ProviderUsage {
    pub fn window(&self, id: &str) -> Option<&UsageWindow> {
        self.windows.iter().find(|w| w.id == id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The provider or its CLI said no (signed out, refused, malformed answer).
    Failed,
    /// Timed out; the child process group was stopped.
    Timeout,
    /// The previous fetch for this provider in this process is still running.
    Busy,
}

impl ErrorKind {
    pub(crate) fn raw(self) -> &'static str {
        match self {
            ErrorKind::Failed => "failed",
            ErrorKind::Timeout => "timeout",
            ErrorKind::Busy => "busy",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Error {
    pub provider: Provider,
    pub message: String,
    pub kind: ErrorKind,
}

impl Error {
    pub(crate) fn failed(provider: Provider, message: impl Into<String>) -> Self {
        Error { provider, message: message.into(), kind: ErrorKind::Failed }
    }
    pub(crate) fn timeout(provider: Provider, message: impl Into<String>) -> Self {
        Error { provider, message: message.into(), kind: ErrorKind::Timeout }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.provider.display_name(), self.message)
    }
}

impl std::error::Error for Error {}
