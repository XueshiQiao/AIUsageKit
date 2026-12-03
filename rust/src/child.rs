//! Starting the providers' own CLIs.
//!
//! - Every program is started by its full path, found once in `PATH` here: a bare name makes
//!   `posix_spawnp` try every `PATH` folder, and on macOS each miss is still a process.
//! - Each child gets its own process group, so a timeout stops the CLI *and* what it started
//!   (agy's language server). SIGTERM first, SIGKILL two seconds later: killing `claude`
//!   mid-way could interrupt a login refresh it is doing for the user.
//! - stdin is written once (or never) and closed; stdout is collected; stderr is either
//!   discarded or watched for one phrase that means "this will never finish".

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

const SSH_VARS: [&str; 3] = ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"];

/// Swift `AIUsage.environment()`: an app started from Finder, launchd or tmux may lack the usual
/// install folders, or carry stale SSH variables that make `agy` think it is remote and switch
/// to a file token store beside the Keychain one.
pub(crate) fn environment() -> HashMap<String, String> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    for key in SSH_VARS.iter().chain(["CODEXBAR_ALLOW_BROWSER_COOKIE_IMPORT"].iter()) {
        env.remove(*key);
    }
    env.insert("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "true".into());
    let home = crate::platform::home();
    let extra = [
        home.join(".local/bin"),
        home.join(".grok/bin"),
        home.join(".claude/local"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ];
    let mut path: Vec<String> = env
        .get("PATH")
        .cloned()
        .unwrap_or_else(|| "/usr/bin:/bin:/usr/sbin:/sbin".into())
        .split(':')
        .map(str::to_string)
        .collect();
    for e in extra {
        let e = e.to_string_lossy().into_owned();
        if !path.contains(&e) {
            path.push(e);
        }
    }
    env.insert("PATH".into(), path.join(":"));
    env
}

pub(crate) fn stripped_ssh_variable_names() -> Vec<&'static str> {
    SSH_VARS.iter().copied().filter(|k| std::env::var(k).is_ok_and(|v| !v.is_empty())).collect()
}

/// The first executable `name` in `PATH`: the same copy the user runs.
pub(crate) fn resolve(name: &str, env: &HashMap<String, String>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    env.get("PATH")?.split(':').filter(|d| !d.is_empty()).map(|d| Path::new(d).join(name)).find(|p| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

#[derive(Debug)]
pub(crate) enum RunError {
    Spawn,
    Timeout,
    /// stderr said one of the phrases passed as `abort_on`, while the child ran or as it exited.
    Aborted,
}

fn command(program: &Path, args: &[&str], env: &HashMap<String, String>, cwd: &Path) -> Command {
    let mut c = Command::new(program);
    c.args(args).env_clear().envs(env).current_dir(cwd).process_group(0);
    c
}

/// SIGTERM the child's group, SIGKILL it two seconds later if the child is still there, reap it.
pub(crate) fn stop(child: &mut Child) {
    let pgid = child.id() as libc::pid_t;
    unsafe { libc::killpg(pgid, libc::SIGTERM) };
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            // The leader is gone; anything left in its group gets the hard stop too.
            unsafe { libc::killpg(pgid, libc::SIGKILL) };
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    unsafe { libc::killpg(pgid, libc::SIGKILL) };
    let _ = child.wait();
}

/// Run to exit: write `input` (if any) and close stdin, collect stdout. `abort_on` (lowercase)
/// is watched for on stderr; an empty list sends stderr to /dev/null.
pub(crate) fn run_to_exit(
    program: &Path,
    args: &[&str],
    env: &HashMap<String, String>,
    cwd: &Path,
    input: Option<&[u8]>,
    timeout: Duration,
    abort_on: &'static [&'static str],
) -> Result<Vec<u8>, RunError> {
    let mut c = command(program, args, env, cwd);
    c.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped());
    c.stderr(if abort_on.is_empty() { Stdio::null() } else { Stdio::piped() });
    let mut child = c.spawn().map_err(|_| RunError::Spawn)?;
    if let (Some(bytes), Some(mut stdin)) = (input, child.stdin.take()) {
        let _ = stdin.write_all(bytes);
    }
    let mut out = child.stdout.take().ok_or(RunError::Spawn)?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out.read_to_end(&mut buf);
        buf
    });
    let aborted = Arc::new(AtomicBool::new(false));
    let (err_done_tx, err_done) = mpsc::channel::<()>();
    if let (false, Some(err)) = (abort_on.is_empty(), child.stderr.take()) {
        let flag = aborted.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(err).lines().map_while(Result::ok) {
                let line = line.to_lowercase();
                if abort_on.iter().any(|p| line.contains(p)) {
                    flag.store(true, Ordering::SeqCst);
                }
            }
            let _ = err_done_tx.send(());
        });
    } else {
        drop(err_done_tx);
    }
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {}
            Err(_) => {
                stop(&mut child);
                return Err(RunError::Spawn);
            }
        }
        if aborted.load(Ordering::SeqCst) {
            stop(&mut child);
            return Err(RunError::Aborted);
        }
        if Instant::now() >= deadline {
            stop(&mut child);
            return Err(RunError::Timeout);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    // `agy usage` prints "please sign in" and exits at once, so the phrase can still be in the
    // pipe when the child is already gone: let the stderr reader finish (a moment, no more, since a
    // grandchild may hold it open) before deciding the run was a clean one.
    if !abort_on.is_empty() {
        let _ = err_done.recv_timeout(Duration::from_secs(1));
        if aborted.load(Ordering::SeqCst) {
            return Err(RunError::Aborted);
        }
    }
    // A grandchild holding stdout open must not keep us here: give the reader a moment, no more.
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(reader.join().unwrap_or_default());
    });
    Ok(rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default())
}

/// A JSON-RPC conversation over stdio (`grok agent stdio`): write `lines`, keep stdin open,
/// read JSON lines until `done` says so, then close stdin and stop the child.
pub(crate) fn converse(
    program: &Path,
    args: &[&str],
    env: &HashMap<String, String>,
    cwd: &Path,
    lines: &[String],
    timeout: Duration,
    done: impl Fn(&serde_json::Value) -> bool,
) -> Result<Vec<serde_json::Value>, RunError> {
    let mut c = command(program, args, env, cwd);
    c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = c.spawn().map_err(|_| RunError::Spawn)?;
    let mut stdin = child.stdin.take().ok_or(RunError::Spawn)?;
    for l in lines {
        if stdin.write_all(l.as_bytes()).and_then(|_| stdin.write_all(b"\n")).is_err() {
            break;
        }
    }
    let _ = stdin.flush();
    let out = child.stdout.take().ok_or(RunError::Spawn)?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                if tx.send(v).is_err() {
                    break;
                }
            }
        }
    });
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    let result = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break Err(RunError::Timeout);
        }
        match rx.recv_timeout(left.min(Duration::from_millis(200))) {
            Ok(v) => {
                let finished = done(&v);
                seen.push(v);
                if finished {
                    break Ok(seen);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if matches!(child.try_wait(), Ok(Some(_))) && rx.try_recv().is_err() {
                    break Ok(seen);
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break Ok(seen),
        }
    };
    drop(stdin);
    stop(&mut child);
    result
}
