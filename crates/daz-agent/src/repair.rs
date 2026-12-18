//! Automatic repair of malformed tool-call arguments.
//!
//! Models emit broken JSON surprisingly often (code fences, trailing
//! commas, prose around the object). Repairing instead of failing keeps the
//! agent moving; when repair is impossible, the error message tells the
//! model exactly what shape was expected.

/// Parse tool arguments, applying increasingly aggressive repairs.
pub fn repair_tool_args(raw: &str) -> Result<serde_json::Value, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Err(empty_args_error());
    }
    let stripped = strip_code_fence(t);
    let candidates = [
        stripped.clone(),
        extract_json_object(&stripped).unwrap_or_default(),
    ];
    for c in candidates {
        if c.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&c) {
            return Ok(v);
        }
        let fixed = fix_trailing_commas(&c);
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&fixed) {
            return Ok(v);
        }
    }
    Err(format!(
        "Could not parse tool arguments as JSON. Send a single JSON object matching the tool schema, e.g. {{\"path\": \"index.html\", \"content\": \"...\"}}. Raw input started with: {}",
        preview(raw)
    ))
}

fn preview(raw: &str) -> String {
    let t: String = raw.chars().take(80).collect();
    t.replace('\n', "\\n")
}

fn empty_args_error() -> String {
    "Tool arguments were empty. Send a JSON object matching the tool schema.".to_string()
}

/// Remove ```json ... ``` fences (with or without a language tag).
fn strip_code_fence(t: &str) -> String {
    let t = t.trim();
    if let Some(rest) = t.strip_prefix("```") {
        let rest = rest.trim_start_matches(|c: char| c.is_ascii_alphanumeric());
        let rest = rest.strip_prefix('\n').unwrap_or(rest);
        let rest = rest.strip_suffix("```").unwrap_or(rest);
        return rest.trim().to_string();
    }
    t.to_string()
}

/// Slice the first balanced JSON object out of surrounding prose.
fn extract_json_object(t: &str) -> Option<String> {
    let start = t.find('{')?;
    let bytes = t.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if escaped {
            escaped = false;
            continue;
        }
        match b {
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            b'{' if !in_string => depth += 1,
            b'}' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    return Some(t[start..=i].to_string());
                }
            }
            _ => {}
        }
    }
    None
}

/// Remove trailing commas before `}` or `]`.
fn fix_trailing_commas(t: &str) -> String {
    let bytes = t.as_bytes();
    let mut out = String::with_capacity(t.len());
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            out.push(b as char);
            continue;
        }
        match b {
            b'\\' if in_string => {
                escaped = true;
                out.push(b as char);
            }
            b'"' => {
                in_string = !in_string;
                out.push(b as char);
            }
            b',' if !in_string => {
                let mut j = i + 1;
                while j < bytes.len() && (bytes[j] as char).is_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && (bytes[j] == b'}' || bytes[j] == b']') {
                    // drop the comma
                } else {
                    out.push(b as char);
                }
            }
            _ => out.push(b as char),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn valid_passthrough() {
        let v = repair_tool_args(r#"{"path": "a.txt"}"#).unwrap();
        assert_eq!(v, json!({"path": "a.txt"}));
    }

    #[test]
    fn strips_code_fences() {
        let v = repair_tool_args("```json\n{\"path\": \"a.txt\"}\n```").unwrap();
        assert_eq!(v, json!({"path": "a.txt"}));
        let v = repair_tool_args("```\n{\"a\": 1}\n```").unwrap();
        assert_eq!(v, json!({"a": 1}));
    }

    #[test]
    fn fixes_trailing_commas_nested() {
        let v = repair_tool_args(r#"{"a": 1, "b": [1, 2,],}"#).unwrap();
        assert_eq!(v, json!({"a": 1, "b": [1, 2]}));
    }

    #[test]
    fn extracts_from_prose() {
        let v = repair_tool_args("Sure! Here are the arguments:\n{\"path\": \"x.js\", \"content\": \"let s = \\\"{}\\\";\"}\nLet me know.").unwrap();
        assert_eq!(v, json!({"path": "x.js", "content": "let s = \"{}\";"}));
    }

    #[test]
    fn braces_inside_strings_do_not_confuse_extractor() {
        let v = repair_tool_args("{\"a\": \"{ not a brace\"}").unwrap();
        assert_eq!(v, json!({"a": "{ not a brace"}));
    }

    #[test]
    fn garbage_gets_actionable_error() {
        let err = repair_tool_args("not json at all").unwrap_err();
        assert!(err.contains("JSON object matching the tool schema"));
        assert!(err.contains("not json"));
        assert!(repair_tool_args("").is_err());
    }
}
