use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecOrder {
    Parallel,
    Sequential,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IniAction {
    Run,
    Clean,
    Both,
}

#[derive(Debug, Clone)]
pub struct ScopedState {
    pub repeat: usize,
    pub order: ExecOrder,
    pub fail_fast: Option<bool>,
    pub jobs: Option<usize>,
}

impl Default for ScopedState {
    fn default() -> Self {
        Self {
            repeat: 1,
            order: ExecOrder::Parallel,
            fail_fast: None,
            jobs: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ShellCmdSpec {
    pub cmd: String,
    pub repeat: usize,
    pub order: ExecOrder,
    pub fail_fast: bool,
    pub jobs: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct LiteralCmdSpec {
    pub exe: OsString,
    pub args: Vec<OsString>,
    pub repeat: usize,
    pub order: ExecOrder,
    pub fail_fast: bool,
    pub jobs: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct TargetSelection {
    pub target: String,
    pub action: IniAction,
    pub repeat_override: Option<usize>,
    pub order: ExecOrder,
    pub fail_fast_override: Option<bool>,
}

#[derive(Debug, Clone)]
pub enum RunMode {
    Help,
    Version,
    Show,
    CleanLogsOnly,
    Literal(LiteralCmdSpec),
    ShellCmds(Vec<ShellCmdSpec>),
    IniFlow {
        ini_path: PathBuf,
        clean_all: bool,
        selections: Vec<TargetSelection>,
        /// Last scoped `-j` / order / fail_fast settings for global flow fallback
        global_jobs: Option<usize>,
        global_order: ExecOrder,
        global_fail_fast_override: Option<bool>,
    },
}

#[derive(Debug, Clone)]
pub struct CliConfig {
    pub mode: RunMode,
    pub no_ui: bool,
    pub non_interactive: bool,
    pub session_name: String,
    pub log_dir: PathBuf,
    pub state_dir: Option<PathBuf>,
    pub clean_logs: bool,
    pub invoking_cmd: String,
    pub fallback_notice: Option<String>,
}

pub fn format_invoking_cmd(args: &[OsString]) -> String {
    if args.is_empty() {
        return String::new();
    }
    args.iter()
        .map(|a| {
            let s = a.to_string_lossy();
            if s.is_empty()
                || s.chars()
                    .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '$'))
            {
                let escaped = s.replace('\'', "'\\''");
                format!("'{}'", escaped)
            } else {
                s.into_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn help_text() -> String {
    format!(
        r#"haxrun {}
Fast, lightweight local build/test runner and TUI dashboard

Usage:
  haxrun [OPTIONS] [TARGET]...
  haxrun [OPTIONS] -- <COMMAND> [ARG]...
  haxrun [OPTIONS] --cmd <CMD>...
  haxrun --show

Arguments:
  [TARGET]...                 INI targets to run (default action)

Execution options:
  -n, --repeat <N>            Repeat following commands or targets N times [default: 1]
  -cmd, --cmd <CMD>           Run a shell command; may be specified more than once
      --parallel              Run subsequent commands and targets concurrently [default]
      --sequential            Run subsequent commands and targets one at a time
      --fail-fast[=<BOOL>]    Stop launching queued jobs after a failure
  -j, --jobs <J>              Limit concurrent jobs in parallel stages

INI options:
  -f, --file <PATH>           Use an INI flow file [default: ./haxrun.ini]
  -c, --clean <TARGET>...     Clean target metadata and declared outputs
  -r, --run <TARGET>...       Run targets (default action)
  -b, --both <TARGET>...      Clean then run targets
      --clean-all             Clear recorded target metadata for this INI file

Terminal and log options:
      --no-ui, --no-tui        Run in the foreground without the dashboard
  -ni, --non-interactive      Use plain output with ANSI colors disabled
      --show                  Reopen the dashboard for this terminal
  -name, --name <NAME>         Set the session name prefix [default: haxrun]
      --log-dir <DIR>          Set the session log directory [default: .haxrun-tmp/logs]
      --state-dir <DIR>        Set the cache directory [default: .haxrun-tmp/state beside INI]
      --clean-logs             Remove completed, inactive session log directories

Other options:
  -h, --help                  Print help
  -V, --version               Print version

Examples:
  haxrun -- cargo test
  haxrun --cmd "cargo fmt --check" --cmd "cargo test"
  haxrun -f haxrun.ini --sequential build test"#,
        env!("CARGO_PKG_VERSION")
    )
}

pub fn rendered_help_text() -> String {
    let help = help_text();
    if !crate::util::term_supports_color() {
        return help;
    }

    let mut rendered = String::with_capacity(help.len() + 128);
    for (index, line) in help.lines().enumerate() {
        if index == 0 {
            rendered.push_str("\x1b[1;32m");
            rendered.push_str(line);
            rendered.push_str("\x1b[0m");
        } else if !line.starts_with(' ') && line.ends_with(':') {
            rendered.push_str("\x1b[1;36m");
            rendered.push_str(line);
            rendered.push_str("\x1b[0m");
        } else if let Some(option_row) = line.strip_prefix("  ") {
            if let Some((option, description)) = option_row.split_once("  ") {
                rendered.push_str("  \x1b[1;32m");
                rendered.push_str(option);
                rendered.push_str("\x1b[0m  ");
                rendered.push_str(description);
            } else {
                rendered.push_str(line);
            }
        } else {
            rendered.push_str(line);
        }
        rendered.push('\n');
    }
    rendered
}

fn parse_positive_usize(val: &str, flag: &str) -> Result<usize, String> {
    let n: usize = val
        .parse()
        .map_err(|_| format!("Invalid integer for {}: '{}'", flag, val))?;
    if n == 0 {
        return Err(format!("{} requires an integer >= 1 (got 0)", flag));
    }
    Ok(n)
}

fn parse_bool_str(val: &str, flag: &str) -> Result<bool, String> {
    match val.to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(format!(
            "Invalid boolean value for {}: '{}' (expected true or false)",
            flag, val
        )),
    }
}

pub fn parse_cli<F>(args: &[OsString], mut target_exists: F) -> Result<CliConfig, String>
where
    F: FnMut(&Path, &str) -> Result<bool, String>,
{
    let raw_args = if args.len() > 1 { &args[1..] } else { &[] };
    let invoking_cmd = format_invoking_cmd(raw_args);

    let mut scoped = ScopedState::default();
    let mut repeat_explicit = false;
    let mut no_ui = false;
    let mut non_interactive = false;
    let mut show = false;
    let mut session_name = "haxrun".to_string();
    let mut log_dir = PathBuf::from(".haxrun-tmp/logs");
    let mut state_dir: Option<PathBuf> = None;
    let mut clean_logs = false;
    let mut ini_path = PathBuf::from("./haxrun.ini");
    let mut strict_ini = false;
    let mut clean_all = false;
    let mut ini_action = IniAction::Run;
    let mut pending_action_needs_target = false;

    let mut shell_cmds: Vec<ShellCmdSpec> = Vec::new();
    let mut target_selections: Vec<TargetSelection> = Vec::new();
    let mut literal_cmd: Option<LiteralCmdSpec> = None;
    let mut fallback_notice: Option<String> = None;

    let mut i = 0;
    while i < raw_args.len() {
        let arg_os = &raw_args[i];
        let arg = arg_os.to_string_lossy();

        if arg == "--" {
            if strict_ini || clean_all || show || !shell_cmds.is_empty() {
                return Err(
                    "Cannot combine '--' literal command mode with INI flags, --show, or --cmd"
                        .to_string(),
                );
            }
            if i + 1 >= raw_args.len() {
                return Err("Expected command after '--'".to_string());
            }
            let exe = raw_args[i + 1].clone();
            let rest = raw_args[i + 2..].to_vec();
            let fail_fast = if scoped.order == ExecOrder::Sequential {
                true
            } else {
                scoped.fail_fast.unwrap_or(false)
            };
            literal_cmd = Some(LiteralCmdSpec {
                exe,
                args: rest,
                repeat: scoped.repeat,
                order: scoped.order,
                fail_fast,
                jobs: scoped.jobs,
            });
            break;
        }

        if arg.starts_with('-') && arg != "-" {
            // Parse option
            if arg == "-h" || arg == "--help" {
                return Ok(CliConfig {
                    mode: RunMode::Help,
                    no_ui,
                    non_interactive,
                    session_name,
                    log_dir,
                    state_dir,
                    clean_logs,
                    invoking_cmd,
                    fallback_notice: None,
                });
            }
            if arg == "-V" || arg == "--version" {
                return Ok(CliConfig {
                    mode: RunMode::Version,
                    no_ui,
                    non_interactive,
                    session_name,
                    log_dir,
                    state_dir,
                    clean_logs,
                    invoking_cmd,
                    fallback_notice: None,
                });
            }
            if arg == "--show" {
                show = true;
                i += 1;
                continue;
            }
            if arg == "--no-ui" || arg == "--no-tui" {
                no_ui = true;
                i += 1;
                continue;
            }
            if arg == "--non-interactive" || arg == "-ni" {
                non_interactive = true;
                no_ui = true;
                i += 1;
                continue;
            }
            if arg == "--clean-logs" {
                clean_logs = true;
                i += 1;
                continue;
            }
            if arg == "--clean-all" {
                strict_ini = true;
                clean_all = true;
                i += 1;
                continue;
            }
            if arg == "--parallel" {
                scoped.order = ExecOrder::Parallel;
                i += 1;
                continue;
            }
            if arg == "--sequential" {
                scoped.order = ExecOrder::Sequential;
                i += 1;
                continue;
            }
            if arg == "--fail-fast" {
                scoped.fail_fast = Some(true);
                i += 1;
                continue;
            }
            if let Some(val) = arg.strip_prefix("--fail-fast=") {
                scoped.fail_fast = Some(parse_bool_str(val, "--fail-fast")?);
                i += 1;
                continue;
            }
            if arg == "-c" || arg == "--clean" {
                strict_ini = true;
                ini_action = IniAction::Clean;
                pending_action_needs_target = true;
                i += 1;
                continue;
            }
            if arg == "-r" || arg == "--run" {
                strict_ini = true;
                ini_action = IniAction::Run;
                pending_action_needs_target = true;
                i += 1;
                continue;
            }
            if arg == "-b" || arg == "--both" {
                strict_ini = true;
                ini_action = IniAction::Both;
                pending_action_needs_target = true;
                i += 1;
                continue;
            }

            // Options taking a value
            let take_val =
                |idx: &mut usize, inline: Option<&str>, flag: &str| -> Result<String, String> {
                    if let Some(v) = inline {
                        *idx += 1;
                        Ok(v.to_string())
                    } else {
                        *idx += 1;
                        if *idx >= raw_args.len() {
                            return Err(format!("Option {} requires an argument", flag));
                        }
                        let v = raw_args[*idx].to_string_lossy().into_owned();
                        *idx += 1;
                        Ok(v)
                    }
                };

            if arg == "-n"
                || arg == "--repeat"
                || arg.starts_with("--repeat=")
                || (arg.starts_with("-n") && arg.len() > 2 && arg.as_bytes()[2].is_ascii_digit())
            {
                let inline = if let Some(v) = arg.strip_prefix("--repeat=") {
                    Some(v)
                } else if arg.starts_with("-n") && arg.len() > 2 {
                    Some(&arg[2..])
                } else {
                    None
                };
                let val = take_val(&mut i, inline, "-n/--repeat")?;
                scoped.repeat = parse_positive_usize(&val, "-n/--repeat")?;
                repeat_explicit = true;
                continue;
            }

            if arg == "-j"
                || arg == "--jobs"
                || arg.starts_with("--jobs=")
                || (arg.starts_with("-j") && arg.len() > 2 && arg.as_bytes()[2].is_ascii_digit())
            {
                let inline = if let Some(v) = arg.strip_prefix("--jobs=") {
                    Some(v)
                } else if arg.starts_with("-j") && arg.len() > 2 {
                    Some(&arg[2..])
                } else {
                    None
                };
                let val = take_val(&mut i, inline, "-j/--jobs")?;
                scoped.jobs = Some(parse_positive_usize(&val, "-j/--jobs")?);
                continue;
            }

            if arg == "-cmd"
                || arg == "--cmd"
                || arg.starts_with("-cmd=")
                || arg.starts_with("--cmd=")
            {
                let inline = arg
                    .strip_prefix("--cmd=")
                    .or_else(|| arg.strip_prefix("-cmd="));
                let val = take_val(&mut i, inline, "-cmd/--cmd")?;
                if strict_ini {
                    return Err("Cannot combine -cmd/--cmd with INI flow options".to_string());
                }
                let fail_fast = if scoped.order == ExecOrder::Sequential {
                    true
                } else {
                    scoped.fail_fast.unwrap_or(false)
                };
                shell_cmds.push(ShellCmdSpec {
                    cmd: val,
                    repeat: scoped.repeat,
                    order: scoped.order,
                    fail_fast,
                    jobs: scoped.jobs,
                });
                continue;
            }

            if arg == "-name"
                || arg == "--name"
                || arg.starts_with("-name=")
                || arg.starts_with("--name=")
            {
                let inline = arg
                    .strip_prefix("--name=")
                    .or_else(|| arg.strip_prefix("-name="));
                let val = take_val(&mut i, inline, "-name/--name")?;
                if val.is_empty() || val.contains('/') || val.contains('\\') {
                    return Err(format!("Invalid session name '{}'", val));
                }
                session_name = val;
                continue;
            }

            if arg == "--log-dir" || arg.starts_with("--log-dir=") {
                let inline = arg.strip_prefix("--log-dir=");
                let val = take_val(&mut i, inline, "--log-dir")?;
                log_dir = PathBuf::from(val);
                continue;
            }

            if arg == "--state-dir" || arg.starts_with("--state-dir=") {
                let inline = arg.strip_prefix("--state-dir=");
                let val = take_val(&mut i, inline, "--state-dir")?;
                state_dir = Some(PathBuf::from(val));
                continue;
            }

            if arg == "-f" || arg == "--file" || arg.starts_with("--file=") {
                let inline = arg.strip_prefix("--file=");
                let val = take_val(&mut i, inline, "-f/--file")?;
                ini_path = PathBuf::from(val);
                strict_ini = true;
                continue;
            }

            return Err(format!("Unknown option: '{}'", arg));
        }

        // Positional argument
        if !shell_cmds.is_empty() {
            return Err(format!(
                "Cannot combine -cmd/--cmd with positional argument '{}'",
                arg
            ));
        }
        if show {
            return Err(format!(
                "Cannot combine --show with positional argument '{}'",
                arg
            ));
        }

        if strict_ini {
            pending_action_needs_target = false;
            target_selections.push(TargetSelection {
                target: arg.into_owned(),
                action: ini_action,
                repeat_override: if repeat_explicit {
                    Some(scoped.repeat)
                } else {
                    None
                },
                order: scoped.order,
                fail_fast_override: scoped.fail_fast,
            });
            i += 1;
            continue;
        }

        // Not strict INI and not --cmd: check ./haxrun.ini for first positional arg
        if ini_path.exists() {
            match target_exists(&ini_path, &arg) {
                Ok(true) => {
                    strict_ini = true;
                    target_selections.push(TargetSelection {
                        target: arg.into_owned(),
                        action: ini_action,
                        repeat_override: if repeat_explicit {
                            Some(scoped.repeat)
                        } else {
                            None
                        },
                        order: scoped.order,
                        fail_fast_override: scoped.fail_fast,
                    });
                    i += 1;
                    continue;
                }
                Ok(false) => {
                    fallback_notice = Some(format!(
                        "[HAXRUN] Info    | Target '{}' not found in ./haxrun.ini; running as command...",
                        arg
                    ));
                }
                Err(e) => {
                    // Fail fast on malformed ./haxrun.ini when resolving target
                    return Err(e);
                }
            }
        }

        // Implicit literal executable mode: arg_os is exe, all remaining args belong verbatim to exe
        let exe = raw_args[i].clone();
        let rest = raw_args[i + 1..].to_vec();
        let fail_fast = if scoped.order == ExecOrder::Sequential {
            true
        } else {
            scoped.fail_fast.unwrap_or(false)
        };
        literal_cmd = Some(LiteralCmdSpec {
            exe,
            args: rest,
            repeat: scoped.repeat,
            order: scoped.order,
            fail_fast,
            jobs: scoped.jobs,
        });
        break;
    }

    if show {
        if !shell_cmds.is_empty() || strict_ini || clean_all || literal_cmd.is_some() {
            return Err("--show cannot be combined with commands or INI flow options".to_string());
        }
        return Ok(CliConfig {
            mode: RunMode::Show,
            no_ui,
            non_interactive,
            session_name,
            log_dir,
            state_dir,
            clean_logs,
            invoking_cmd,
            fallback_notice: None,
        });
    }

    if let Some(lit) = literal_cmd {
        return Ok(CliConfig {
            mode: RunMode::Literal(lit),
            no_ui,
            non_interactive,
            session_name,
            log_dir,
            state_dir,
            clean_logs,
            invoking_cmd,
            fallback_notice,
        });
    }

    if !shell_cmds.is_empty() {
        return Ok(CliConfig {
            mode: RunMode::ShellCmds(shell_cmds),
            no_ui,
            non_interactive,
            session_name,
            log_dir,
            state_dir,
            clean_logs,
            invoking_cmd,
            fallback_notice: None,
        });
    }

    if strict_ini {
        if pending_action_needs_target {
            return Err("Expected at least one target after -c / -r / -b".to_string());
        }
        if !clean_all && target_selections.is_empty() {
            return Err("No INI targets specified".to_string());
        }
        return Ok(CliConfig {
            mode: RunMode::IniFlow {
                ini_path,
                clean_all,
                selections: target_selections,
                global_jobs: scoped.jobs,
                global_order: scoped.order,
                global_fail_fast_override: scoped.fail_fast,
            },
            no_ui,
            non_interactive,
            session_name,
            log_dir,
            state_dir,
            clean_logs,
            invoking_cmd,
            fallback_notice: None,
        });
    }

    if clean_logs {
        return Ok(CliConfig {
            mode: RunMode::CleanLogsOnly,
            no_ui,
            non_interactive,
            session_name,
            log_dir,
            state_dir,
            clean_logs,
            invoking_cmd,
            fallback_notice: None,
        });
    }

    Err(format!(
        "No command or target specified.\n\n{}",
        help_text()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os_vec(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn test_stateful_cmd_scoping() {
        let args = os_vec(&[
            "haxrun",
            "-n",
            "1",
            "-cmd",
            "echo a",
            "-n",
            "2",
            "--sequential",
            "-cmd",
            "echo b",
        ]);
        let cfg = parse_cli(&args, |_, _| Ok(false)).unwrap();
        match cfg.mode {
            RunMode::ShellCmds(cmds) => {
                assert_eq!(cmds.len(), 2);
                assert_eq!(cmds[0].repeat, 1);
                assert_eq!(cmds[0].order, ExecOrder::Parallel);
                assert!(!cmds[0].fail_fast);
                assert_eq!(cmds[1].repeat, 2);
                assert_eq!(cmds[1].order, ExecOrder::Sequential);
                assert!(cmds[1].fail_fast);
            }
            _ => panic!("expected ShellCmds"),
        }
    }

    #[test]
    fn test_reject_cmd_with_positional() {
        let args = os_vec(&["haxrun", "-cmd", "echo a", "echo", "b"]);
        assert!(parse_cli(&args, |_, _| Ok(false)).is_err());
    }

    #[test]
    fn test_ini_action_scoping() {
        let args = os_vec(&["haxrun", "-c", "t1", "-r", "t2", "-b", "t3"]);
        let cfg = parse_cli(&args, |_, _| Ok(true)).unwrap();
        match cfg.mode {
            RunMode::IniFlow { selections, .. } => {
                assert_eq!(selections.len(), 3);
                assert_eq!(selections[0].action, IniAction::Clean);
                assert_eq!(selections[1].action, IniAction::Run);
                assert_eq!(selections[2].action, IniAction::Both);
            }
            _ => panic!("expected IniFlow"),
        }
    }
}
