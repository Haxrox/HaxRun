mod cache;
mod cli;
mod coordinator;
mod dag;
mod expr;
mod ini;
mod process;
mod slug;
mod template;
mod terminal;
mod tui;
mod types;
mod util;

use cli::{RunMode, parse_cli, rendered_help_text};
use coordinator::{PreparedExecution, prepare_execution, run_coordinator};
use expr::RhaiEvaluator;
use ini::IniDocument;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::io::{FromRawFd, IntoRawFd};
use std::path::PathBuf;
use template::target_exists_in_ini;
use terminal::{clean_completed_logs, resolve_terminal_identity};
use tui::run_tui_dashboard;
use util::normalize_lexical;

fn main() {
    let args: Vec<OsString> = std::env::args_os().collect();
    let cfg = match parse_cli(&args, target_exists_in_ini) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {}", e);
            std::process::exit(2);
        }
    };

    match &cfg.mode {
        RunMode::Help => {
            println!("{}", rendered_help_text());
            return;
        }
        RunMode::Version => {
            println!("haxrun {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        _ => {}
    }

    let term_id = resolve_terminal_identity();

    if cfg.clean_logs {
        if let Err(e) = clean_completed_logs(&cfg.log_dir, &term_id.key) {
            eprintln!("Warning: failed to clean logs: {}", e);
        }
        if matches!(cfg.mode, RunMode::CleanLogsOnly) {
            return;
        }
    }

    if matches!(cfg.mode, RunMode::Show) {
        if let Err(e) = run_tui_dashboard(&term_id, None) {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
        return;
    }

    // Handle --clean-all in INI flow mode
    if let RunMode::IniFlow {
        ini_path,
        clean_all: true,
        selections,
        ..
    } = &cfg.mode
    {
        if !ini_path.exists() {
            eprintln!("Error: INI file '{}' does not exist", ini_path.display());
            std::process::exit(1);
        }
        let canon = match std::fs::canonicalize(ini_path) {
            Ok(p) => p,
            Err(e) => {
                eprintln!(
                    "Error: failed to canonicalize INI path '{}': {}",
                    ini_path.display(),
                    e
                );
                std::process::exit(1);
            }
        };
        if let Err(e) = IniDocument::parse_file(&canon) {
            eprintln!("Error: {}", e);
            std::process::exit(1);
        }
        let ini_dir = canon.parent().unwrap_or_else(|| std::path::Path::new("."));
        let state_dir = match cfg.state_dir {
            Some(ref p) => {
                if p.is_absolute() {
                    normalize_lexical(p)
                } else {
                    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                    normalize_lexical(&cwd.join(p))
                }
            }
            None => ini_dir.join(".haxrun-tmp").join("state"),
        };
        if let Err(e) = cache::clean_all_flow_metadata(&state_dir, &canon) {
            eprintln!("Error: failed to clean metadata: {}", e);
            std::process::exit(1);
        }
        if selections.is_empty() {
            return;
        }
    }

    if let Some(ref notice) = cfg.fallback_notice {
        eprintln!("{}", notice);
    }

    // Preflight validation BEFORE detaching or running anything
    let mut rhai_eval = RhaiEvaluator::new();
    let prepared = match prepare_execution(&cfg, &mut rhai_eval) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Preflight error: {}", e);
            std::process::exit(1);
        }
    };

    // If INI flow has only -c clean targets and no run targets, execute clean and exit
    if let PreparedExecution::IniFlow { ref plan, .. } = prepared
        && plan.topo_order.is_empty()
    {
        for ct in &plan.clean_targets {
            if let Some(t) = plan.targets.get(ct)
                && let Err(e) = cache::clean_target_state_and_outputs(
                    &plan.state_dir,
                    &plan.canonical_ini,
                    &t.name,
                    &t.rundir,
                    &t.outputs_raw,
                    &t.inputs_raw,
                )
            {
                eprintln!("Error cleaning '{}': {}", ct, e);
                std::process::exit(1);
            }
        }
        return;
    }

    let stdout_is_tty = unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 };
    let use_dashboard = !cfg.no_ui && !cfg.non_interactive && stdout_is_tty;

    if !use_dashboard {
        let code = run_coordinator(&cfg, prepared, &term_id, false, None, &mut rhai_eval);
        std::process::exit(code);
    }

    // Dashboard mode: fork detached coordinator and attach TUI
    let mut fds = [0i32; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        eprintln!("Failed to create pipe for coordinator");
        std::process::exit(1);
    }

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        eprintln!("Failed to fork coordinator process");
        std::process::exit(1);
    }

    if pid == 0 {
        // Detached coordinator child
        unsafe {
            libc::close(fds[0]);
            libc::setsid();
            if let Ok(devnull) = OpenOptions::new().read(true).write(true).open("/dev/null") {
                let dn_fd = devnull.into_raw_fd();
                libc::dup2(dn_fd, libc::STDIN_FILENO);
                libc::dup2(dn_fd, libc::STDOUT_FILENO);
                libc::dup2(dn_fd, libc::STDERR_FILENO);
                if dn_fd > 2 {
                    libc::close(dn_fd);
                }
            }
        }
        let code = run_coordinator(&cfg, prepared, &term_id, true, Some(fds[1]), &mut rhai_eval);
        std::process::exit(code);
    }

    // Foreground TUI parent
    unsafe {
        libc::close(fds[1]);
    }
    let mut pipe_read = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let mut msg = String::new();
    let _ = pipe_read.read_to_string(&mut msg);

    let line = msg.lines().next().unwrap_or("");
    if let Some(session_str) = line.strip_prefix("OK:") {
        let session_dir = PathBuf::from(session_str);
        if let Err(e) = run_tui_dashboard(&term_id, Some(&session_dir)) {
            eprintln!("Dashboard error: {}", e);
            std::process::exit(1);
        }
    } else if let Some(err_str) = line.strip_prefix("ERR:") {
        eprintln!("Coordinator error: {}", err_str);
        std::process::exit(1);
    } else {
        eprintln!("Coordinator failed to initialize");
        std::process::exit(1);
    }
}
