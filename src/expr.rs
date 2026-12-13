use crate::types::TargetMetadata;
use rhai::{AST, Dynamic, Engine, Map, Scope};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone)]
pub enum ConditionOutcome {
    Run,
    Skip,
}

#[derive(Debug)]
pub struct ConditionError {
    pub message: String,
    pub exit_code: Option<i32>,
}

impl std::fmt::Display for ConditionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

#[derive(Debug, Serialize)]
pub struct PredicateContext<'a> {
    pub targets: &'a BTreeMap<String, TargetMetadata>,
    pub current: &'a TargetMetadata,
    pub vars: &'a BTreeMap<String, String>,
}

pub struct RhaiEvaluator {
    engine: Option<Engine>,
    ast_cache: HashMap<String, AST>,
}

impl RhaiEvaluator {
    pub fn new() -> Self {
        Self {
            engine: None,
            ast_cache: HashMap::new(),
        }
    }

    fn ensure_engine(&mut self) -> &Engine {
        if self.engine.is_none() {
            let mut engine = Engine::new();
            engine.set_max_operations(100_000);
            engine.set_max_string_size(64 * 1024 * 1024);
            engine.set_max_expr_depths(64, 32);
            engine.set_max_array_size(65_536);
            engine.set_max_map_size(65_536);
            engine.set_fail_on_invalid_map_property(true);
            self.engine = Some(engine);
        }
        self.engine.as_ref().unwrap()
    }

    pub fn validate_if_expr(&mut self, expr: &str) -> Result<(), String> {
        let trimmed = expr.trim();
        if let Some(script_cmd) = parse_script_prefix(trimmed) {
            if script_cmd.trim().is_empty() {
                return Err("Empty command after 'script:' in IF condition".to_string());
            }
            let parts = shlex::split(script_cmd).ok_or_else(|| {
                format!(
                    "Invalid quoted syntax in IF script predicate: '{}'",
                    script_cmd
                )
            })?;
            if parts.is_empty() {
                return Err("Empty command after 'script:' in IF condition".to_string());
            }
            return Ok(());
        }
        if trimmed == "true" || trimmed == "false" {
            return Ok(());
        }
        if !self.ast_cache.contains_key(trimmed) {
            let ast = self
                .ensure_engine()
                .compile(trimmed)
                .map_err(|e| format!("Invalid Rhai IF expression '{}': {}", trimmed, e))?;
            self.ast_cache.insert(trimmed.to_string(), ast);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // These values form the Rhai evaluation context.
    pub fn eval_condition(
        &mut self,
        expr: &str,
        targets: &BTreeMap<String, TargetMetadata>,
        current: &TargetMetadata,
        vars: &BTreeMap<String, String>,
        rundir: &Path,
        target_name: &str,
        context_file_path: &Path,
        predicate_log_path: &Path,
    ) -> Result<ConditionOutcome, ConditionError> {
        let trimmed = expr.trim();
        if let Some(script_cmd) = parse_script_prefix(trimmed) {
            return run_external_predicate(
                script_cmd,
                targets,
                current,
                vars,
                rundir,
                target_name,
                context_file_path,
                predicate_log_path,
            );
        }
        if trimmed == "true" {
            return Ok(ConditionOutcome::Run);
        }
        if trimmed == "false" {
            return Ok(ConditionOutcome::Skip);
        }

        self.ensure_engine();
        let mut scope = Scope::new();

        let targets_dyn = rhai::serde::to_dynamic(targets).map_err(|e| ConditionError {
            message: format!("Failed to serialize targets for Rhai: {}", e),
            exit_code: None,
        })?;
        let current_dyn = rhai::serde::to_dynamic(current).map_err(|e| ConditionError {
            message: format!("Failed to serialize current target for Rhai: {}", e),
            exit_code: None,
        })?;
        let mut vars_map = Map::new();
        for (k, v) in vars {
            vars_map.insert(k.clone().into(), Dynamic::from(v.clone()));
        }

        scope.push("targets", targets_dyn);
        scope.push("current", current_dyn);
        scope.push("vars", Dynamic::from_map(vars_map));

        let engine = self.engine.as_ref().unwrap();
        let result: Dynamic = if let Some(ast) = self.ast_cache.get(trimmed) {
            engine.eval_ast_with_scope(&mut scope, ast)
        } else {
            engine.eval_with_scope(&mut scope, trimmed)
        }
        .map_err(|e| ConditionError {
            message: format!("Rhai IF evaluation error for '{}': {}", trimmed, e),
            exit_code: None,
        })?;

        if result.is_bool() {
            if result.as_bool().unwrap() {
                Ok(ConditionOutcome::Run)
            } else {
                Ok(ConditionOutcome::Skip)
            }
        } else if result.is_string() {
            let cmd_str = result.into_string().unwrap();
            run_external_predicate(
                &cmd_str,
                targets,
                current,
                vars,
                rundir,
                target_name,
                context_file_path,
                predicate_log_path,
            )
        } else {
            Err(ConditionError {
                message: format!(
                    "Rhai IF expression '{}' must return bool or string, got {}",
                    trimmed,
                    result.type_name()
                ),
                exit_code: None,
            })
        }
    }
}

pub fn parse_script_prefix(trimmed: &str) -> Option<&str> {
    if let Some(rest) = trimmed.strip_prefix("script:") {
        Some(rest.trim())
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)] // Mirrors the context required by eval_condition.
fn run_external_predicate(
    cmd_str: &str,
    targets: &BTreeMap<String, TargetMetadata>,
    current: &TargetMetadata,
    vars: &BTreeMap<String, String>,
    rundir: &Path,
    target_name: &str,
    context_file_path: &Path,
    predicate_log_path: &Path,
) -> Result<ConditionOutcome, ConditionError> {
    let argv = shlex::split(cmd_str).ok_or_else(|| ConditionError {
        message: format!("Invalid quoted syntax in predicate command: '{}'", cmd_str),
        exit_code: None,
    })?;
    if argv.is_empty() {
        return Err(ConditionError {
            message: "Empty external predicate command".to_string(),
            exit_code: None,
        });
    }

    if let Some(parent) = context_file_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let ctx = PredicateContext {
        targets,
        current,
        vars,
    };
    let json_bytes = serde_json::to_vec_pretty(&ctx).map_err(|e| ConditionError {
        message: format!("Failed to serialize predicate context JSON: {}", e),
        exit_code: None,
    })?;
    fs::write(context_file_path, &json_bytes).map_err(|e| ConditionError {
        message: format!(
            "Failed to write predicate context '{}': {}",
            context_file_path.display(),
            e
        ),
        exit_code: None,
    })?;

    if let Some(parent) = predicate_log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }

    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd.arg(context_file_path);
    cmd.current_dir(rundir);
    cmd.envs(vars);
    cmd.env("HAXRUN_TARGET", target_name);
    cmd.env("HAXRUN_FLOW_METADATA", context_file_path);
    cmd.stdin(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }

    let output = cmd.output().map_err(|e| ConditionError {
        message: format!("Failed to launch predicate '{}': {}", argv[0], e),
        exit_code: None,
    })?;

    let mut log_buf = Vec::with_capacity(output.stdout.len() + output.stderr.len());
    log_buf.extend_from_slice(&output.stdout);
    log_buf.extend_from_slice(&output.stderr);
    let _ = fs::write(predicate_log_path, &log_buf);

    match output.status.code() {
        Some(0) => Ok(ConditionOutcome::Run),
        Some(1) => Ok(ConditionOutcome::Skip),
        Some(code) => Err(ConditionError {
            message: format!(
                "Predicate command '{}' exited with status {} (expected 0 or 1)",
                cmd_str, code
            ),
            exit_code: Some(code),
        }),
        None => Err(ConditionError {
            message: format!("Predicate command '{}' terminated by signal", cmd_str),
            exit_code: Some(128),
        }),
    }
}
