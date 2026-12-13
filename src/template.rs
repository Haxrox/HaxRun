use crate::ini::{IniDocument, IniSection};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Clone)]
pub enum PatternPart {
    Literal(String),
    Var(String),
}

#[derive(Debug, Clone)]
pub struct ResolvedTarget<'a> {
    pub concrete_name: String,
    pub section: &'a IniSection,
    pub effective_vars: BTreeMap<String, String>,
}

pub fn expand_shared_vars(doc: &IniDocument) -> Result<BTreeMap<String, String>, String> {
    let mut resolved: BTreeMap<String, String> = BTreeMap::new();
    let mut visiting: HashSet<String> = HashSet::new();

    for key in &doc.shared_order {
        resolve_shared_key(key, &doc.shared, &mut visiting, &mut resolved)?;
    }
    Ok(resolved)
}

fn resolve_shared_key(
    key: &str,
    raw_shared: &BTreeMap<String, String>,
    visiting: &mut HashSet<String>,
    resolved: &mut BTreeMap<String, String>,
) -> Result<String, String> {
    if let Some(v) = resolved.get(key) {
        return Ok(v.clone());
    }
    if !visiting.insert(key.to_string()) {
        return Err(format!(
            "Cyclic variable reference involving '{}' in [shared]",
            key
        ));
    }
    let raw_val = raw_shared
        .get(key)
        .ok_or_else(|| format!("Undefined variable '{}' referenced in [shared]", key))?;

    // Collect referenced variables inside raw_val and resolve them first
    let refs = extract_var_refs(raw_val)?;
    for r in refs {
        if !raw_shared.contains_key(&r) {
            return Err(format!(
                "Undefined configuration variable '{}' referenced by '{}' in [shared]",
                r, key
            ));
        }
        resolve_shared_key(&r, raw_shared, visiting, resolved)?;
    }

    visiting.remove(key);
    let expanded_tokens = expand_token_list(raw_val, resolved)?;
    let joined = expanded_tokens.join(" ");
    resolved.insert(key.to_string(), joined.clone());
    Ok(joined)
}

pub fn extract_var_refs(input: &str) -> Result<Vec<String>, String> {
    let mut refs = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'$' {
            i += 2;
            continue;
        }
        if bytes[i] == b'$' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                let start = i + 2;
                let Some(end_rel) = input[start..].find('}') else {
                    return Err(format!("Unclosed '${{' in '{}'", input));
                };
                let name = &input[start..start + end_rel];
                if !is_valid_var_name(name) {
                    return Err(format!(
                        "Invalid variable name '${{{}}}' in '{}'",
                        name, input
                    ));
                }
                refs.push(name.to_string());
                i = start + end_rel + 1;
                continue;
            } else if i + 1 < bytes.len() && is_var_start(bytes[i + 1]) {
                let start = i + 1;
                let mut end = start + 1;
                while end < bytes.len() && is_var_cont(bytes[end]) {
                    end += 1;
                }
                refs.push(input[start..end].to_string());
                i = end;
                continue;
            }
        }
        i += 1;
    }
    Ok(refs)
}

pub fn is_var_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

pub fn is_var_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

pub fn is_valid_var_name(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty() && is_var_start(bytes[0]) && bytes[1..].iter().all(|&b| is_var_cont(b))
}

/// Expands `${var}` and `$var` across whitespace-separated tokens (respecting shell quotes via shlex)
/// with per-token list expansion when a variable's value has multiple whitespace-separated tokens.
pub fn expand_token_list(
    input: &str,
    vars: &BTreeMap<String, String>,
) -> Result<Vec<String>, String> {
    let tokens = shlex::split(input).ok_or_else(|| {
        format!(
            "Unclosed quote or invalid shell token syntax in '{}'",
            input
        )
    })?;
    let mut out = Vec::new();
    for tok in tokens {
        let mut expanded = expand_single_token(&tok, vars)?;
        out.append(&mut expanded);
    }
    Ok(out)
}

/// Expands a scalar string (such as `RUNDIR`, `REPEAT`, `FAIL_FAST`, `CACHE`) substituting variables.
/// Fails if any referenced variable is undefined or expands to multiple tokens when single expected.
pub fn expand_scalar_str(input: &str, vars: &BTreeMap<String, String>) -> Result<String, String> {
    let expanded = expand_single_token(input, vars)?;
    if expanded.len() != 1 {
        return Err(format!(
            "Scalar value '{}' expanded to {} values instead of 1",
            input,
            expanded.len()
        ));
    }
    Ok(expanded.into_iter().next().unwrap())
}

pub fn expand_single_token(
    token: &str,
    vars: &BTreeMap<String, String>,
) -> Result<Vec<String>, String> {
    const MAX_EXPANSIONS: usize = 10_000;
    let mut results = vec![String::new()];
    let bytes = token.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'$' {
            for r in &mut results {
                r.push('$');
            }
            i += 2;
            continue;
        }
        if bytes[i] == b'$' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                let start = i + 2;
                let Some(end_rel) = token[start..].find('}') else {
                    return Err(format!("Unclosed '${{' in '{}'", token));
                };
                let name = &token[start..start + end_rel];
                if !is_valid_var_name(name) {
                    return Err(format!("Invalid variable name '${{{}}}'", name));
                }
                let val = vars
                    .get(name)
                    .ok_or_else(|| format!("Undefined configuration variable '{}'", name))?;
                let val_tokens: Vec<&str> = val.split_whitespace().collect();
                if val_tokens.is_empty() {
                    // Empty variable value
                } else if val_tokens.len() == 1 {
                    for r in &mut results {
                        r.push_str(val_tokens[0]);
                    }
                } else {
                    if results.len().saturating_mul(val_tokens.len()) > MAX_EXPANSIONS {
                        return Err(format!("Runaway variable expansion in '{}'", token));
                    }
                    let mut next = Vec::with_capacity(results.len() * val_tokens.len());
                    for prefix in &results {
                        for vt in &val_tokens {
                            let mut s = prefix.clone();
                            s.push_str(vt);
                            next.push(s);
                        }
                    }
                    results = next;
                }
                i = start + end_rel + 1;
                continue;
            } else if i + 1 < bytes.len() && is_var_start(bytes[i + 1]) {
                let start = i + 1;
                let mut end = start + 1;
                while end < bytes.len() && is_var_cont(bytes[end]) {
                    end += 1;
                }
                let name = &token[start..end];
                let val = vars
                    .get(name)
                    .ok_or_else(|| format!("Undefined configuration variable '{}'", name))?;
                let val_tokens: Vec<&str> = val.split_whitespace().collect();
                if val_tokens.len() == 1 {
                    for r in &mut results {
                        r.push_str(val_tokens[0]);
                    }
                } else if val_tokens.len() > 1 {
                    if results.len().saturating_mul(val_tokens.len()) > MAX_EXPANSIONS {
                        return Err(format!("Runaway variable expansion in '{}'", token));
                    }
                    let mut next = Vec::with_capacity(results.len() * val_tokens.len());
                    for prefix in &results {
                        for vt in &val_tokens {
                            let mut s = prefix.clone();
                            s.push_str(vt);
                            next.push(s);
                        }
                    }
                    results = next;
                }
                i = end;
                continue;
            }
        }
        let ch = token[i..].chars().next().unwrap();
        for r in &mut results {
            r.push(ch);
        }
        i += ch.len_utf8();
    }

    Ok(results)
}

pub fn parse_section_pattern(name: &str) -> Result<Vec<PatternPart>, String> {
    let mut parts = Vec::new();
    let mut lit = String::new();
    let bytes = name.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                let start = i + 2;
                let Some(end_rel) = name[start..].find('}') else {
                    return Err(format!("Unclosed '${{' in section name '[{}]'", name));
                };
                let var = &name[start..start + end_rel];
                if !is_valid_var_name(var) {
                    return Err(format!(
                        "Invalid template variable '${{{}}}' in section '[{}]'",
                        var, name
                    ));
                }
                if !lit.is_empty() {
                    parts.push(PatternPart::Literal(std::mem::take(&mut lit)));
                }
                parts.push(PatternPart::Var(var.to_string()));
                i = start + end_rel + 1;
                continue;
            } else if i + 1 < bytes.len() && is_var_start(bytes[i + 1]) {
                let start = i + 1;
                let mut end = start + 1;
                while end < bytes.len() && is_var_cont(bytes[end]) {
                    end += 1;
                }
                if !lit.is_empty() {
                    parts.push(PatternPart::Literal(std::mem::take(&mut lit)));
                }
                parts.push(PatternPart::Var(name[start..end].to_string()));
                i = end;
                continue;
            }
        }
        let ch = name[i..].chars().next().unwrap();
        lit.push(ch);
        i += ch.len_utf8();
    }
    if !lit.is_empty() {
        parts.push(PatternPart::Literal(lit));
    }
    Ok(parts)
}

fn match_pattern_all(parts: &[PatternPart], target: &str) -> Vec<BTreeMap<String, String>> {
    let mut results = Vec::new();
    let mut current = BTreeMap::new();
    match_rec(parts, 0, target, 0, &mut current, &mut results);
    results
}

fn match_rec(
    parts: &[PatternPart],
    p_idx: usize,
    target: &str,
    t_idx: usize,
    current: &mut BTreeMap<String, String>,
    results: &mut Vec<BTreeMap<String, String>>,
) {
    if p_idx == parts.len() {
        if t_idx == target.len() {
            results.push(current.clone());
        }
        return;
    }
    match &parts[p_idx] {
        PatternPart::Literal(lit) => {
            if target[t_idx..].starts_with(lit) {
                match_rec(
                    parts,
                    p_idx + 1,
                    target,
                    t_idx + lit.len(),
                    current,
                    results,
                );
            }
        }
        PatternPart::Var(var) => {
            // If this is the last part, it consumes the rest of target (must be non-empty)
            if p_idx + 1 == parts.len() {
                if t_idx < target.len() {
                    let val = &target[t_idx..];
                    if let Some(prev) = current.get(var) {
                        if prev == val {
                            results.push(current.clone());
                        }
                    } else {
                        current.insert(var.clone(), val.to_string());
                        results.push(current.clone());
                        current.remove(var);
                    }
                }
                return;
            }

            // Try all non-empty splits on UTF-8 char boundaries
            for (rel_end, ch) in target[t_idx..].char_indices() {
                let end = t_idx + rel_end + ch.len_utf8();
                let val = &target[t_idx..end];
                if let Some(prev) = current.get(var) {
                    if prev == val {
                        match_rec(parts, p_idx + 1, target, end, current, results);
                    }
                } else {
                    current.insert(var.clone(), val.to_string());
                    match_rec(parts, p_idx + 1, target, end, current, results);
                    current.remove(var);
                }
            }
        }
    }
}

pub fn resolve_target<'a>(
    doc: &'a IniDocument,
    shared_vars: &BTreeMap<String, String>,
    target_name: &str,
) -> Result<ResolvedTarget<'a>, String> {
    // 1. Exact literal match
    for sec in &doc.sections {
        if sec.name == target_name && !sec.name.contains('$') {
            return Ok(ResolvedTarget {
                concrete_name: target_name.to_string(),
                section: sec,
                effective_vars: shared_vars.clone(),
            });
        }
    }
    // Also check if sec.name literally equals target_name even with '$' (rare)
    for sec in &doc.sections {
        if sec.name == target_name {
            return Ok(ResolvedTarget {
                concrete_name: target_name.to_string(),
                section: sec,
                effective_vars: shared_vars.clone(),
            });
        }
    }

    // Build shared token sets per variable name
    let shared_token_sets: HashMap<&str, HashSet<&str>> = shared_vars
        .iter()
        .map(|(k, v)| (k.as_str(), v.split_whitespace().collect()))
        .collect();

    #[derive(Clone)]
    struct Candidate<'a> {
        section: &'a IniSection,
        captures: BTreeMap<String, String>,
        shared_match_count: usize,
        literal_chars: usize,
    }

    let mut candidates: Vec<Candidate<'a>> = Vec::new();
    for sec in &doc.sections {
        let parts = parse_section_pattern(&sec.name)?;
        let is_template = parts.iter().any(|p| matches!(p, PatternPart::Var(_)));
        if !is_template {
            continue;
        }
        let literal_chars: usize = parts
            .iter()
            .filter_map(|p| match p {
                PatternPart::Literal(l) => Some(l.chars().count()),
                PatternPart::Var(_) => None,
            })
            .sum();

        for captures in match_pattern_all(&parts, target_name) {
            let shared_match_count = captures
                .iter()
                .filter(|(k, v)| {
                    shared_token_sets
                        .get(k.as_str())
                        .is_some_and(|set| set.contains(v.as_str()))
                })
                .count();
            candidates.push(Candidate {
                section: sec,
                captures,
                shared_match_count,
                literal_chars,
            });
        }
    }

    if candidates.is_empty() {
        return Err(format!("Target '{}' not found in INI", target_name));
    }

    candidates.sort_by(|a, b| {
        b.shared_match_count
            .cmp(&a.shared_match_count)
            .then_with(|| b.literal_chars.cmp(&a.literal_chars))
    });

    let best = &candidates[0];
    let tied = candidates
        .iter()
        .skip(1)
        .filter(|c| {
            c.shared_match_count == best.shared_match_count && c.literal_chars == best.literal_chars
        })
        .collect::<Vec<_>>();

    if !tied.is_empty() {
        let names: Vec<String> = std::iter::once(best.section.name.clone())
            .chain(tied.iter().map(|c| c.section.name.clone()))
            .collect();
        return Err(format!(
            "Ambiguous template match for target '{}': matched {}",
            target_name,
            names.join(", ")
        ));
    }

    let mut effective_vars = shared_vars.clone();
    for (k, v) in &best.captures {
        effective_vars.insert(k.clone(), v.clone());
    }

    Ok(ResolvedTarget {
        concrete_name: target_name.to_string(),
        section: best.section,
        effective_vars,
    })
}

pub fn target_exists_in_ini(ini_path: &std::path::Path, target_name: &str) -> Result<bool, String> {
    let doc = IniDocument::parse_file(ini_path)?;
    let shared = expand_shared_vars(&doc)?;
    match resolve_target(&doc, &shared, target_name) {
        Ok(_) => Ok(true),
        Err(msg) if msg.starts_with("Target '") && msg.ends_with("' not found in INI") => Ok(false),
        Err(e) => Err(e),
    }
}

fn is_secret_var(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.contains("KEY")
        || upper.contains("PASS")
        || upper.contains("SECRET")
        || upper.contains("TOKEN")
        || upper.contains("CREDENTIAL")
}

fn is_shell_managed_var(name: &str) -> bool {
    name == "PWD" || name == "SHLVL" || name.starts_with("BASH")
}

/// Collects variable names assigned within `cmd` itself (`x=`, `export x`, `set`, `read x`, `for x`, etc.).
fn collect_cmd_assigned_vars(cmd: &str) -> HashSet<String> {
    let mut assigned = HashSet::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut at_cmd_start = true;
    let mut expect_var_name = false;
    let mut expect_for_var = false;
    let mut read_mode = false;

    let bytes = cmd.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = true;
            i += 1;
            continue;
        }
        if b == b'"' {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if in_double {
            i += 1;
            continue;
        }
        if b.is_ascii_whitespace() {
            if b == b'\n' {
                at_cmd_start = true;
                expect_var_name = false;
                expect_for_var = false;
                read_mode = false;
            }
            i += 1;
            continue;
        }
        if matches!(b, b';' | b'|' | b'&' | b'(' | b')' | b'{' | b'}') {
            if b == b'|' || b == b'&' || b == b';' || b == b'(' || b == b'{' {
                at_cmd_start = true;
                expect_var_name = false;
                expect_for_var = false;
                read_mode = false;
            }
            i += 1;
            continue;
        }

        // Read a shell word (up to whitespace or shell metachar)
        let start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(
                bytes[i],
                b';' | b'|' | b'&' | b'(' | b')' | b'{' | b'}' | b'\'' | b'"'
            )
        {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
            } else {
                i += 1;
            }
        }
        let word = &cmd[start..i];
        if word.is_empty() {
            i += 1;
            continue;
        }

        if expect_for_var {
            if is_valid_var_name(word) {
                assigned.insert(word.to_string());
            }
            expect_for_var = false;
            continue;
        }
        if read_mode {
            if word.starts_with('-') {
                // Skip option like -p, -r, -t; -p/-d/-n/-t/-u take an argument, handled roughly
                continue;
            }
            if is_valid_var_name(word) {
                assigned.insert(word.to_string());
            }
            continue;
        }

        if let Some(eq_idx) = word.find('=') {
            let lhs = &word[..eq_idx];
            let lhs_clean = lhs.strip_suffix('+').unwrap_or(lhs);
            if is_valid_var_name(lhs_clean) && (at_cmd_start || expect_var_name) {
                assigned.insert(lhs_clean.to_string());
                continue;
            }
        }

        if expect_var_name {
            if !word.starts_with('-') && is_valid_var_name(word) {
                assigned.insert(word.to_string());
            }
            continue;
        }

        if at_cmd_start {
            match word {
                "export" | "local" | "readonly" | "declare" | "typeset" | "unset" => {
                    expect_var_name = true;
                }
                "for" | "select" => {
                    expect_for_var = true;
                }
                "read" => {
                    read_mode = true;
                }
                "set" => {
                    // `set` can assign positional params or flags
                }
                "then" | "do" | "else" | "elif" => {
                    at_cmd_start = true;
                    continue;
                }
                _ => {}
            }
            at_cmd_start = false;
        }
    }

    assigned
}

/// Display-only interpolation of `CMD` per Section 5.
pub fn display_interpolate_cmd(cmd: &str, vars: &BTreeMap<String, String>) -> String {
    let assigned_by_cmd = collect_cmd_assigned_vars(cmd);
    let mut out = String::with_capacity(cmd.len());
    let bytes = cmd.as_bytes();
    let mut i = 0;

    let mut in_single = false;
    let mut in_double = false;
    let mut at_cmd_start = true;
    let mut opaque_tail = false;
    let mut pending_heredoc_delim: Option<String> = None;
    let mut in_heredoc_body = false;

    while i < bytes.len() {
        if opaque_tail {
            out.push_str(&cmd[i..]);
            break;
        }

        if in_heredoc_body {
            // Read whole line
            let line_end = cmd[i..].find('\n').map(|p| i + p).unwrap_or(bytes.len());
            let line = &cmd[i..line_end];
            out.push_str(line);
            if line_end < bytes.len() {
                out.push('\n');
            }
            if let Some(ref delim) = pending_heredoc_delim
                && line.trim_end_matches('\r') == delim
            {
                in_heredoc_body = false;
                pending_heredoc_delim = None;
                at_cmd_start = true;
            }
            i = if line_end < bytes.len() {
                line_end + 1
            } else {
                line_end
            };
            continue;
        }

        let b = bytes[i];

        if in_single {
            let ch = cmd[i..].chars().next().unwrap();
            out.push(ch);
            if b == b'\'' {
                in_single = false;
            }
            i += ch.len_utf8();
            continue;
        }

        if b == b'\\' && i + 1 < bytes.len() {
            out.push('\\');
            let next_ch = cmd[i + 1..].chars().next().unwrap();
            out.push(next_ch);
            i += 1 + next_ch.len_utf8();
            continue;
        }

        if b == b'\'' && !in_double {
            in_single = true;
            at_cmd_start = false;
            out.push('\'');
            i += 1;
            continue;
        }

        if b == b'"' {
            in_double = !in_double;
            at_cmd_start = false;
            out.push('"');
            i += 1;
            continue;
        }

        if !in_double {
            if b == b'\n' {
                out.push('\n');
                at_cmd_start = true;
                if pending_heredoc_delim.is_some() {
                    in_heredoc_body = true;
                }
                i += 1;
                continue;
            }
            if b.is_ascii_whitespace() {
                out.push(b as char);
                i += 1;
                continue;
            }
            if matches!(b, b';' | b'|' | b'&' | b'(' | b'{') {
                out.push(b as char);
                at_cmd_start = true;
                i += 1;
                continue;
            }
            // Check heredoc `<<` (not `<<<`)
            if b == b'<'
                && i + 1 < bytes.len()
                && bytes[i + 1] == b'<'
                && bytes.get(i + 2) != Some(&b'<')
            {
                out.push_str("<<");
                i += 2;
                if i < bytes.len() && bytes[i] == b'-' {
                    out.push('-');
                    i += 1;
                }
                while i < bytes.len() && bytes[i].is_ascii_whitespace() && bytes[i] != b'\n' {
                    out.push(bytes[i] as char);
                    i += 1;
                }
                let d_start = i;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && !matches!(bytes[i], b';' | b'|' | b'&')
                {
                    i += 1;
                }
                let raw_delim = &cmd[d_start..i];
                out.push_str(raw_delim);
                let clean_delim = raw_delim.trim_matches(|c| c == '\'' || c == '"' || c == '\\');
                if !clean_delim.is_empty() {
                    pending_heredoc_delim = Some(clean_delim.to_string());
                }
                continue;
            }

            // Detect `source`, `.`, or `eval` at command start
            if at_cmd_start && b != b'$' {
                let w_start = i;
                let mut w_end = i;
                while w_end < bytes.len()
                    && !bytes[w_end].is_ascii_whitespace()
                    && !matches!(
                        bytes[w_end],
                        b';' | b'|' | b'&' | b'(' | b')' | b'{' | b'}' | b'\'' | b'"' | b'$'
                    )
                {
                    w_end += 1;
                }
                let word = &cmd[w_start..w_end];
                if matches!(word, "source" | "." | "eval") {
                    out.push_str(word);
                    i = w_end;
                    opaque_tail = true;
                    continue;
                }
                if !word.is_empty() {
                    let is_env_assign = word.contains('=')
                        && is_valid_var_name(word.split('=').next().unwrap_or(""));
                    if !is_env_assign && !matches!(word, "then" | "do" | "else" | "elif") {
                        at_cmd_start = false;
                    }
                    out.push_str(word);
                    i = w_end;
                    continue;
                }
            }
        }

        if b == b'$' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                if let Some(end_rel) = cmd[i + 2..].find('}') {
                    let inner = &cmd[i + 2..i + 2 + end_rel];
                    if is_valid_var_name(inner)
                        && !assigned_by_cmd.contains(inner)
                        && !is_shell_managed_var(inner)
                        && !is_secret_var(inner)
                        && let Some(val) = vars.get(inner)
                    {
                        out.push_str(val);
                        i = i + 2 + end_rel + 1;
                        at_cmd_start = false;
                        continue;
                    }
                    // Complex parameter syntax or undefined or excluded -> keep verbatim
                    out.push_str(&cmd[i..i + 2 + end_rel + 1]);
                    i = i + 2 + end_rel + 1;
                    at_cmd_start = false;
                    continue;
                }
            } else if i + 1 < bytes.len() && is_var_start(bytes[i + 1]) {
                let start = i + 1;
                let mut end = start + 1;
                while end < bytes.len() && is_var_cont(bytes[end]) {
                    end += 1;
                }
                let name = &cmd[start..end];
                // Check for `$dut[1]` or `$dut:h` complex syntax
                let has_complex_suffix = if end < bytes.len() {
                    bytes[end] == b'['
                        || (bytes[end] == b':'
                            && bytes.get(end + 1).is_some_and(|c| c.is_ascii_alphabetic()))
                } else {
                    false
                };

                if !has_complex_suffix
                    && !assigned_by_cmd.contains(name)
                    && !is_shell_managed_var(name)
                    && !is_secret_var(name)
                    && let Some(val) = vars.get(name)
                {
                    out.push_str(val);
                    i = end;
                    at_cmd_start = false;
                    continue;
                }
                out.push_str(&cmd[i..end]);
                i = end;
                at_cmd_start = false;
                continue;
            }
        }

        let ch = cmd[i..].chars().next().unwrap();
        out.push(ch);
        at_cmd_start = false;
        i += ch.len_utf8();
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_template_precedence_and_token_expansion() {
        let src = r#"
[shared]
DUT = dut1 dut2
OUTS = out/${DUT}.bin

[make_${VAR}]
CMD = echo generic $VAR

[make_special_${VAR}]
CMD = echo special $VAR

[make_dut1]
CMD = echo exact
"#;
        let doc = IniDocument::parse_str(src, "haxrun.ini").unwrap();
        let shared = expand_shared_vars(&doc).unwrap();
        assert_eq!(shared.get("OUTS").unwrap(), "out/dut1.bin out/dut2.bin");

        let exact = resolve_target(&doc, &shared, "make_dut1").unwrap();
        assert_eq!(exact.section.name, "make_dut1");

        let more_lit = resolve_target(&doc, &shared, "make_special_hi").unwrap();
        assert_eq!(more_lit.section.name, "make_special_${VAR}");
        assert_eq!(more_lit.effective_vars.get("VAR").unwrap(), "hi");

        let cap = resolve_target(&doc, &shared, "make_hi").unwrap();
        assert_eq!(cap.section.name, "make_${VAR}");
        assert_eq!(cap.effective_vars.get("VAR").unwrap(), "hi");
    }

    #[test]
    fn test_display_interpolation_rules() {
        let mut vars = BTreeMap::new();
        vars.insert("dut".to_string(), "dut1".to_string());
        vars.insert("API_TOKEN".to_string(), "secret123".to_string());
        vars.insert("PWD".to_string(), "/tmp".to_string());
        vars.insert("x".to_string(), "outer".to_string());

        let cmd = r#"echo "$dut" '$dut' \$dut ${dut:-x} $dut:h $dut[1] $API_TOKEN $PWD; x=inner; echo $x; eval echo $dut"#;
        let disp = display_interpolate_cmd(cmd, &vars);
        assert!(
            disp.contains("echo \"dut1\" '$dut' \\$dut ${dut:-x} $dut:h $dut[1] $API_TOKEN $PWD")
        );
        assert!(disp.contains("echo $x; eval echo $dut"));
    }

    #[test]
    fn test_display_heredoc_verbatim() {
        let mut vars = BTreeMap::new();
        vars.insert("dut".to_string(), "dut1".to_string());
        let cmd = "echo $dut; cat <<EOF\n$dut\nEOF\necho $dut";
        let disp = display_interpolate_cmd(cmd, &vars);
        assert_eq!(disp, "echo dut1; cat <<EOF\n$dut\nEOF\necho dut1");
    }
}
