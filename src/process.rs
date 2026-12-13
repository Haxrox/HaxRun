use crate::util::{active_shell, strip_ansi_bytes};
use polling::{Event, Poller};
use std::collections::{BTreeMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone)]
pub enum SpawnTarget {
    Literal { exe: String, args: Vec<String> },
    Shell { cmd: String },
}

#[derive(Debug)]
pub struct ChildOutputResult {
    pub exit_code: Option<i32>,
    pub success: bool,
    pub truncated_output: String,
}

pub struct SharedLogSink {
    pub combined_file: Mutex<File>,
    pub plain_stdout: Option<Mutex<io::Stdout>>,
    pub strip_plain_ansi: bool,
    pub strip_disk_ansi: bool,
}

impl SharedLogSink {
    pub fn write_line_prefixed(&self, prefix: &str, line_bytes: &[u8], strip_disk: bool) {
        let disk_bytes: std::borrow::Cow<[u8]> = if strip_disk {
            std::borrow::Cow::Owned(strip_ansi_bytes(line_bytes))
        } else {
            std::borrow::Cow::Borrowed(line_bytes)
        };

        if let Ok(mut f) = self.combined_file.lock() {
            let _ = f.write_all(prefix.as_bytes());
            let _ = f.write_all(&disk_bytes);
            if !disk_bytes.ends_with(b"\n") {
                let _ = f.write_all(b"\n");
            }
        }

        if let Some(ref stdout_mtx) = self.plain_stdout {
            let out_bytes: std::borrow::Cow<[u8]> = if self.strip_plain_ansi && !strip_disk {
                std::borrow::Cow::Owned(strip_ansi_bytes(&disk_bytes))
            } else {
                std::borrow::Cow::Borrowed(&disk_bytes)
            };
            if let Ok(mut out) = stdout_mtx.lock() {
                let _ = out.write_all(prefix.as_bytes());
                let _ = out.write_all(&out_bytes);
                if !out_bytes.ends_with(b"\n") {
                    let _ = out.write_all(b"\n");
                }
                let _ = out.flush();
            }
        }
    }
}

pub struct ProcessControl {
    pub active_pgids: Mutex<HashSet<i32>>,
    pub cancelled: AtomicBool,
}

impl ProcessControl {
    pub fn new() -> Self {
        Self {
            active_pgids: Mutex::new(HashSet::new()),
            cancelled: AtomicBool::new(false),
        }
    }

    pub fn cancel_all(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Ok(pgids) = self.active_pgids.lock() {
            for &pgid in pgids.iter() {
                unsafe {
                    libc::kill(-pgid, libc::SIGINT);
                }
            }
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

fn set_nonblocking(fd: i32) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

#[allow(clippy::too_many_arguments)] // Keep process execution inputs explicit for each job.
pub fn run_child_streaming<F: Fn()>(
    target: &SpawnTarget,
    rundir: &Path,
    envs: &BTreeMap<String, String>,
    non_interactive: bool,
    iter_log_path: &Path,
    line_prefix: &str,
    shared_sink: &SharedLogSink,
    ctrl: &Arc<ProcessControl>,
    on_activity: F,
) -> io::Result<ChildOutputResult> {
    let mut cmd = match target {
        SpawnTarget::Literal { exe, args } => {
            let mut c = Command::new(exe);
            c.args(args);
            c
        }
        SpawnTarget::Shell { cmd: shell_cmd } => {
            let mut c = Command::new(active_shell());
            c.arg("-c").arg(shell_cmd);
            c
        }
    };

    cmd.current_dir(rundir);
    cmd.envs(envs);
    if non_interactive {
        cmd.env("NO_COLOR", "1");
        cmd.env("TERM", "dumb");
    }
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());

    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }

    let mut child: Child = cmd.spawn()?;
    let pgid = child.id() as i32;

    {
        if let Ok(mut set) = ctrl.active_pgids.lock() {
            set.insert(pgid);
        }
    }
    // In case cancel_all raced right before insert
    if ctrl.is_cancelled() {
        unsafe {
            libc::kill(-pgid, libc::SIGINT);
        }
    }

    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let out_fd = stdout.as_raw_fd();
    let err_fd = stderr.as_raw_fd();
    set_nonblocking(out_fd);
    set_nonblocking(err_fd);

    let mut iter_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(iter_log_path)?;

    let poller = Poller::new()?;
    const KEY_OUT: usize = 1;
    const KEY_ERR: usize = 2;
    unsafe {
        poller.add(&stdout, Event::readable(KEY_OUT))?;
        poller.add(&stderr, Event::readable(KEY_ERR))?;
    }

    let mut out_open = true;
    let mut err_open = true;
    let mut out_line_buf: Vec<u8> = Vec::new();
    let mut err_line_buf: Vec<u8> = Vec::new();

    const MAX_MEM_OUTPUT: usize = 2 * 1024 * 1024;
    let mut mem_buf: Vec<u8> = Vec::new();
    let mut total_bytes: usize = 0;

    let mut buf = [0u8; 8192];
    let mut events = polling::Events::new();

    while out_open || err_open {
        events.clear();
        let _ = poller.wait(&mut events, Some(Duration::from_millis(200)));

        let mut drained_any = false;

        if out_open {
            drained_any |= drain_pipe(
                &mut stdout,
                &mut out_open,
                &mut buf,
                &mut out_line_buf,
                &mut iter_file,
                line_prefix,
                shared_sink,
                shared_sink.strip_disk_ansi,
                &mut mem_buf,
                MAX_MEM_OUTPUT,
                &mut total_bytes,
            );
            if out_open {
                let _ = poller.modify(&stdout, Event::readable(KEY_OUT));
            } else {
                let _ = poller.delete(&stdout);
            }
        }

        if err_open {
            drained_any |= drain_pipe(
                &mut stderr,
                &mut err_open,
                &mut buf,
                &mut err_line_buf,
                &mut iter_file,
                line_prefix,
                shared_sink,
                shared_sink.strip_disk_ansi,
                &mut mem_buf,
                MAX_MEM_OUTPUT,
                &mut total_bytes,
            );
            if err_open {
                let _ = poller.modify(&stderr, Event::readable(KEY_ERR));
            } else {
                let _ = poller.delete(&stderr);
            }
        }

        if drained_any {
            let _ = iter_file.flush();
            on_activity();
        }
    }

    // Flush any remaining partial lines
    for rem in [&mut out_line_buf, &mut err_line_buf] {
        if !rem.is_empty() {
            shared_sink.write_line_prefixed(line_prefix, rem, shared_sink.strip_disk_ansi);
            rem.clear();
        }
    }
    let _ = iter_file.flush();

    let status = child.wait()?;
    {
        if let Ok(mut set) = ctrl.active_pgids.lock() {
            set.remove(&pgid);
        }
    }

    let exit_code = status.code();
    let success = status.success();
    let truncated_output = String::from_utf8_lossy(&mem_buf).into_owned();

    Ok(ChildOutputResult {
        exit_code: exit_code.or(Some(130)),
        success,
        truncated_output,
    })
}

#[allow(clippy::too_many_arguments)]
fn drain_pipe<R: Read>(
    reader: &mut R,
    is_open: &mut bool,
    buf: &mut [u8],
    line_buf: &mut Vec<u8>,
    iter_file: &mut File,
    line_prefix: &str,
    shared_sink: &SharedLogSink,
    strip_disk: bool,
    mem_buf: &mut Vec<u8>,
    max_mem: usize,
    total_bytes: &mut usize,
) -> bool {
    let mut read_any = false;
    loop {
        match reader.read(buf) {
            Ok(0) => {
                *is_open = false;
                break;
            }
            Ok(n) => {
                read_any = true;
                let chunk = &buf[..n];
                let disk_chunk: std::borrow::Cow<[u8]> = if strip_disk {
                    std::borrow::Cow::Owned(strip_ansi_bytes(chunk))
                } else {
                    std::borrow::Cow::Borrowed(chunk)
                };

                let _ = iter_file.write_all(&disk_chunk);
                *total_bytes += disk_chunk.len();
                if mem_buf.len() < max_mem {
                    let take = (max_mem - mem_buf.len()).min(disk_chunk.len());
                    mem_buf.extend_from_slice(&disk_chunk[..take]);
                }

                // Split into lines for combined.log & plain stdout
                for &b in disk_chunk.iter() {
                    line_buf.push(b);
                    if b == b'\n' {
                        shared_sink.write_line_prefixed(line_prefix, line_buf, false);
                        line_buf.clear();
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                *is_open = false;
                break;
            }
        }
    }
    read_any
}
