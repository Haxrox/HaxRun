use std::collections::HashSet;
use std::path::Path;

#[derive(Debug, Default)]
pub struct SlugRegistry {
    used: HashSet<String>,
}

pub fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else if ch == '/' || ch == '\\' || ch.is_whitespace() || ch == ':' {
            if !out.ends_with('-') && !out.is_empty() {
                out.push('-');
            }
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '.' || c == '_');
    if trimmed.is_empty() {
        "cmd".to_string()
    } else {
        trimmed.to_string()
    }
}

fn is_option_taking_value(opt: &str, next: Option<&str>) -> bool {
    if opt.contains('=') {
        return false;
    }
    if matches!(
        opt,
        "-j" | "-f"
            | "-C"
            | "-o"
            | "-I"
            | "-L"
            | "-n"
            | "-c"
            | "-e"
            | "-m"
            | "-p"
            | "-t"
            | "-u"
            | "-w"
            | "--jobs"
            | "--file"
            | "--dir"
            | "--output"
            | "--config"
            | "--target"
            | "--package"
            | "--bin"
            | "--test"
            | "--filter"
            | "--features"
            | "--name"
    ) {
        return true;
    }
    // Single-letter flag followed by a pure integer (e.g., -j 4, -n 10)
    if opt.len() == 2
        && opt.starts_with('-')
        && let Some(n) = next
        && !n.is_empty()
        && n.chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    false
}

pub fn extract_cmd_parts(argv: &[String]) -> (String, Vec<String>) {
    // Skip leading VAR=VAL env assignments
    let mut start = 0;
    while start < argv.len() {
        let tok = &argv[start];
        if let Some(eq) = tok.find('=') {
            let lhs = &tok[..eq];
            if !lhs.is_empty() && lhs.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                start += 1;
                continue;
            }
        }
        break;
    }
    if start >= argv.len() {
        return ("cmd".to_string(), Vec::new());
    }

    let exe_base = Path::new(&argv[start])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&argv[start]);
    let base = sanitize_slug(exe_base);

    let mut pos = Vec::new();
    let mut k = start + 1;
    let mut after_double_dash = false;
    while k < argv.len() {
        let tok = &argv[k];
        if !after_double_dash && matches!(tok.as_str(), "|" | "||" | "&&" | ";" | ">" | ">>" | "<")
        {
            break;
        }
        if !after_double_dash && tok == "--" {
            after_double_dash = true;
            k += 1;
            continue;
        }
        if !after_double_dash && tok.starts_with('-') && tok != "-" {
            let next = argv.get(k + 1).map(|s| s.as_str());
            if is_option_taking_value(tok, next) {
                k += 2;
            } else {
                k += 1;
            }
            continue;
        }
        pos.push(sanitize_slug(tok));
        k += 1;
    }

    (base, pos)
}

pub fn split_shell_cmd_tokens(cmd: &str) -> Vec<String> {
    shlex::split(cmd).unwrap_or_else(|| cmd.split_whitespace().map(|s| s.to_string()).collect())
}

impl SlugRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn allocate_target(&mut self, target_name: &str) -> String {
        let base = sanitize_slug(target_name);
        self.allocate_unique(&base, &[])
    }

    pub fn allocate_command(&mut self, argv: &[String]) -> String {
        let (base, pos) = extract_cmd_parts(argv);
        if pos.is_empty() {
            self.allocate_unique(&base, &[])
        } else {
            let initial = format!("{}-{}", base, pos[0]);
            self.allocate_unique(&initial, &pos[1..])
        }
    }

    fn allocate_unique(&mut self, initial: &str, extra_pos: &[String]) -> String {
        if self.used.insert(initial.to_string()) {
            return initial.to_string();
        }
        let mut candidate = initial.to_string();
        for arg in extra_pos {
            candidate = format!("{}-{}", candidate, arg);
            if self.used.insert(candidate.clone()) {
                return candidate;
            }
        }
        let mut idx = 2usize;
        loop {
            let numbered = format!("{}-{}", candidate, idx);
            if self.used.insert(numbered.clone()) {
                return numbered;
            }
            idx += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_slug_extraction_and_dedup() {
        let mut reg = SlugRegistry::new();
        assert_eq!(
            reg.allocate_command(&split_shell_cmd_tokens("make build")),
            "make-build"
        );
        assert_eq!(
            reg.allocate_command(&split_shell_cmd_tokens("make -j 4 build")),
            "make-build-2"
        );
        assert_eq!(
            reg.allocate_command(&split_shell_cmd_tokens("make -j 4 build extra")),
            "make-build-extra"
        );
    }
}
