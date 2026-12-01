//! The shared log, `~/Library/Caches/AIUsageKit/logs/usage.log`, in the Swift `UsageLogger` format:
//! `2026-12-01T12:00:10.955+08:00 [aiusage:78112] [claude] CLI_SUCCESS source=claude.get-usage ...`
//!
//! Same rules: one `open(O_APPEND)` + one `write` per line + `close`, so a rotation by another
//! process never leaves this one writing into `usage.log.1`; rotate at 5 MB under `rotate.lock`.
//! Nothing personal goes in: no e-mail, no token, no path, no raw error text.

use crate::model::{Provider, UsageWindow};
use crate::time;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const MAX_LOG_BYTES: i64 = 5 * 1024 * 1024;

/// `aiusage:78112`: the program's name and pid, as Swift's `processName:pid`.
pub(crate) fn process_tag() -> String {
    let name = std::env::args_os()
        .next()
        .and_then(|a| Path::new(&a).file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "rust".into());
    format!("{name}:{}", std::process::id())
}

pub(crate) fn ensure_directory(dir: &Path) {
    if dir.is_dir() {
        return;
    }
    let _ = std::fs::create_dir_all(dir);
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
}

fn cpath(p: &Path) -> Option<CString> {
    CString::new(p.as_os_str().as_bytes()).ok()
}

pub(crate) fn log(base: &Path, provider: Provider, event: &str, fields: &[(&str, String)]) {
    let dir = base.join("logs");
    ensure_directory(&dir);
    let file = dir.join("usage.log");
    rotate_if_needed(&dir, &file);
    let mut line = format!("{} [{}] [{}] {event}", time::format_local_millis(time::now()), process_tag(), provider.raw());
    for (k, v) in fields {
        line.push(' ');
        line.push_str(k);
        line.push('=');
        line.push_str(v);
    }
    line.push('\n');
    let Some(c) = cpath(&file) else { return };
    unsafe {
        let fd = libc::open(c.as_ptr(), libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND | libc::O_CLOEXEC, 0o600);
        if fd < 0 {
            return;
        }
        libc::fchmod(fd, 0o600);
        libc::write(fd, line.as_ptr().cast(), line.len());
        libc::close(fd);
    }
}

fn file_size(p: &Path) -> Option<i64> {
    std::fs::metadata(p).ok().map(|m| m.len() as i64)
}

fn rotate_if_needed(dir: &Path, file: &Path) {
    if file_size(file).is_none_or(|s| s < MAX_LOG_BYTES) {
        return;
    }
    let Some(lock) = cpath(&dir.join("rotate.lock")) else { return };
    unsafe {
        let fd = libc::open(lock.as_ptr(), libc::O_CREAT | libc::O_RDWR | libc::O_CLOEXEC, 0o600);
        if fd < 0 {
            return;
        }
        libc::fchmod(fd, 0o600);
        if libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) == 0 {
            // Someone may have rotated between the size check and the lock.
            if file_size(file).is_some_and(|s| s >= MAX_LOG_BYTES) {
                let _ = std::fs::rename(file, dir.join("usage.log.1"));
            }
            libc::flock(fd, libc::LOCK_UN);
        }
        libc::close(fd);
    }
}

/// `[claude.session=14%,claude.weekly=32%]`, as Swift's `windowsSummary`.
pub(crate) fn windows_summary(windows: &[UsageWindow]) -> String {
    let items: Vec<String> = windows
        .iter()
        .map(|w| match w.used_percent {
            Some(p) => format!("{}={}%", w.id, p.round() as i64),
            None => format!("{}=nil", w.id),
        })
        .collect();
    format!("[{}]", items.join(","))
}

pub fn default_log_file() -> PathBuf {
    crate::platform::default_base_directory().join("logs/usage.log")
}
