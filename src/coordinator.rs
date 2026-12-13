use crate::cache::{
    PublishedTargetRecord, begin_target_run, clean_target_state_and_outputs, compute_config_digest,
    compute_input_digest, publish_target_record, validate_cache_hit, write_iteration_state,
};
use crate::cli::{CliConfig, ExecOrder, LiteralCmdSpec, RunMode, ShellCmdSpec};
use crate::dag::{FlowPlan, PlannedTarget, build_flow_plan};
use crate::expr::{ConditionOutcome, RhaiEvaluator};
use crate::process::{ProcessControl, SharedLogSink, SpawnTarget, run_child_streaming};
use crate::slug::{SlugRegistry, split_shell_cmd_tokens};
use crate::terminal::{
    TerminalIdentity, has_attached_tui_client, print_tty_completion_notice, register_session,
};
use crate::types::{
    IterationMetadata, JobEntry, JobState, JobsFile, ResultsFile, SessionRegistryEntry,
    TargetMetadata,
};
use crate::util::{
    active_shell, canonical_or_normalized, format_timestamp_minute, now_ms, process_start_time,
    term_supports_color, write_json_atomic,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Debug)]
pub struct Semaphore {
    state: Mutex<(usize, usize)>, // (active, max)
    cvar: Condvar,
}

impl Semaphore {
    pub fn new(max: usize) -> Self {
        Self {
            state: Mutex::new((0, max.max(1))),
            cvar: Condvar::new(),
        }
    }

    pub fn acquire(&self) -> SemaphoreGuard<'_> {
        let mut st = self.state.lock().unwrap();
        while st.0 >= st.1 {
            st = self.cvar.wait(st).unwrap();
        }
        st.0 += 1;
        SemaphoreGuard { sem: self }
    }
}

pub struct SemaphoreGuard<'a> {
    sem: &'a Semaphore,
}

impl Drop for SemaphoreGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.sem.state.lock().unwrap();
        st.0 = st.0.saturating_sub(1);
        self.sem.cvar.notify_one();
    }
}

pub fn create_unique_session_dir(
    log_root: &Path,
    session_name: &str,
    pid: u32,
) -> io::Result<PathBuf> {
    fs::create_dir_all(log_root)?;
    let ts = format_timestamp_minute();
    let base = format!("{}.{}.{}", session_name, ts, pid);
    let mut attempt = 0usize;
    loop {
        let name = if attempt == 0 {
            base.clone()
        } else {
            format!("{}.{}", base, attempt)
        };
        let dir = log_root.join(&name);
        match fs::create_dir(&dir) {
            Ok(()) => {
                // Mark as runner-owned
                fs::write(dir.join(".haxrun-owner"), format!("{}\n", pid))?;
                return Ok(canonical_or_normalized(&dir));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                attempt += 1;
                continue;
            }
            Err(e) => return Err(e),
        }
    }
}

struct CoordinatorHub {
    session_dir: PathBuf,
    jobs_file: Mutex<JobsFile>,
    clients: Mutex<Vec<UnixStream>>,
    last_notify_ms: Mutex<u64>,
    ctrl: Arc<ProcessControl>,
    agg_buffers: Mutex<HashMap<String, AggLogCollector>>,
}

struct AggLogCollector {
    agg_path: PathBuf,
    total_iterations: usize,
    next_to_flush: usize,
    completed: HashMap<usize, (usize, PathBuf)>, // iter -> (job_num, iter_log_path)
}

impl AggLogCollector {
    fn new(agg_path: PathBuf, total_iterations: usize) -> Self {
        Self {
            agg_path,
            total_iterations,
            next_to_flush: 1,
            completed: HashMap::new(),
        }
    }

    fn record_iteration(&mut self, iter: usize, job_num: usize, iter_log_path: PathBuf) {
        self.completed.insert(iter, (job_num, iter_log_path));
        self.flush_ready();
    }

    fn flush_ready(&mut self) {
        let Ok(mut out) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.agg_path)
        else {
            return;
        };
        while self.next_to_flush <= self.total_iterations {
            let Some((job_num, iter_path)) = self.completed.remove(&self.next_to_flush) else {
                break;
            };
            Self::write_block(&mut out, job_num, self.next_to_flush, &iter_path);
            self.next_to_flush += 1;
        }
    }

    fn flush_remaining(&mut self) {
        self.flush_ready();
        if self.completed.is_empty() {
            return;
        }
        let Ok(mut out) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.agg_path)
        else {
            return;
        };
        let mut keys: Vec<usize> = self.completed.keys().copied().collect();
        keys.sort_unstable();
        for iter in keys {
            if let Some((job_num, iter_path)) = self.completed.remove(&iter) {
                Self::write_block(&mut out, job_num, iter, &iter_path);
            }
        }
    }

    fn write_block(out: &mut std::fs::File, job_num: usize, iter: usize, iter_path: &Path) {
        let header = format!("[{}:{}]\n", job_num, iter);
        let _ = out.write_all(header.as_bytes());
        if let Ok(bytes) = fs::read(iter_path) {
            let _ = out.write_all(&bytes);
            if !bytes.is_empty() && !bytes.ends_with(b"\n") {
                let _ = out.write_all(b"\n");
            }
        }
    }
}

impl CoordinatorHub {
    fn flush_jobs_json(&self) {
        if let Ok(jf) = self.jobs_file.lock() {
            let _ = write_json_atomic(&self.session_dir.join("jobs.json"), &*jf);
        }
        self.notify_clients(true);
    }

    fn notify_clients(&self, force: bool) {
        let now = now_ms();
        if !force {
            if let Ok(mut last) = self.last_notify_ms.lock() {
                if now.saturating_sub(*last) < 35 {
                    return;
                }
                *last = now;
            }
        } else if let Ok(mut last) = self.last_notify_ms.lock() {
            *last = now;
        }

        if let Ok(mut clients) = self.clients.lock() {
            clients.retain_mut(|stream| stream.write_all(b"U\n").is_ok());
        }
    }

    fn update_job(&self, idx: usize, f: impl FnOnce(&mut JobEntry)) {
        if let Ok(mut jf) = self.jobs_file.lock()
            && let Some(job) = jf.jobs.get_mut(idx)
        {
            f(job);
        }
        self.flush_jobs_json();
    }

    fn record_agg_iteration(&self, slug: &str, iter: usize, job_num: usize, iter_log: PathBuf) {
        if let Ok(mut map) = self.agg_buffers.lock()
            && let Some(col) = map.get_mut(slug)
        {
            col.record_iteration(iter, job_num, iter_log);
        }
    }
}

fn spawn_socket_server(
    hub: Arc<CoordinatorHub>,
    stop_flag: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    let sock_path = hub.session_dir.join(".ctrl.sock");
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).ok()?;
    let _ = listener.set_nonblocking(true);

    Some(std::thread::spawn(move || {
        let mut buf = [0u8; 256];
        while !stop_flag.load(Ordering::Relaxed) {
            // Accept new TUI clients
            while let Ok((stream, _)) = listener.accept() {
                let _ = stream.set_nonblocking(true);
                if let Ok(mut clients) = hub.clients.lock() {
                    clients.push(stream);
                }
            }
            // Read commands (e.g. CANCEL) from connected TUI clients
            if let Ok(mut clients) = hub.clients.lock() {
                let mut cancel_req = false;
                clients.retain_mut(|stream| match stream.read(&mut buf) {
                    Ok(0) => false,
                    Ok(n) => {
                        let txt = String::from_utf8_lossy(&buf[..n]);
                        if txt.contains("CANCEL") {
                            cancel_req = true;
                        }
                        true
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => true,
                    Err(_) => false,
                });
                if cancel_req {
                    hub.ctrl.cancel_all();
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = fs::remove_file(hub.session_dir.join(".ctrl.sock"));
    }))
}

pub enum PreparedExecution {
    Commands {
        execution_mode: String,
        specs: Vec<CommandGroupSpec>,
    },
    IniFlow {
        execution_mode: String,
        plan: Box<FlowPlan>,
        global_jobs: Option<usize>,
        global_order: ExecOrder,
        global_fail_fast_override: Option<bool>,
    },
}

pub struct CommandGroupSpec {
    pub job_num: usize,
    pub slug: String,
    pub target: SpawnTarget,
    pub cmd_display: String,
    pub repeat: usize,
    pub order: ExecOrder,
    pub fail_fast: bool,
    pub jobs_cap: Option<usize>,
}

pub fn prepare_execution(
    cfg: &CliConfig,
    rhai_eval: &mut RhaiEvaluator,
) -> Result<PreparedExecution, String> {
    let env_vars: BTreeMap<String, String> = std::env::vars().collect();
    let mut slugs = SlugRegistry::new();

    match &cfg.mode {
        RunMode::Literal(LiteralCmdSpec {
            exe,
            args,
            repeat,
            order,
            fail_fast,
            jobs,
        }) => {
            let exe_s = exe.to_string_lossy().into_owned();
            let args_s: Vec<String> = args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let mut full_argv = Vec::with_capacity(1 + args_s.len());
            full_argv.push(exe_s.clone());
            full_argv.extend(args_s.iter().cloned());
            let slug = slugs.allocate_command(&full_argv);
            let cmd_display = full_argv.join(" ");
            let execution_mode = match order {
                ExecOrder::Parallel => "parallel",
                ExecOrder::Sequential => "sequential",
            }
            .to_string();
            Ok(PreparedExecution::Commands {
                execution_mode,
                specs: vec![CommandGroupSpec {
                    job_num: 1,
                    slug,
                    target: SpawnTarget::Literal {
                        exe: exe_s,
                        args: args_s,
                    },
                    cmd_display,
                    repeat: *repeat,
                    order: *order,
                    fail_fast: *fail_fast,
                    jobs_cap: *jobs,
                }],
            })
        }
        RunMode::ShellCmds(cmds) => {
            let mut specs = Vec::with_capacity(cmds.len());
            let mut any_par = false;
            let mut any_seq = false;
            for (
                idx,
                ShellCmdSpec {
                    cmd,
                    repeat,
                    order,
                    fail_fast,
                    jobs,
                },
            ) in cmds.iter().enumerate()
            {
                match order {
                    ExecOrder::Parallel => any_par = true,
                    ExecOrder::Sequential => any_seq = true,
                }
                let tokens = split_shell_cmd_tokens(cmd);
                let slug = slugs.allocate_command(&tokens);
                specs.push(CommandGroupSpec {
                    job_num: idx + 1,
                    slug,
                    target: SpawnTarget::Shell { cmd: cmd.clone() },
                    cmd_display: cmd.clone(),
                    repeat: *repeat,
                    order: *order,
                    fail_fast: *fail_fast,
                    jobs_cap: *jobs,
                });
            }
            let execution_mode = match (any_par, any_seq) {
                (true, false) => "parallel",
                (false, true) => "sequential",
                _ => "mixed",
            }
            .to_string();
            Ok(PreparedExecution::Commands {
                execution_mode,
                specs,
            })
        }
        RunMode::IniFlow {
            ini_path,
            selections,
            global_jobs,
            global_order,
            global_fail_fast_override,
            ..
        } => {
            let plan = build_flow_plan(
                ini_path,
                cfg.state_dir.as_deref(),
                selections,
                *global_fail_fast_override,
                *global_order,
                rhai_eval,
                &env_vars,
            )?;
            let execution_mode = match global_order {
                ExecOrder::Parallel => "parallel",
                ExecOrder::Sequential => "sequential",
            }
            .to_string();
            Ok(PreparedExecution::IniFlow {
                execution_mode,
                plan: Box::new(plan),
                global_jobs: *global_jobs,
                global_order: *global_order,
                global_fail_fast_override: *global_fail_fast_override,
            })
        }
        _ => Err("Unsupported execution mode for coordinator".to_string()),
    }
}

pub fn run_coordinator(
    cfg: &CliConfig,
    prepared: PreparedExecution,
    term_id: &TerminalIdentity,
    detached: bool,
    ready_pipe_write: Option<i32>,
    rhai_eval: &mut RhaiEvaluator,
) -> i32 {
    let pid = std::process::id();
    let start_time = process_start_time(pid);
    let session_dir = match create_unique_session_dir(&cfg.log_dir, &cfg.session_name, pid) {
        Ok(d) => d,
        Err(e) => {
            if let Some(fd) = ready_pipe_write {
                let msg = format!("ERR:{}\n", e);
                unsafe {
                    libc::write(fd, msg.as_ptr() as *const libc::c_void, msg.len());
                    libc::close(fd);
                }
            } else {
                eprintln!("Failed to create session log directory: {}", e);
            }
            return 1;
        }
    };

    // Hold coordinator flock for liveness
    let coord_lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(session_dir.join(".haxrun-coordinator.lock"))
        .ok();
    if let Some(ref f) = coord_lock {
        unsafe {
            libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB);
        }
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let started_at_ms = now_ms();
    let session_id = session_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("session")
        .to_string();

    // Build initial JobsFile & AggLogCollectors
    let (execution_mode, jobs, agg_collectors) = build_initial_jobs(&prepared, &session_dir);
    let jobs_file = JobsFile {
        session_id: session_id.clone(),
        session_name: cfg.session_name.clone(),
        invoking_cmd: cfg.invoking_cmd.clone(),
        execution_mode: execution_mode.clone(),
        cwd: cwd.clone(),
        log_dir: session_dir.clone(),
        coordinator_pid: pid,
        coordinator_start_time: start_time,
        terminal_key: term_id.key.clone(),
        started_at_ms,
        finished_at_ms: None,
        status: "running".to_string(),
        jobs,
    };

    let ctrl = Arc::new(ProcessControl::new());
    let hub = Arc::new(CoordinatorHub {
        session_dir: session_dir.clone(),
        jobs_file: Mutex::new(jobs_file),
        clients: Mutex::new(Vec::new()),
        last_notify_ms: Mutex::new(0),
        ctrl: ctrl.clone(),
        agg_buffers: Mutex::new(agg_collectors),
    });

    hub.flush_jobs_json();

    // Register session in terminal registry
    let reg_entry = SessionRegistryEntry {
        session_id: session_id.clone(),
        session_name: cfg.session_name.clone(),
        log_dir: session_dir.clone(),
        jobs_json: session_dir.join("jobs.json"),
        results_json: session_dir.join("results.json"),
        cwd,
        invoking_cmd: cfg.invoking_cmd.clone(),
        coordinator_pid: pid,
        coordinator_start_time: start_time,
        started_at_ms,
        dismissed: false,
    };
    let _ = register_session(&term_id.key, reg_entry);

    let stop_sock = Arc::new(AtomicBool::new(false));
    let sock_handle = spawn_socket_server(hub.clone(), stop_sock.clone());

    // Signal parent if detached
    if let Some(fd) = ready_pipe_write {
        let msg = format!("OK:{}\n", session_dir.display());
        unsafe {
            libc::write(fd, msg.as_ptr() as *const libc::c_void, msg.len());
            libc::close(fd);
        }
    }

    // Install foreground SIGINT watcher if not detached
    if !detached {
        install_fg_sigint_handler(ctrl.clone());
    }

    let combined_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(session_dir.join("combined.log"))
        .expect("Failed to create combined.log");

    let strip_plain_ansi = cfg.non_interactive || !term_supports_color();
    let plain_stdout = if !detached {
        Some(Mutex::new(io::stdout()))
    } else {
        None
    };

    let shared_sink = Arc::new(SharedLogSink {
        combined_file: Mutex::new(combined_file),
        plain_stdout,
        strip_plain_ansi,
        strip_disk_ansi: cfg.non_interactive,
    });

    // Execute!
    let overall_exit_code = match prepared {
        PreparedExecution::Commands { specs, .. } => {
            execute_command_specs(&specs, &hub, &shared_sink, cfg.non_interactive)
        }
        PreparedExecution::IniFlow {
            plan,
            global_jobs,
            global_order,
            global_fail_fast_override,
            ..
        } => execute_ini_flow(
            *plan,
            global_jobs,
            global_order,
            global_fail_fast_override,
            &hub,
            &shared_sink,
            cfg.non_interactive,
            rhai_eval,
        ),
    };

    // Flush any remaining aggregated log blocks
    if let Ok(mut map) = hub.agg_buffers.lock() {
        for col in map.values_mut() {
            col.flush_remaining();
        }
    }

    let finished_at_ms = now_ms();
    let wall_time_ms = finished_at_ms.saturating_sub(started_at_ms);

    let results = {
        let mut jf = hub.jobs_file.lock().unwrap();
        jf.finished_at_ms = Some(finished_at_ms);

        let mut success_count = 0usize;
        let mut error_count = 0usize;
        let mut skip_count = 0usize;
        let mut cached_count = 0usize;
        let mut cancelled_count = 0usize;
        let mut blocked_count = 0usize;
        let mut ran_jobs = 0usize;

        for j in &jf.jobs {
            if j.state.is_terminal() {
                ran_jobs += 1;
            }
            match j.state {
                JobState::Succeeded => success_count += 1,
                JobState::Failed => error_count += 1,
                JobState::Skipped => skip_count += 1,
                JobState::Cached => cached_count += 1,
                JobState::Cancelled => cancelled_count += 1,
                JobState::Blocked => blocked_count += 1,
                _ => {}
            }
        }

        let overall_status =
            if hub.ctrl.is_cancelled() || cancelled_count > 0 && overall_exit_code == 130 {
                "cancelled".to_string()
            } else if overall_exit_code == 0 {
                "succeeded".to_string()
            } else {
                "failed".to_string()
            };
        jf.status = overall_status.clone();

        ResultsFile {
            session_id: jf.session_id.clone(),
            invoking_cmd: jf.invoking_cmd.clone(),
            execution_mode: jf.execution_mode.clone(),
            status: overall_status,
            exit_code: overall_exit_code,
            total_jobs: jf.jobs.len(),
            ran_jobs,
            success_count,
            error_count,
            skip_count,
            cached_count,
            cancelled_count,
            blocked_count,
            wall_time_ms,
            log_dir: session_dir.clone(),
            coordinator_pid: pid,
        }
    };

    hub.flush_jobs_json();
    let _ = write_json_atomic(&session_dir.join("results.json"), &results);
    hub.notify_clients(true);

    // If detached and no TUI client currently attached, print completion notice to TTY
    if detached
        && !has_attached_tui_client(&session_dir)
        && let Some(ref tty) = term_id.tty_path
    {
        print_tty_completion_notice(tty, &results);
    }

    if !detached {
        print_plain_summary(&results, cfg.non_interactive);
    }

    stop_sock.store(true, Ordering::Relaxed);
    if let Some(h) = sock_handle {
        let _ = h.join();
    }
    drop(coord_lock);

    overall_exit_code
}

fn build_initial_jobs(
    prepared: &PreparedExecution,
    session_dir: &Path,
) -> (String, Vec<JobEntry>, HashMap<String, AggLogCollector>) {
    let mut jobs = Vec::new();
    let mut collectors = HashMap::new();

    match prepared {
        PreparedExecution::Commands {
            execution_mode,
            specs,
        } => {
            for spec in specs {
                let agg_path = session_dir.join(format!("{}.log", spec.slug));
                collectors.insert(
                    spec.slug.clone(),
                    AggLogCollector::new(agg_path.clone(), spec.repeat),
                );
                for iter in 1..=spec.repeat {
                    let log_path = session_dir.join(format!("{}.{}.log", spec.slug, iter));
                    let label = format!("[{}:{}]", spec.job_num, iter);
                    jobs.push(JobEntry {
                        job_num: spec.job_num,
                        iteration: iter,
                        total_iterations: spec.repeat,
                        label,
                        target: None,
                        slug: spec.slug.clone(),
                        cmd_raw: match &spec.target {
                            SpawnTarget::Literal { exe, args } => {
                                if args.is_empty() {
                                    exe.clone()
                                } else {
                                    format!("{} {}", exe, args.join(" "))
                                }
                            }
                            SpawnTarget::Shell { cmd } => cmd.clone(),
                        },
                        cmd_display: spec.cmd_display.clone(),
                        log_path,
                        agg_log_path: agg_path.clone(),
                        state: JobState::Pending,
                        exit_code: None,
                        started_at_ms: None,
                        finished_at_ms: None,
                    });
                }
            }
            (execution_mode.clone(), jobs, collectors)
        }
        PreparedExecution::IniFlow {
            execution_mode,
            plan,
            ..
        } => {
            for (t_idx, name) in plan.topo_order.iter().enumerate() {
                let t = &plan.targets[name];
                let job_num = t_idx + 1;
                let agg_path = session_dir.join(format!("{}.log", t.slug));
                collectors.insert(
                    t.slug.clone(),
                    AggLogCollector::new(agg_path.clone(), t.repeat),
                );
                for iter in 1..=t.repeat {
                    let log_path = session_dir.join(format!("{}.{}.log", t.slug, iter));
                    let label = format!("[{}:{}]", job_num, iter);
                    let cmd_display = if t.cmd_raw.contains("HAXRUN_ITERATION") {
                        let mut dv: BTreeMap<String, String> = std::env::vars().collect();
                        for (k, v) in &t.vars {
                            dv.insert(k.clone(), v.clone());
                        }
                        dv.insert("HAXRUN_TARGET".to_string(), t.name.clone());
                        dv.insert("HAXRUN_TOTAL".to_string(), t.repeat.to_string());
                        dv.insert("HAXRUN_ITERATION".to_string(), iter.to_string());
                        crate::template::display_interpolate_cmd(&t.cmd_raw, &dv)
                    } else {
                        t.cmd_display_base.clone()
                    };
                    jobs.push(JobEntry {
                        job_num,
                        iteration: iter,
                        total_iterations: t.repeat,
                        label,
                        target: Some(t.name.clone()),
                        slug: t.slug.clone(),
                        cmd_raw: t.cmd_raw.clone(),
                        cmd_display,
                        log_path,
                        agg_log_path: agg_path.clone(),
                        state: JobState::Pending,
                        exit_code: None,
                        started_at_ms: None,
                        finished_at_ms: None,
                    });
                }
            }
            (execution_mode.clone(), jobs, collectors)
        }
    }
}

fn execute_command_specs(
    specs: &[CommandGroupSpec],
    hub: &Arc<CoordinatorHub>,
    shared_sink: &Arc<SharedLogSink>,
    non_interactive: bool,
) -> i32 {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    // Map (job_num, iter) -> index in hub.jobs_file.jobs
    let mut job_index_map: HashMap<(usize, usize), usize> = HashMap::new();
    {
        let jf = hub.jobs_file.lock().unwrap();
        for (i, j) in jf.jobs.iter().enumerate() {
            job_index_map.insert((j.job_num, j.iteration), i);
        }
    }

    // Group contiguous specs by order into stages
    let mut stages: Vec<(ExecOrder, Vec<&CommandGroupSpec>)> = Vec::new();
    for spec in specs {
        if let Some(last) = stages.last_mut()
            && last.0 == spec.order
        {
            last.1.push(spec);
            continue;
        }
        stages.push((spec.order, vec![spec]));
    }

    let mut overall_fail_code: Option<i32> = None;
    let mut abort_all = false;

    for (order, stage_specs) in stages {
        if abort_all || hub.ctrl.is_cancelled() {
            for spec in &stage_specs {
                for iter in 1..=spec.repeat {
                    if let Some(&idx) = job_index_map.get(&(spec.job_num, iter)) {
                        hub.update_job(idx, |j| j.state = JobState::Cancelled);
                    }
                }
            }
            continue;
        }

        match order {
            ExecOrder::Sequential => {
                let max_rep = stage_specs.iter().map(|s| s.repeat).max().unwrap_or(0);
                'seq_loop: for iter in 1..=max_rep {
                    for spec in &stage_specs {
                        if iter > spec.repeat {
                            continue;
                        }
                        let idx = job_index_map[&(spec.job_num, iter)];
                        if abort_all || hub.ctrl.is_cancelled() {
                            hub.update_job(idx, |j| j.state = JobState::Cancelled);
                            continue;
                        }

                        let (log_path, prefix) = {
                            let jf = hub.jobs_file.lock().unwrap();
                            (
                                jf.jobs[idx].log_path.clone(),
                                format!("{} ", jf.jobs[idx].label),
                            )
                        };
                        hub.update_job(idx, |j| {
                            j.state = JobState::Running;
                            j.started_at_ms = Some(now_ms());
                        });

                        let res = run_child_streaming(
                            &spec.target,
                            &cwd,
                            &BTreeMap::new(),
                            non_interactive,
                            &log_path,
                            &prefix,
                            shared_sink,
                            &hub.ctrl,
                            || hub.notify_clients(false),
                        );

                        let (success, code) = match res {
                            Ok(r) => (r.success && !hub.ctrl.is_cancelled(), r.exit_code),
                            Err(e) => {
                                let _ = fs::write(&log_path, format!("Launch error: {}\n", e));
                                shared_sink.write_line_prefixed(
                                    &prefix,
                                    format!("Launch error: {}", e).as_bytes(),
                                    non_interactive,
                                );
                                (false, Some(1))
                            }
                        };

                        hub.record_agg_iteration(&spec.slug, iter, spec.job_num, log_path);
                        let state = if hub.ctrl.is_cancelled() && !success {
                            JobState::Cancelled
                        } else if success {
                            JobState::Succeeded
                        } else {
                            JobState::Failed
                        };
                        hub.update_job(idx, |j| {
                            j.state = state;
                            j.exit_code = code;
                            j.finished_at_ms = Some(now_ms());
                        });

                        if !success {
                            if overall_fail_code.is_none() {
                                overall_fail_code = code.or(Some(1));
                            }
                            if spec.fail_fast {
                                abort_all = true;
                                // Mark remaining iterations in this stage cancelled
                                for rem_iter in iter..=max_rep {
                                    for rem_spec in &stage_specs {
                                        if rem_iter <= rem_spec.repeat {
                                            let rem_idx =
                                                job_index_map[&(rem_spec.job_num, rem_iter)];
                                            hub.update_job(rem_idx, |j| {
                                                if j.state == JobState::Pending {
                                                    j.state = JobState::Cancelled;
                                                }
                                            });
                                        }
                                    }
                                }
                                break 'seq_loop;
                            }
                        }
                    }
                }
            }
            ExecOrder::Parallel => {
                // Concurrency cap shared across stage
                let cap = stage_specs
                    .iter()
                    .filter_map(|s| s.jobs_cap)
                    .next_back()
                    .unwrap_or(usize::MAX);
                let sem = Arc::new(Semaphore::new(cap));
                let ff_triggered = Arc::new(AtomicBool::new(false));
                let first_err: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None));

                std::thread::scope(|scope| {
                    for spec in &stage_specs {
                        for iter in 1..=spec.repeat {
                            let idx = job_index_map[&(spec.job_num, iter)];
                            let guard = sem.acquire();
                            if hub.ctrl.is_cancelled()
                                || (spec.fail_fast && ff_triggered.load(Ordering::SeqCst))
                            {
                                drop(guard);
                                hub.update_job(idx, |j| j.state = JobState::Cancelled);
                                continue;
                            }

                            let hub_c = hub.clone();
                            let sink_c = shared_sink.clone();
                            let cwd_c = cwd.clone();
                            let ff_c = ff_triggered.clone();
                            let err_c = first_err.clone();
                            let sem_c = sem.clone();

                            scope.spawn(move || {
                                let _guard = guard;
                                let _ = &sem_c;
                                if hub_c.ctrl.is_cancelled()
                                    || (spec.fail_fast && ff_c.load(Ordering::SeqCst))
                                {
                                    hub_c.update_job(idx, |j| j.state = JobState::Cancelled);
                                    return;
                                }

                                let (log_path, prefix) = {
                                    let jf = hub_c.jobs_file.lock().unwrap();
                                    (
                                        jf.jobs[idx].log_path.clone(),
                                        format!("{} ", jf.jobs[idx].label),
                                    )
                                };
                                hub_c.update_job(idx, |j| {
                                    j.state = JobState::Running;
                                    j.started_at_ms = Some(now_ms());
                                });

                                let res = run_child_streaming(
                                    &spec.target,
                                    &cwd_c,
                                    &BTreeMap::new(),
                                    non_interactive,
                                    &log_path,
                                    &prefix,
                                    &sink_c,
                                    &hub_c.ctrl,
                                    || hub_c.notify_clients(false),
                                );

                                let (success, code) = match res {
                                    Ok(r) => (r.success && !hub_c.ctrl.is_cancelled(), r.exit_code),
                                    Err(e) => {
                                        let _ =
                                            fs::write(&log_path, format!("Launch error: {}\n", e));
                                        sink_c.write_line_prefixed(
                                            &prefix,
                                            format!("Launch error: {}", e).as_bytes(),
                                            non_interactive,
                                        );
                                        (false, Some(1))
                                    }
                                };

                                hub_c.record_agg_iteration(
                                    &spec.slug,
                                    iter,
                                    spec.job_num,
                                    log_path,
                                );

                                let state = if hub_c.ctrl.is_cancelled() && !success {
                                    JobState::Cancelled
                                } else if success {
                                    JobState::Succeeded
                                } else {
                                    JobState::Failed
                                };
                                hub_c.update_job(idx, |j| {
                                    j.state = state;
                                    j.exit_code = code;
                                    j.finished_at_ms = Some(now_ms());
                                });

                                if !success {
                                    let mut fe = err_c.lock().unwrap();
                                    if fe.is_none() {
                                        *fe = code.or(Some(1));
                                    }
                                    if spec.fail_fast {
                                        ff_c.store(true, Ordering::SeqCst);
                                    }
                                }
                            });
                        }
                    }
                });

                if let Some(code) = *first_err.lock().unwrap()
                    && overall_fail_code.is_none()
                {
                    overall_fail_code = Some(code);
                }
            }
        }
    }

    if hub.ctrl.is_cancelled() {
        130
    } else {
        overall_fail_code.unwrap_or(0)
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_ini_flow(
    plan: FlowPlan,
    global_jobs: Option<usize>,
    global_order: ExecOrder,
    global_fail_fast_override: Option<bool>,
    hub: &Arc<CoordinatorHub>,
    shared_sink: &Arc<SharedLogSink>,
    non_interactive: bool,
    rhai_eval: &mut RhaiEvaluator,
) -> i32 {
    // 1. Clean targets phase (before any CMD runs)
    for ct in &plan.clean_targets {
        if let Some(t) = plan.targets.get(ct) {
            let _ = clean_target_state_and_outputs(
                &plan.state_dir,
                &plan.canonical_ini,
                &t.name,
                &t.rundir,
                &t.outputs_raw,
                &t.inputs_raw,
            );
        }
    }

    if plan.topo_order.is_empty() {
        return 0;
    }

    let mut target_job_indices: HashMap<String, Vec<usize>> = HashMap::new();
    {
        let jf = hub.jobs_file.lock().unwrap();
        for (i, j) in jf.jobs.iter().enumerate() {
            if let Some(ref tname) = j.target {
                target_job_indices.entry(tname.clone()).or_default().push(i);
            }
        }
    }

    let cap = if global_order == ExecOrder::Sequential {
        1
    } else {
        global_jobs.unwrap_or(usize::MAX)
    };
    let sem = Arc::new(Semaphore::new(cap));

    let completed_meta: Arc<Mutex<BTreeMap<String, TargetMetadata>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    let dep_gens: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let flow_aborted = Arc::new(AtomicBool::new(false));
    let first_error: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None));
    let rhai_mtx = Arc::new(Mutex::new(rhai_eval));
    let shell_bin = active_shell();

    // Track remaining unfinished target count
    let total_targets = plan.topo_order.len();
    let finished_targets: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
    let done_cvar = Arc::new(Condvar::new());
    let started_targets: Mutex<HashSet<String>> = Mutex::new(HashSet::new());

    let cli_fail_fast_all = global_fail_fast_override == Some(true);
    let plan_targets = &plan.targets;

    std::thread::scope(|scope| {
        loop {
            if hub.ctrl.is_cancelled() {
                flow_aborted.store(true, Ordering::SeqCst);
            }

            // Pick next ready target in topo_order
            let next_ready = {
                let fin = finished_targets.lock().unwrap();
                if fin.len() >= total_targets {
                    break;
                }
                let mut started = started_targets.lock().unwrap();
                let mut chosen = None;
                for name in &plan.topo_order {
                    if started.contains(name) {
                        continue;
                    }
                    let t = &plan_targets[name];
                    if global_order == ExecOrder::Sequential {
                        // In sequential mode, only launch if all earlier targets in topo_order are finished
                        let prev_all_done = plan
                            .topo_order
                            .iter()
                            .take_while(|n| *n != name)
                            .all(|n| fin.contains(n));
                        if prev_all_done {
                            started.insert(name.clone());
                            chosen = Some(name.clone());
                            break;
                        }
                    } else if t.deps.iter().all(|d| fin.contains(d)) {
                        started.insert(name.clone());
                        chosen = Some(name.clone());
                        break;
                    }
                }
                chosen
            };

            let Some(target_name) = next_ready else {
                // Wait for any running target to finish
                let mut fin = finished_targets.lock().unwrap();
                while fin.len() < total_targets {
                    let any_new = {
                        let started = started_targets.lock().unwrap();
                        plan.topo_order.iter().any(|name| {
                            !started.contains(name)
                                && if global_order == ExecOrder::Sequential {
                                    plan.topo_order
                                        .iter()
                                        .take_while(|n| *n != name)
                                        .all(|n| fin.contains(n))
                                } else {
                                    plan_targets[name].deps.iter().all(|d| fin.contains(d))
                                }
                        })
                    };
                    if any_new {
                        break;
                    }
                    fin = done_cvar.wait(fin).unwrap();
                }
                continue;
            };

            let target = &plan_targets[&target_name];
            let job_idxs = target_job_indices[&target_name].clone();

            let hub_c = hub.clone();
            let sink_c = shared_sink.clone();
            let sem_c = sem.clone();
            let meta_map_c = completed_meta.clone();
            let dep_gens_c = dep_gens.clone();
            let aborted_c = flow_aborted.clone();
            let err_c = first_error.clone();
            let rhai_c = rhai_mtx.clone();
            let fin_c = finished_targets.clone();
            let cvar_c = done_cvar.clone();
            let state_dir_c = plan.state_dir.clone();
            let canon_ini_c = plan.canonical_ini.clone();
            let shell_c = shell_bin.clone();

            let run_target_fn = move || {
                let mut meta = target.initial_metadata.clone();
                let mut gen_id_opt: Option<String> = None;

                // Helper to finalize all job entries for this target when not executing iterations
                let mark_all_jobs = |state: JobState, code: Option<i32>| {
                    for &idx in &job_idxs {
                        hub_c.update_job(idx, |j| {
                            j.state = state;
                            j.exit_code = code;
                        });
                    }
                };

                // Check cancellation / global fail-fast abort
                if hub_c.ctrl.is_cancelled()
                    || (cli_fail_fast_all && aborted_c.load(Ordering::SeqCst))
                {
                    meta.state = JobState::Cancelled;
                    mark_all_jobs(JobState::Cancelled, None);
                } else {
                    // Check dependency states
                    let (dep_failed_or_blocked, dep_skipped, dep_closure_meta, current_dep_gens) = {
                        let mm = meta_map_c.lock().unwrap();
                        let dg = dep_gens_c.lock().unwrap();
                        let mut fail_blk = false;
                        let mut skipped = false;
                        let mut closure = BTreeMap::new();
                        let mut dgens = BTreeMap::new();
                        for dep_name in &target.deps {
                            if let Some(dm) = mm.get(dep_name) {
                                closure.insert(dep_name.clone(), dm.clone());
                                match dm.state {
                                    JobState::Failed | JobState::Blocked | JobState::Cancelled => {
                                        fail_blk = true;
                                    }
                                    JobState::Skipped => {
                                        skipped = true;
                                    }
                                    _ => {}
                                }
                            }
                            if let Some(g) = dg.get(dep_name) {
                                dgens.insert(dep_name.clone(), g.clone());
                            }
                        }
                        // Also include full transitive closure from mm for deps
                        for (k, v) in mm.iter() {
                            if target.deps.contains(k) {
                                closure.insert(k.clone(), v.clone());
                            }
                        }
                        // Include all completed deps in closure (Section 5: "Completed dependency closure")
                        collect_dep_closure(target, plan_targets, &mm, &mut closure);
                        (fail_blk, skipped, closure, dgens)
                    };

                    if dep_failed_or_blocked {
                        meta.state = JobState::Blocked;
                        mark_all_jobs(JobState::Blocked, None);
                    } else if dep_skipped && !target.has_explicit_if {
                        meta.state = JobState::Skipped;
                        meta.skip_count = target.repeat;
                        gen_id_opt = Some("skipped".to_string());
                        mark_all_jobs(JobState::Skipped, None);
                    } else {
                        // Evaluate IF condition
                        let cond_res = {
                            let guard = begin_target_run(&state_dir_c, &canon_ini_c, &target.name);
                            match guard {
                                Err(e) => {
                                    Err((format!("State directory error: {}", e), Some(1), None))
                                }
                                Ok(g) => {
                                    // If script predicate, rundir must exist
                                    let is_script_pred =
                                        crate::expr::parse_script_prefix(target.if_expr.trim())
                                            .is_some();
                                    if is_script_pred && !target.rundir.is_dir() {
                                        Err((
                                            format!(
                                                "RUNDIR '{}' does not exist",
                                                target.rundir.display()
                                            ),
                                            Some(1),
                                            Some(g),
                                        ))
                                    } else {
                                        let ctx_path = g.run_dir.join("context.json");
                                        let pred_log = g.run_dir.join("predicate.log");
                                        let mut rhai = rhai_c.lock().unwrap();
                                        match rhai.eval_condition(
                                            &target.if_expr,
                                            &dep_closure_meta,
                                            &meta,
                                            &target.vars,
                                            &target.rundir,
                                            &target.name,
                                            &ctx_path,
                                            &pred_log,
                                        ) {
                                            Ok(outcome) => Ok((outcome, g)),
                                            Err(ce) => {
                                                Err((ce.message, ce.exit_code.or(Some(1)), Some(g)))
                                            }
                                        }
                                    }
                                }
                            }
                        };

                        match cond_res {
                            Err((msg, code, _guard)) => {
                                meta.state = JobState::Failed;
                                meta.success = false;
                                meta.status_code = code;
                                let prefix = format!(
                                    "[{}:1] ",
                                    hub_c.jobs_file.lock().unwrap().jobs[job_idxs[0]].job_num
                                );
                                let log_p = hub_c.jobs_file.lock().unwrap().jobs[job_idxs[0]]
                                    .log_path
                                    .clone();
                                let _ = fs::write(&log_p, format!("IF condition error: {}\n", msg));
                                sink_c.write_line_prefixed(
                                    &prefix,
                                    format!("IF condition error: {}", msg).as_bytes(),
                                    non_interactive,
                                );
                                mark_all_jobs(JobState::Failed, code);
                                let mut fe = err_c.lock().unwrap();
                                if fe.is_none() {
                                    *fe = code;
                                }
                                if cli_fail_fast_all {
                                    aborted_c.store(true, Ordering::SeqCst);
                                }
                            }
                            Ok((ConditionOutcome::Skip, _guard)) => {
                                meta.state = JobState::Skipped;
                                meta.skip_count = target.repeat;
                                meta.success = false;
                                gen_id_opt = Some("skipped".to_string());
                                mark_all_jobs(JobState::Skipped, None);
                            }
                            Ok((ConditionOutcome::Run, guard)) => {
                                let config_digest = compute_config_digest(
                                    &target.cmd_raw,
                                    &target.rundir,
                                    &target.outputs_raw,
                                    target.repeat,
                                    target.fail_fast,
                                    &target.if_expr,
                                    &target.vars,
                                    &shell_c,
                                );

                                let cache_hit = if target.cache {
                                    validate_cache_hit(
                                        &state_dir_c,
                                        &canon_ini_c,
                                        &target.name,
                                        &target.rundir,
                                        &config_digest,
                                        &target.effective_inputs_resolved,
                                        &target.outputs_raw,
                                        &current_dep_gens,
                                    )
                                } else {
                                    None
                                };

                                if let Some(cached) = cache_hit {
                                    meta = cached.metadata.clone();
                                    meta.state = JobState::Cached;
                                    meta.cache_count = target.repeat;
                                    meta.skip_count = 0;
                                    meta.unstarted_iterations = 0;
                                    meta.success = true;
                                    gen_id_opt = Some(cached.generation_id);

                                    for (k, &idx) in job_idxs.iter().enumerate() {
                                        let iter_code = meta
                                            .iterations
                                            .get(k)
                                            .and_then(|im| im.status_code)
                                            .or(meta.status_code);
                                        let iter_out = meta
                                            .iterations
                                            .get(k)
                                            .map(|im| im.command_output.as_str())
                                            .unwrap_or("");
                                        let (log_path, job_num, iter) = {
                                            let jf = hub_c.jobs_file.lock().unwrap();
                                            (
                                                jf.jobs[idx].log_path.clone(),
                                                jf.jobs[idx].job_num,
                                                jf.jobs[idx].iteration,
                                            )
                                        };
                                        let _ = fs::write(&log_path, iter_out.as_bytes());
                                        hub_c.record_agg_iteration(
                                            &target.slug,
                                            iter,
                                            job_num,
                                            log_path,
                                        );
                                        hub_c.update_job(idx, |j| {
                                            j.state = JobState::Cached;
                                            j.exit_code = iter_code;
                                        });
                                    }
                                } else if !target.rundir.is_dir() {
                                    let msg = format!(
                                        "RUNDIR '{}' does not exist",
                                        target.rundir.display()
                                    );
                                    meta.state = JobState::Failed;
                                    meta.success = false;
                                    meta.status_code = Some(1);
                                    let (log_p, prefix) = {
                                        let jf = hub_c.jobs_file.lock().unwrap();
                                        (
                                            jf.jobs[job_idxs[0]].log_path.clone(),
                                            format!("{} ", jf.jobs[job_idxs[0]].label),
                                        )
                                    };
                                    let _ = fs::write(&log_p, format!("{}\n", msg));
                                    sink_c.write_line_prefixed(
                                        &prefix,
                                        msg.as_bytes(),
                                        non_interactive,
                                    );
                                    mark_all_jobs(JobState::Failed, Some(1));
                                    let mut fe = err_c.lock().unwrap();
                                    if fe.is_none() {
                                        *fe = Some(1);
                                    }
                                    if cli_fail_fast_all {
                                        aborted_c.store(true, Ordering::SeqCst);
                                    }
                                } else {
                                    // Execute iterations!
                                    let iter_results: Mutex<BTreeMap<usize, IterationMetadata>> =
                                        Mutex::new(BTreeMap::new());
                                    let target_ff_stop = AtomicBool::new(false);
                                    let launch_err = AtomicBool::new(false);

                                    std::thread::scope(|iter_scope| {
                                        for (k, &idx) in job_idxs.iter().enumerate() {
                                            let iter = k + 1;
                                            let perm = if target.order == ExecOrder::Sequential {
                                                None
                                            } else {
                                                Some(sem_c.acquire())
                                            };
                                            if hub_c.ctrl.is_cancelled()
                                                || (target.fail_fast
                                                    && target_ff_stop.load(Ordering::SeqCst))
                                            {
                                                drop(perm);
                                                hub_c.update_job(idx, |j| {
                                                    j.state = JobState::Cancelled
                                                });
                                                continue;
                                            }

                                            if target.order == ExecOrder::Sequential {
                                                let _perm = sem_c.acquire();
                                                run_one_ini_iteration(
                                                    target,
                                                    iter,
                                                    idx,
                                                    non_interactive,
                                                    &hub_c,
                                                    &sink_c,
                                                    &guard.run_dir,
                                                    &iter_results,
                                                    &target_ff_stop,
                                                    &launch_err,
                                                );
                                            } else {
                                                let hub_i = hub_c.clone();
                                                let sink_i = sink_c.clone();
                                                let iter_res_ref = &iter_results;
                                                let ff_stop_ref = &target_ff_stop;
                                                let launch_err_ref = &launch_err;
                                                let guard_dir = &guard.run_dir;
                                                iter_scope.spawn(move || {
                                                    let _perm = perm;
                                                    run_one_ini_iteration(
                                                        target,
                                                        iter,
                                                        idx,
                                                        non_interactive,
                                                        &hub_i,
                                                        &sink_i,
                                                        guard_dir,
                                                        iter_res_ref,
                                                        ff_stop_ref,
                                                        launch_err_ref,
                                                    );
                                                });
                                            }
                                        }
                                    });

                                    let map = iter_results.into_inner().unwrap();
                                    let executed = map.len();
                                    let mut sc = 0usize;
                                    let mut fc = 0usize;
                                    let mut first_nz: Option<i32> = None;
                                    let mut concat_out = String::new();
                                    let mut iters_vec = Vec::with_capacity(executed);

                                    for (_it, im) in map {
                                        if im.success {
                                            sc += 1;
                                        } else {
                                            fc += 1;
                                            if first_nz.is_none() {
                                                first_nz = im.status_code;
                                            }
                                        }
                                        concat_out.push_str(&im.command_output);
                                        iters_vec.push(im);
                                    }

                                    let cancelled = hub_c.ctrl.is_cancelled();
                                    let l_err = launch_err.load(Ordering::SeqCst);
                                    let policy_success = if cancelled || l_err {
                                        false
                                    } else if target.fail_fast {
                                        fc == 0 && executed == target.repeat
                                    } else {
                                        true
                                    };

                                    meta.success_count = sc;
                                    meta.fail_count = fc;
                                    meta.skip_count = 0;
                                    meta.cache_count = 0;
                                    meta.unstarted_iterations =
                                        target.repeat.saturating_sub(executed);
                                    meta.success = policy_success;
                                    meta.status_code = if first_nz.is_some() {
                                        first_nz
                                    } else if executed > 0 {
                                        Some(0)
                                    } else {
                                        None
                                    };
                                    meta.command_output = concat_out;
                                    meta.iterations = iters_vec;
                                    meta.state = if cancelled && !policy_success {
                                        JobState::Cancelled
                                    } else if policy_success {
                                        JobState::Succeeded
                                    } else {
                                        JobState::Failed
                                    };

                                    if !policy_success {
                                        let mut fe = err_c.lock().unwrap();
                                        if fe.is_none() {
                                            *fe = meta.status_code.or(Some(1));
                                        }
                                        if cli_fail_fast_all {
                                            aborted_c.store(true, Ordering::SeqCst);
                                        }
                                    }

                                    // Never write a success cache entry if cancelled or failed
                                    if policy_success && !cancelled {
                                        let (input_digest, stat_cache) = compute_input_digest(
                                            &target.rundir,
                                            &target.effective_inputs_resolved,
                                            None,
                                        );
                                        let rec = PublishedTargetRecord {
                                            target_name: target.name.clone(),
                                            generation_id: guard.generation_id.clone(),
                                            config_digest,
                                            input_digest,
                                            dep_generations: current_dep_gens,
                                            outputs: target.outputs_raw.clone(),
                                            uses_default_marker: target.outputs_raw.is_empty(),
                                            metadata: meta.clone(),
                                            stat_cache,
                                            published_at_ms: now_ms(),
                                        };
                                        let _ = publish_target_record(
                                            &state_dir_c,
                                            &canon_ini_c,
                                            &guard,
                                            &rec,
                                        );
                                        gen_id_opt = Some(guard.generation_id.clone());
                                    }
                                }
                            }
                        }
                    }
                }

                {
                    let mut mm = meta_map_c.lock().unwrap();
                    mm.insert(target.name.clone(), meta);
                }
                if let Some(gid) = gen_id_opt {
                    let mut dg = dep_gens_c.lock().unwrap();
                    dg.insert(target.name.clone(), gid);
                }
                {
                    let mut fin = fin_c.lock().unwrap();
                    fin.insert(target.name.clone());
                }
                cvar_c.notify_all();
            };

            if global_order == ExecOrder::Sequential {
                run_target_fn();
            } else {
                scope.spawn(run_target_fn);
            }
        }
    });

    if hub.ctrl.is_cancelled() {
        130
    } else {
        first_error.lock().unwrap().unwrap_or(0)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_one_ini_iteration(
    target: &PlannedTarget,
    iter: usize,
    idx: usize,
    non_interactive: bool,
    hub: &Arc<CoordinatorHub>,
    sink: &Arc<SharedLogSink>,
    guard_dir: &Path,
    iter_results: &Mutex<BTreeMap<usize, IterationMetadata>>,
    target_ff_stop: &AtomicBool,
    launch_err: &AtomicBool,
) {
    if hub.ctrl.is_cancelled() || (target.fail_fast && target_ff_stop.load(Ordering::SeqCst)) {
        hub.update_job(idx, |j| j.state = JobState::Cancelled);
        return;
    }

    let (log_path, prefix, job_num) = {
        let jf = hub.jobs_file.lock().unwrap();
        (
            jf.jobs[idx].log_path.clone(),
            format!("{} ", jf.jobs[idx].label),
            jf.jobs[idx].job_num,
        )
    };

    let mut envs = target.vars.clone();
    envs.insert("HAXRUN_TARGET".to_string(), target.name.clone());
    envs.insert("HAXRUN_ITERATION".to_string(), iter.to_string());
    envs.insert("HAXRUN_TOTAL".to_string(), target.repeat.to_string());

    hub.update_job(idx, |j| {
        j.state = JobState::Running;
        j.started_at_ms = Some(now_ms());
    });

    let spawn_target = SpawnTarget::Shell {
        cmd: target.cmd_raw.clone(),
    };
    let res = run_child_streaming(
        &spawn_target,
        &target.rundir,
        &envs,
        non_interactive,
        &log_path,
        &prefix,
        sink,
        &hub.ctrl,
        || hub.notify_clients(false),
    );

    let (cmd_ok, code, out_str) = match res {
        Ok(r) => (
            r.success && !hub.ctrl.is_cancelled(),
            r.exit_code,
            r.truncated_output,
        ),
        Err(e) => {
            launch_err.store(true, Ordering::SeqCst);
            let msg = format!("Launch error: {}\n", e);
            let _ = fs::write(&log_path, &msg);
            sink.write_line_prefixed(&prefix, msg.trim_end().as_bytes(), non_interactive);
            (false, Some(1), msg)
        }
    };

    hub.record_agg_iteration(&target.slug, iter, job_num, log_path.clone());

    let iter_meta = IterationMetadata {
        iteration: iter,
        success: cmd_ok,
        status_code: code,
        command_output: out_str.clone(),
    };
    let _ = write_iteration_state(guard_dir, iter, out_str.as_bytes(), &iter_meta);

    {
        let mut map = iter_results.lock().unwrap();
        map.insert(iter, iter_meta);
    }

    let j_state = if hub.ctrl.is_cancelled() && !cmd_ok {
        JobState::Cancelled
    } else if cmd_ok {
        JobState::Succeeded
    } else {
        JobState::Failed
    };
    hub.update_job(idx, |j| {
        j.state = j_state;
        j.exit_code = code;
        j.finished_at_ms = Some(now_ms());
    });

    if !cmd_ok && target.fail_fast {
        target_ff_stop.store(true, Ordering::SeqCst);
    }
}

fn collect_dep_closure(
    target: &PlannedTarget,
    all_targets: &HashMap<String, PlannedTarget>,
    completed: &BTreeMap<String, TargetMetadata>,
    out: &mut BTreeMap<String, TargetMetadata>,
) {
    for dep in &target.deps {
        if let Some(dm) = completed.get(dep)
            && !out.contains_key(dep)
        {
            out.insert(dep.clone(), dm.clone());
        }
        if let Some(dt) = all_targets.get(dep) {
            collect_dep_closure(dt, all_targets, completed, out);
        }
    }
}

static FG_CTRL: Mutex<Option<Arc<ProcessControl>>> = Mutex::new(None);

extern "C" fn fg_sigint_handler(_sig: libc::c_int) {
    if let Ok(guard) = FG_CTRL.try_lock()
        && let Some(ref ctrl) = *guard
    {
        ctrl.cancel_all();
    }
}

fn install_fg_sigint_handler(ctrl: Arc<ProcessControl>) {
    if let Ok(mut guard) = FG_CTRL.lock() {
        *guard = Some(ctrl);
    }
    unsafe {
        libc::signal(libc::SIGINT, fg_sigint_handler as *const () as usize);
    }
}

fn print_plain_summary(results: &ResultsFile, non_interactive: bool) {
    let use_color = !non_interactive && term_supports_color();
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

    println!(
        "{} | Completed {} runs ({}): {}",
        status_tag, results.ran_jobs, results.execution_mode, status_label
    );
    println!("{} | Logs: {}", info_tag, results.log_dir.display());
    println!(
        "{} | Session runtime: {}",
        info_tag,
        crate::util::format_human_seconds(results.wall_time_ms)
    );
}
