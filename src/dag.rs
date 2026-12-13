use crate::cli::{ExecOrder, IniAction, TargetSelection};
use crate::expr::RhaiEvaluator;
use crate::ini::IniDocument;
use crate::slug::SlugRegistry;
use crate::template::{
    display_interpolate_cmd, expand_scalar_str, expand_shared_vars, expand_token_list,
    resolve_target,
};
use crate::types::TargetMetadata;
use crate::util::{normalize_lexical, resolve_path};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct PlannedTarget {
    pub name: String,
    pub slug: String,
    pub cmd_raw: String,
    pub cmd_display_base: String,
    pub rundir: PathBuf,
    pub deps: Vec<String>,
    pub inputs_raw: Vec<String>,
    pub outputs_raw: Vec<String>,
    pub effective_inputs_resolved: Vec<String>,
    pub repeat: usize,
    pub fail_fast: bool,
    pub if_expr: String,
    pub has_explicit_if: bool,
    pub cache: bool,
    pub vars: BTreeMap<String, String>,
    pub order: ExecOrder,
    pub initial_metadata: TargetMetadata,
}

#[derive(Debug)]
pub struct FlowPlan {
    pub canonical_ini: PathBuf,
    pub state_dir: PathBuf,
    pub clean_targets: Vec<String>,
    pub targets: HashMap<String, PlannedTarget>,
    /// Topological post-order following `-r`/`-b` selection order
    pub topo_order: Vec<String>,
}

fn parse_bool_field(val: &str, field: &str, target: &str) -> Result<bool, String> {
    match val.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(format!(
            "Target [{}]: invalid boolean '{}' for {}",
            target, val, field
        )),
    }
}

fn parse_repeat_field(val: &str, target: &str) -> Result<usize, String> {
    let n: usize = val
        .trim()
        .parse()
        .map_err(|_| format!("Target [{}]: invalid integer '{}' for REPEAT", target, val))?;
    if n == 0 {
        return Err(format!("Target [{}]: REPEAT must be >= 1 (got 0)", target));
    }
    Ok(n)
}

const KNOWN_FIELDS: &[&str] = &[
    "CMD",
    "RUNDIR",
    "DEPS",
    "INPUTS",
    "OUTPUTS",
    "REPEAT",
    "FAIL_FAST",
    "IF",
    "CACHE",
];

pub fn build_flow_plan(
    ini_path: &Path,
    state_dir_override: Option<&Path>,
    selections: &[TargetSelection],
    global_fail_fast_override: Option<bool>,
    global_order: ExecOrder,
    rhai_eval: &mut RhaiEvaluator,
    env_vars: &BTreeMap<String, String>,
) -> Result<FlowPlan, String> {
    if !ini_path.exists() {
        return Err(format!("INI file '{}' does not exist", ini_path.display()));
    }
    let canonical_ini = std::fs::canonicalize(ini_path).map_err(|e| {
        format!(
            "Failed to canonicalize INI path '{}': {}",
            ini_path.display(),
            e
        )
    })?;
    let ini_dir = canonical_ini
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let state_dir = match state_dir_override {
        Some(p) => {
            if p.is_absolute() {
                normalize_lexical(p)
            } else {
                let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
                normalize_lexical(&cwd.join(p))
            }
        }
        None => ini_dir.join(".haxrun-tmp").join("state"),
    };

    let doc = IniDocument::parse_file(&canonical_ini)?;
    let shared_vars = expand_shared_vars(&doc)?;

    let mut clean_targets = Vec::new();
    let mut clean_seen = HashSet::new();
    let mut run_roots = Vec::new();
    let mut run_seen = HashSet::new();
    let mut root_repeat_overrides: HashMap<String, usize> = HashMap::new();
    let mut root_order_overrides: HashMap<String, ExecOrder> = HashMap::new();
    let mut root_ff_overrides: HashMap<String, Option<bool>> = HashMap::new();

    for sel in selections {
        // Ensure target resolves before recording
        let resolved = resolve_target(&doc, &shared_vars, &sel.target)?;
        let name = resolved.concrete_name;

        match sel.action {
            IniAction::Clean => {
                if clean_seen.insert(name.clone()) {
                    clean_targets.push(name.clone());
                }
            }
            IniAction::Run => {
                if run_seen.insert(name.clone()) {
                    run_roots.push(name.clone());
                }
                if let Some(rep) = sel.repeat_override {
                    root_repeat_overrides.insert(name.clone(), rep);
                }
                root_order_overrides.insert(name.clone(), sel.order);
                if sel.fail_fast_override.is_some() {
                    root_ff_overrides.insert(name.clone(), sel.fail_fast_override);
                }
            }
            IniAction::Both => {
                if clean_seen.insert(name.clone()) {
                    clean_targets.push(name.clone());
                }
                if run_seen.insert(name.clone()) {
                    run_roots.push(name.clone());
                }
                if let Some(rep) = sel.repeat_override {
                    root_repeat_overrides.insert(name.clone(), rep);
                }
                root_order_overrides.insert(name.clone(), sel.order);
                if sel.fail_fast_override.is_some() {
                    root_ff_overrides.insert(name.clone(), sel.fail_fast_override);
                }
            }
        }
    }

    let mut targets: HashMap<String, PlannedTarget> = HashMap::new();
    let mut visiting: Vec<String> = Vec::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut topo_order: Vec<String> = Vec::new();
    let mut slugs = SlugRegistry::new();

    // First build topological graph for run_roots in selection order
    for root in &run_roots {
        visit_target(
            root,
            &doc,
            &shared_vars,
            &ini_dir,
            &root_repeat_overrides,
            &root_order_overrides,
            &root_ff_overrides,
            global_fail_fast_override,
            global_order,
            rhai_eval,
            env_vars,
            &mut slugs,
            &mut visiting,
            &mut visited,
            &mut targets,
            &mut topo_order,
            true,
        )?;
    }

    // Also validate & build targets that are ONLY in clean_targets (so we know their RUNDIR & OUTPUTS)
    let mut clean_topo_dummy = Vec::new();
    for ct in &clean_targets {
        if !targets.contains_key(ct) {
            visit_target(
                ct,
                &doc,
                &shared_vars,
                &ini_dir,
                &root_repeat_overrides,
                &root_order_overrides,
                &root_ff_overrides,
                global_fail_fast_override,
                global_order,
                rhai_eval,
                env_vars,
                &mut slugs,
                &mut visiting,
                &mut visited,
                &mut targets,
                &mut clean_topo_dummy,
                false,
            )?;
        }
    }

    // Populate effective_inputs_resolved = explicit INPUTS U direct deps' OUTPUTS
    let dep_outputs_map: HashMap<String, Vec<String>> = targets
        .iter()
        .map(|(name, t)| {
            let outs = t
                .outputs_raw
                .iter()
                .map(|o| {
                    resolve_path(&t.rundir, Path::new(o))
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            (name.clone(), outs)
        })
        .collect();

    for t in targets.values_mut() {
        let mut eff: Vec<String> = t
            .inputs_raw
            .iter()
            .map(|inp| {
                resolve_path(&t.rundir, Path::new(inp))
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        for dep in &t.deps {
            if let Some(douts) = dep_outputs_map.get(dep) {
                eff.extend(douts.iter().cloned());
            }
        }
        t.effective_inputs_resolved = eff;
    }

    Ok(FlowPlan {
        canonical_ini,
        state_dir,
        clean_targets,
        targets,
        topo_order,
    })
}

#[allow(clippy::too_many_arguments)]
fn visit_target(
    name: &str,
    doc: &IniDocument,
    shared_vars: &BTreeMap<String, String>,
    ini_dir: &Path,
    root_repeat_overrides: &HashMap<String, usize>,
    root_order_overrides: &HashMap<String, ExecOrder>,
    root_ff_overrides: &HashMap<String, Option<bool>>,
    global_fail_fast_override: Option<bool>,
    global_order: ExecOrder,
    rhai_eval: &mut RhaiEvaluator,
    env_vars: &BTreeMap<String, String>,
    slugs: &mut SlugRegistry,
    visiting: &mut Vec<String>,
    visited: &mut HashSet<String>,
    targets: &mut HashMap<String, PlannedTarget>,
    topo_order: &mut Vec<String>,
    record_in_topo: bool,
) -> Result<(), String> {
    if let Some(pos) = visiting.iter().position(|x| x == name) {
        let mut cycle = visiting[pos..].to_vec();
        cycle.push(name.to_string());
        return Err(format!("Dependency cycle detected: {}", cycle.join(" -> ")));
    }
    if visited.contains(name) {
        if record_in_topo && !topo_order.contains(&name.to_string()) {
            // Already visited (e.g. from clean), ensure it's in topo_order if needed
        }
        return Ok(());
    }

    visiting.push(name.to_string());

    let resolved = resolve_target(doc, shared_vars, name)?;
    let fields = &resolved.section.fields;
    let vars = &resolved.effective_vars;

    let cmd_raw = fields
        .get("CMD")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Target [{}] is missing required field CMD", name))?;

    let rundir_raw = fields.get("RUNDIR").map(|s| s.trim()).unwrap_or("");
    let rundir = if rundir_raw.is_empty() {
        ini_dir.to_path_buf()
    } else {
        let expanded = expand_scalar_str(rundir_raw, vars)
            .map_err(|e| format!("Target [{}] RUNDIR: {}", name, e))?;
        resolve_path(ini_dir, Path::new(&expanded))
    };

    let deps = if let Some(raw_deps) = fields.get("DEPS") {
        expand_token_list(raw_deps, vars).map_err(|e| format!("Target [{}] DEPS: {}", name, e))?
    } else {
        Vec::new()
    };

    let inputs_raw = if let Some(raw_in) = fields.get("INPUTS") {
        expand_token_list(raw_in, vars).map_err(|e| format!("Target [{}] INPUTS: {}", name, e))?
    } else {
        Vec::new()
    };

    let outputs_raw = if let Some(raw_out) = fields.get("OUTPUTS") {
        expand_token_list(raw_out, vars).map_err(|e| format!("Target [{}] OUTPUTS: {}", name, e))?
    } else {
        Vec::new()
    };

    let ini_repeat = if let Some(raw_rep) = fields.get("REPEAT") {
        let expanded = expand_scalar_str(raw_rep.trim(), vars)
            .map_err(|e| format!("Target [{}] REPEAT: {}", name, e))?;
        parse_repeat_field(&expanded, name)?
    } else {
        1
    };
    let repeat = root_repeat_overrides
        .get(name)
        .copied()
        .unwrap_or(ini_repeat);

    let ini_fail_fast = if let Some(raw_ff) = fields.get("FAIL_FAST") {
        let expanded = expand_scalar_str(raw_ff.trim(), vars)
            .map_err(|e| format!("Target [{}] FAIL_FAST: {}", name, e))?;
        parse_bool_field(&expanded, "FAIL_FAST", name)?
    } else {
        true
    };
    let fail_fast = global_fail_fast_override
        .or_else(|| root_ff_overrides.get(name).copied().flatten())
        .unwrap_or(ini_fail_fast);

    let cache = if let Some(raw_cache) = fields.get("CACHE") {
        let expanded = expand_scalar_str(raw_cache.trim(), vars)
            .map_err(|e| format!("Target [{}] CACHE: {}", name, e))?;
        parse_bool_field(&expanded, "CACHE", name)?
    } else {
        true
    };

    let has_explicit_if = fields.contains_key("IF");
    let if_expr = fields
        .get("IF")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "true".to_string());
    rhai_eval
        .validate_if_expr(&if_expr)
        .map_err(|e| format!("Target [{}] IF: {}", name, e))?;

    let mut extra_fields = BTreeMap::new();
    for (k, v) in fields {
        if !KNOWN_FIELDS.contains(&k.as_str()) {
            extra_fields.insert(k.clone(), v.clone());
        }
    }

    // Visit dependencies first
    for dep in &deps {
        visit_target(
            dep,
            doc,
            shared_vars,
            ini_dir,
            root_repeat_overrides,
            root_order_overrides,
            root_ff_overrides,
            global_fail_fast_override,
            global_order,
            rhai_eval,
            env_vars,
            slugs,
            visiting,
            visited,
            targets,
            topo_order,
            record_in_topo,
        )?;
    }

    visiting.pop();
    visited.insert(name.to_string());

    let mut disp_vars = env_vars.clone();
    for (k, v) in vars {
        disp_vars.insert(k.clone(), v.clone());
    }
    disp_vars.insert("HAXRUN_TARGET".to_string(), name.to_string());
    disp_vars.insert("HAXRUN_TOTAL".to_string(), repeat.to_string());
    let cmd_display_base = display_interpolate_cmd(&cmd_raw, &disp_vars);

    let slug = slugs.allocate_target(name);
    let order = root_order_overrides
        .get(name)
        .copied()
        .unwrap_or(global_order);

    let initial_metadata = TargetMetadata {
        cmd: cmd_raw.clone(),
        rundir: rundir.to_string_lossy().into_owned(),
        deps: deps.join(" "),
        inputs: inputs_raw.join(" "),
        outputs: outputs_raw.join(" "),
        repeat,
        fail_fast,
        if_expr: if_expr.clone(),
        cache,
        extra_fields,
        success_count: 0,
        fail_count: 0,
        skip_count: 0,
        cache_count: 0,
        success: false,
        status_code: None,
        command_output: String::new(),
        iterations: Vec::new(),
        unstarted_iterations: repeat,
        state: crate::types::JobState::Pending,
    };

    targets.insert(
        name.to_string(),
        PlannedTarget {
            name: name.to_string(),
            slug,
            cmd_raw,
            cmd_display_base,
            rundir,
            deps,
            inputs_raw,
            outputs_raw,
            effective_inputs_resolved: Vec::new(),
            repeat,
            fail_fast,
            if_expr,
            has_explicit_if,
            cache,
            vars: vars.clone(),
            order,
            initial_metadata,
        },
    );
    if record_in_topo {
        topo_order.push(name.to_string());
    }

    Ok(())
}
