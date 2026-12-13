use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct IniSection {
    pub name: String,
    /// For `[shared]`, keys are case-sensitive variable names.
    /// For target sections, keys are uppercased field names.
    pub fields: BTreeMap<String, String>,
    /// Preserves insertion order of fields as (key, value).
    pub ordered_fields: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct IniDocument {
    pub shared: BTreeMap<String, String>,
    pub shared_order: Vec<String>,
    pub sections: Vec<IniSection>,
}

impl IniDocument {
    pub fn parse_file(path: &Path) -> Result<Self, String> {
        let content = fs::read_to_string(path)
            .map_err(|e| format!("Failed to read INI file '{}': {}", path.display(), e))?;
        Self::parse_str(&content, &path.display().to_string())
    }

    pub fn parse_str(content: &str, source_name: &str) -> Result<Self, String> {
        let mut shared = BTreeMap::new();
        let mut shared_order = Vec::new();
        let mut sections: Vec<IniSection> = Vec::new();
        let mut seen_sections: HashSet<String> = HashSet::new();

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum CurrentKind {
            None,
            Shared,
            Target(usize),
        }

        let mut current = CurrentKind::None;
        let mut current_field: Option<(String, usize)> = None; // (key, header_indent)
        let mut target_seen_fields: HashSet<String> = HashSet::new();
        let mut shared_seen_keys: HashSet<String> = HashSet::new();

        for (line_idx, raw_line) in content.lines().enumerate() {
            let line_no = line_idx + 1;
            let line = raw_line.trim_end_matches('\r');
            let trimmed = line.trim();

            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }

            let indent = line
                .chars()
                .take_while(|c| c.is_whitespace())
                .map(|c| if c == '\t' { 4 } else { 1 })
                .sum::<usize>();

            // Continuation line if we have an active field and indentation is strictly greater
            if let Some((ref key, header_indent)) = current_field
                && indent > header_indent
                && !trimmed.starts_with('[')
            {
                let cont = line.trim_end();
                let new_val = {
                    let val_ref = match current {
                        CurrentKind::Shared => shared.get_mut(key).unwrap(),
                        CurrentKind::Target(idx) => sections[idx].fields.get_mut(key).unwrap(),
                        CurrentKind::None => unreachable!(),
                    };
                    if val_ref.is_empty() {
                        *val_ref = cont.trim_start().to_string();
                    } else {
                        val_ref.push('\n');
                        val_ref.push_str(cont);
                    }
                    val_ref.clone()
                };
                // Also update ordered_fields for target
                if let CurrentKind::Target(idx) = current
                    && let Some((_, ov)) = sections[idx]
                        .ordered_fields
                        .iter_mut()
                        .rev()
                        .find(|(k, _)| k == key)
                {
                    *ov = new_val;
                }
                continue;
            }

            // Section header
            if trimmed.starts_with('[') {
                if !trimmed.ends_with(']') {
                    return Err(format!(
                        "{}:{}: Unclosed section header '{}'",
                        source_name, line_no, trimmed
                    ));
                }
                let sec_name = trimmed[1..trimmed.len() - 1].trim().to_string();
                if sec_name.is_empty() {
                    return Err(format!(
                        "{}:{}: Empty section name '[]'",
                        source_name, line_no
                    ));
                }
                if !seen_sections.insert(sec_name.clone()) {
                    return Err(format!(
                        "{}:{}: Duplicate section '[{}]'",
                        source_name, line_no, sec_name
                    ));
                }
                current_field = None;
                if sec_name == "shared" {
                    current = CurrentKind::Shared;
                    shared_seen_keys.clear();
                } else {
                    let idx = sections.len();
                    sections.push(IniSection {
                        name: sec_name,
                        fields: BTreeMap::new(),
                        ordered_fields: Vec::new(),
                    });
                    target_seen_fields.clear();
                    current = CurrentKind::Target(idx);
                }
                continue;
            }

            if current == CurrentKind::None {
                return Err(format!(
                    "{}:{}: Key-value pair outside any [section]: '{}'",
                    source_name, line_no, trimmed
                ));
            }

            let Some(eq_pos) = line.find('=') else {
                return Err(format!(
                    "{}:{}: Expected 'KEY = VALUE', found '{}'",
                    source_name, line_no, trimmed
                ));
            };

            let raw_key = line[..eq_pos].trim();
            if raw_key.is_empty() {
                return Err(format!("{}:{}: Empty key before '='", source_name, line_no));
            }
            let raw_val = line[eq_pos + 1..].trim().to_string();

            match current {
                CurrentKind::Shared => {
                    let key = raw_key.to_string();
                    if !shared_seen_keys.insert(key.clone()) {
                        return Err(format!(
                            "{}:{}: Duplicate variable '{}' in [shared]",
                            source_name, line_no, key
                        ));
                    }
                    shared.insert(key.clone(), raw_val);
                    shared_order.push(key.clone());
                    current_field = Some((key, indent));
                }
                CurrentKind::Target(idx) => {
                    let key = raw_key.to_ascii_uppercase();
                    if !target_seen_fields.insert(key.clone()) {
                        return Err(format!(
                            "{}:{}: Duplicate field '{}' in [{}]",
                            source_name, line_no, raw_key, sections[idx].name
                        ));
                    }
                    sections[idx].fields.insert(key.clone(), raw_val.clone());
                    sections[idx].ordered_fields.push((key.clone(), raw_val));
                    current_field = Some((key, indent));
                }
                CurrentKind::None => unreachable!(),
            }
        }

        Ok(Self {
            shared,
            shared_order,
            sections,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ini_parse_continuations_and_comments() {
        let src = r#"
# full line comment
; semicolon comment
[shared]
DUT = dut1 dut2

[build]
cmd = echo "hello # inline; kept"
  && echo "world"
repeat = 2
"#;
        let doc = IniDocument::parse_str(src, "haxrun.ini").unwrap();
        assert_eq!(doc.shared.get("DUT").unwrap(), "dut1 dut2");
        assert_eq!(doc.sections.len(), 1);
        assert_eq!(doc.sections[0].name, "build");
        assert_eq!(
            doc.sections[0].fields.get("CMD").unwrap(),
            "echo \"hello # inline; kept\"\n  && echo \"world\""
        );
        assert_eq!(doc.sections[0].fields.get("REPEAT").unwrap(), "2");
    }

    #[test]
    fn test_ini_duplicate_errors() {
        let dup_sec = "[a]\ncmd = 1\n[a]\ncmd = 2\n";
        assert!(IniDocument::parse_str(dup_sec, "haxrun.ini").is_err());

        let dup_field = "[a]\ncmd = 1\nCMD = 2\n";
        assert!(IniDocument::parse_str(dup_field, "haxrun.ini").is_err());
    }
}
