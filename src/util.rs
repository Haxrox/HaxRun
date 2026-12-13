use serde::Serialize;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn format_timestamp_minute() -> String {
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        format!(
            "{:04}-{:02}-{:02}_{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min
        )
    }
}

/// Formats elapsed milliseconds per Section 8:
/// - < 60s: `S.cc` + `s` suffix (e.g. `12.34s`, `59.99s`)
/// - 60s to < 1h: `M:SS:cc` (e.g. `1:00:00`, `59:59:99`)
/// - >= 1h: `H:MM:SS:cc` (e.g. `1:00:00:00`, `1:23:20:00`)
pub fn format_elapsed_ms(ms: u64) -> String {
    let total_cs = ms / 10;
    let cc = total_cs % 100;
    let total_s = total_cs / 100;
    if total_s < 60 {
        format!("{}.{:02}s", total_s, cc)
    } else if total_s < 3600 {
        let m = total_s / 60;
        let s = total_s % 60;
        format!("{}:{:02}:{:02}", m, s, cc)
    } else {
        let h = total_s / 3600;
        let m = (total_s % 3600) / 60;
        let s = total_s % 60;
        format!("{}:{:02}:{:02}:{:02}", h, m, s, cc)
    }
}

pub fn format_human_seconds(ms: u64) -> String {
    let secs = ms as f64 / 1000.0;
    if secs < 60.0 {
        format!("{:.2}s", secs)
    } else {
        let total_s = ms / 1000;
        let rem_ms = ms % 1000;
        let h = total_s / 3600;
        let m = (total_s % 3600) / 60;
        let s = total_s % 60;
        if h > 0 {
            format!("{}h {}m {}.{:02}s", h, m, s, rem_ms / 10)
        } else {
            format!("{}m {}.{:02}s", m, s, rem_ms / 10)
        }
    }
}

/// Strips ANSI CSI, OSC, and simple ESC sequences from a string.
pub fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if i + 1 < bytes.len() {
                match bytes[i + 1] {
                    b'[' => {
                        // CSI sequence: ESC [ ... final byte (0x40..=0x7E)
                        i += 2;
                        while i < bytes.len() && !(0x40..=0x7E).contains(&bytes[i]) {
                            i += 1;
                        }
                        if i < bytes.len() {
                            i += 1;
                        }
                        continue;
                    }
                    b']' => {
                        // OSC sequence: ESC ] ... (BEL or ESC \)
                        i += 2;
                        while i < bytes.len() {
                            if bytes[i] == 0x07 {
                                i += 1;
                                break;
                            }
                            if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                                i += 2;
                                break;
                            }
                            i += 1;
                        }
                        continue;
                    }
                    b'(' | b')' | b'*' | b'+' => {
                        i = (i + 3).min(bytes.len());
                        continue;
                    }
                    _ => {
                        i += 2;
                        continue;
                    }
                }
            } else {
                i += 1;
                continue;
            }
        }
        // Copy UTF-8 char
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub fn strip_ansi_bytes(input: &[u8]) -> Vec<u8> {
    let s = String::from_utf8_lossy(input);
    strip_ansi(&s).into_bytes()
}

pub fn process_start_time(pid: u32) -> Option<u64> {
    let stat_path = format!("/proc/{}/stat", pid);
    let content = fs::read_to_string(stat_path).ok()?;
    let rparen = content.rfind(')')?;
    let rest = content.get(rparen + 2..)?;
    // Field 22 in /proc/<pid>/stat is starttime (index 19 after comm + space)
    let fields: Vec<&str> = rest.split_whitespace().collect();
    fields.get(19)?.parse::<u64>().ok()
}

pub fn is_pid_alive(pid: u32, expected_start_time: Option<u64>) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc != 0 {
        let err = io::Error::last_os_error().raw_os_error();
        if err != Some(libc::EPERM) {
            return false;
        }
    }
    if let Some(expected) = expected_start_time {
        if let Some(actual) = process_start_time(pid) {
            return actual == expected;
        }
        return false;
    }
    true
}

pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let pid = std::process::id();
    let tid = now_ms();
    let tmp_name = format!(
        ".{}.tmp.{}.{}",
        path.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        pid,
        tid
    );
    let tmp_path = parent.join(tmp_name);
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    {
        let mut f = File::create(&tmp_path)?;
        f.write_all(&bytes)?;
        f.flush()?;
    }
    fs::rename(&tmp_path, path)?;
    Ok(())
}

pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(out.components().next_back(), Some(Component::RootDir)) {
                    if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                        out.pop();
                    } else {
                        out.push(comp.as_os_str());
                    }
                }
            }
            Component::Normal(c) => out.push(c),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

pub fn resolve_path(base: &Path, rel_or_abs: &Path) -> PathBuf {
    if rel_or_abs.is_absolute() {
        normalize_lexical(rel_or_abs)
    } else {
        normalize_lexical(&base.join(rel_or_abs))
    }
}

pub fn canonical_or_normalized(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            normalize_lexical(path)
        } else if let Ok(cwd) = std::env::current_dir() {
            normalize_lexical(&cwd.join(path))
        } else {
            normalize_lexical(path)
        }
    })
}

pub fn active_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "/bin/sh".to_string())
}

pub fn term_supports_color() -> bool {
    if std::env::var_os("NO_COLOR").is_some() {
        return false;
    }
    if let Ok(term) = std::env::var("TERM")
        && (term == "dumb" || term.is_empty())
    {
        return false;
    }
    unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_elapsed_ms() {
        assert_eq!(format_elapsed_ms(0), "0.00s");
        assert_eq!(format_elapsed_ms(12_340), "12.34s");
        assert_eq!(format_elapsed_ms(59_990), "59.99s");
        assert_eq!(format_elapsed_ms(60_000), "1:00:00");
        assert_eq!(format_elapsed_ms(3_599_990), "59:59:99");
        assert_eq!(format_elapsed_ms(3_600_000), "1:00:00:00");
        assert_eq!(format_elapsed_ms(5_000_000), "1:23:20:00");
    }

    #[test]
    fn test_strip_ansi() {
        assert_eq!(strip_ansi("\x1b[1;31merror\x1b[0m: bad"), "error: bad");
        assert_eq!(
            strip_ansi("\x1b]8;;file:///tmp/a\x1b\\a\x1b]8;;\x1b\\"),
            "a"
        );
    }
}
