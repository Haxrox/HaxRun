use crate::types::{JobsFile, ResultsFile, SessionRegistryEntry};
use crate::util::{format_human_seconds, is_pid_alive, write_json_atomic};
use std::ffi::CStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct TerminalIdentity {
    pub key: String,
    pub tty_path: Option<PathBuf>,
}

pub fn resolve_tty_path() -> Option<PathBuf> {
    for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        let ptr = unsafe { libc::ttyname(fd) };
        if !ptr.is_null() {
            let cstr = unsafe { CStr::from_ptr(ptr) };
            if let Ok(s) = cstr.to_str() {
                let p = PathBuf::from(s);
                return Some(fs::canonicalize(&p).unwrap_or(p));
            }
        }
    }
    None
}

pub fn resolve_terminal_identity() -> TerminalIdentity {
    let tty_path = resolve_tty_path();
    if let Ok(pane) = std::env::var("TMUX_PANE")
        && !pane.is_empty()
    {
        let socket = std::env::var("TMUX")
            .ok()
            .and_then(|t| t.split(',').next().map(|s| s.to_string()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "default".to_string());
        return TerminalIdentity {
            key: format!("tmux:{}:{}", socket, pane),
            tty_path,
        };
    }
    if let Some(ref tty) = tty_path {
        return TerminalIdentity {
            key: format!("tty:{}", tty.display()),
            tty_path,
        };
    }
    let ppid = unsafe { libc::getppid() };
    TerminalIdentity {
        key: format!("pid:{}", ppid),
        tty_path: None,
    }
}

pub fn session_registry_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("haxrun-sessions");
    }
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/haxrun-sessions-{}", uid))
}

fn registry_file_paths(terminal_key: &str) -> (PathBuf, PathBuf) {
    let dir = session_registry_dir();
    let hash = blake3::hash(terminal_key.as_bytes()).to_hex();
    let short = &hash[..24];
    (
        dir.join(format!("{}.json", short)),
        dir.join(format!("{}.lock", short)),
    )
}

fn with_registry_lock<T, F: FnOnce(&Path) -> io::Result<T>>(
    terminal_key: &str,
    f: F,
) -> io::Result<T> {
    let (json_path, lock_path) = registry_file_paths(terminal_key);
    if let Some(parent) = json_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    unsafe {
        libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX);
    }
    let res = f(&json_path);
    unsafe {
        libc::flock(lock_file.as_raw_fd(), libc::LOCK_UN);
    }
    res
}

fn load_entries_unlocked(json_path: &Path) -> Vec<SessionRegistryEntry> {
    let Ok(bytes) = fs::read(json_path) else {
        return Vec::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub fn register_session(terminal_key: &str, entry: SessionRegistryEntry) -> io::Result<()> {
    with_registry_lock(terminal_key, |json_path| {
        let mut entries = load_entries_unlocked(json_path);
        entries.retain(|e| e.session_id != entry.session_id && e.log_dir.exists());
        entries.push(entry);
        write_json_atomic(json_path, &entries)
    })
}

pub fn list_terminal_sessions(terminal_key: &str) -> io::Result<Vec<SessionRegistryEntry>> {
    with_registry_lock(terminal_key, |json_path| {
        let mut entries = load_entries_unlocked(json_path);
        let orig_len = entries.len();
        entries.retain(|e| !e.dismissed && e.log_dir.exists());
        if entries.len() != orig_len {
            let _ = write_json_atomic(json_path, &entries);
        }
        Ok(entries)
    })
}

pub fn dismiss_session(terminal_key: &str, session_id: &str) -> io::Result<()> {
    with_registry_lock(terminal_key, |json_path| {
        let mut entries = load_entries_unlocked(json_path);
        entries.retain(|e| e.session_id != session_id);
        write_json_atomic(json_path, &entries)
    })
}

pub fn prune_registry_paths(terminal_key: &str, removed_dirs: &[PathBuf]) -> io::Result<()> {
    if removed_dirs.is_empty() {
        return Ok(());
    }
    with_registry_lock(terminal_key, |json_path| {
        let mut entries = load_entries_unlocked(json_path);
        entries.retain(|e| !removed_dirs.contains(&e.log_dir));
        write_json_atomic(json_path, &entries)
    })
}

/// Checks whether a coordinator process for this session directory is currently active.
pub fn is_session_active(session_dir: &Path) -> bool {
    let coord_lock = session_dir.join(".haxrun-coordinator.lock");
    if let Ok(f) = OpenOptions::new().read(true).write(true).open(&coord_lock) {
        let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            return true;
        }
        unsafe {
            libc::flock(f.as_raw_fd(), libc::LOCK_UN);
        }
    }
    let jobs_path = session_dir.join("jobs.json");
    if let Ok(bytes) = fs::read(&jobs_path)
        && let Ok(jobs) = serde_json::from_slice::<JobsFile>(&bytes)
        && jobs.finished_at_ms.is_none()
        && is_pid_alive(jobs.coordinator_pid, jobs.coordinator_start_time)
    {
        return true;
    }
    false
}

/// Removes completed, inactive, runner-owned session directories from `log_dir`
/// and prunes them from the terminal session registry.
pub fn clean_completed_logs(log_dir: &Path, terminal_key: &str) -> io::Result<usize> {
    if !log_dir.exists() {
        return Ok(0);
    }
    let mut removed_dirs = Vec::new();
    for entry in fs::read_dir(log_dir)?.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        // Must be runner-owned (marked with .haxrun-owner)
        if !path.join(".haxrun-owner").exists() {
            continue;
        }
        // Must be completed (results.json exists and jobs.json has finished_at_ms)
        let results_path = path.join("results.json");
        if !results_path.exists() {
            continue;
        }
        let Ok(jobs_bytes) = fs::read(path.join("jobs.json")) else {
            continue;
        };
        let Ok(jobs) = serde_json::from_slice::<JobsFile>(&jobs_bytes) else {
            continue;
        };
        if jobs.finished_at_ms.is_none() {
            continue;
        }
        // Must be inactive
        if is_session_active(&path) {
            continue;
        }
        if fs::remove_dir_all(&path).is_ok() {
            removed_dirs.push(fs::canonicalize(&path).unwrap_or(path));
        }
    }

    let count = removed_dirs.len();
    let _ = prune_registry_paths(terminal_key, &removed_dirs);
    Ok(count)
}

/// Acquires a shared lock indicating a TUI client is attached to `session_dir`.
pub fn attach_tui_client_lock(session_dir: &Path) -> Option<File> {
    let lock_path = session_dir.join(".tui-clients.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .ok()?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) };
    if rc == 0 { Some(file) } else { None }
}

/// Returns true if any TUI client currently holds a shared attach lock on `session_dir`.
pub fn has_attached_tui_client(session_dir: &Path) -> bool {
    let lock_path = session_dir.join(".tui-clients.lock");
    let Ok(file) = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
    else {
        return false;
    };
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
        false
    } else {
        true
    }
}

pub fn print_tty_completion_notice(tty_path: &Path, results: &ResultsFile) {
    let Ok(mut tty) = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOCTTY)
        .open(tty_path)
    else {
        return;
    };

    let use_color = std::env::var_os("NO_COLOR").is_none()
        && std::env::var("TERM").map_or(true, |t| t != "dumb");

    let info_tag = if use_color {
        "\x1b[1;34m[HAXRUN]\x1b[0m \x1b[1;34mInfo   \x1b[0m"
    } else {
        "[HAXRUN] Info   "
    };
    let (status_tag, status_label) = match results.status.as_str() {
        "succeeded" => (
            if use_color {
                "\x1b[1;34m[HAXRUN]\x1b[0m \x1b[1;32mSuccess\x1b[0m"
            } else {
                "[HAXRUN] Success"
            },
            "Success",
        ),
        "cancelled" => (
            if use_color {
                "\x1b[1;34m[HAXRUN]\x1b[0m \x1b[1;33mCancel \x1b[0m"
            } else {
                "[HAXRUN] Cancel "
            },
            "Cancelled",
        ),
        _ => (
            if use_color {
                "\x1b[1;34m[HAXRUN]\x1b[0m \x1b[1;31mError  \x1b[0m"
            } else {
                "[HAXRUN] Error  "
            },
            "Failed",
        ),
    };

    let msg = format!(
        "\r\n{} | haxrun pid {} finished: {}\r\n{} | Completed {} runs ({}): {}\r\n{} | Logs: {}\r\n{} | Session runtime: {}\r\n",
        info_tag,
        results.coordinator_pid,
        results.invoking_cmd,
        status_tag,
        results.ran_jobs,
        results.execution_mode,
        status_label,
        info_tag,
        results.log_dir.display(),
        info_tag,
        format_human_seconds(results.wall_time_ms),
    );
    let _ = tty.write_all(msg.as_bytes());
    let _ = tty.flush();
}
