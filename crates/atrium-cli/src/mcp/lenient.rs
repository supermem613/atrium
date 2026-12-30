use atrium_core::runner::FileOrTextValue;
use serde_json::Value;

pub const RANGE_HINT: &str = r#"startLine must be a positive integer or [start, end] containing exactly two positive integers in ascending order. Use separate fields, for example: {"startLine":2,"endLine":3}"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartLineArg {
  Single(usize),
  Range(usize, usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatternDefect {
  pub index: usize,
  pub pattern: String,
  pub reason: &'static str,
}

pub fn parse_required_nonempty_string(args: &Value, key: &str) -> Result<String, String> {
  match args.get(key) {
    Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
    Some(Value::String(_)) => Err(format!("{key} must be a non-empty string")),
    Some(_) => Err(format!("{key} must be a string")),
    None => Err(format!("{key} is required")),
  }
}

pub fn parse_optional_nonempty_string(args: &Value, key: &str) -> Result<Option<String>, String> {
  match args.get(key) {
    None | Some(Value::Null) => Ok(None),
    Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
    Some(Value::String(_)) => Err(format!("{key} must be a non-empty string")),
    Some(_) => Err(format!("{key} must be a string")),
  }
}

pub fn parse_optional_string(args: &Value, key: &str) -> Result<Option<String>, String> {
  match args.get(key) {
    None | Some(Value::Null) => Ok(None),
    Some(Value::String(s)) => Ok(Some(s.clone())),
    Some(_) => Err(format!("{key} must be a string")),
  }
}

/// Mirrors `lenientInt` from `src/mcp/lenient.ts`:
/// accepts integer JSON numbers or strict `/^-?\d+$/` strings.
pub fn parse_lenient_int(value: &Value) -> Result<i64, String> {
  match value {
    Value::Number(n) => {
      if let Some(i) = n.as_i64() {
        Ok(i)
      } else if let Some(u) = n.as_u64() {
        i64::try_from(u).map_err(|_| "integer out of range".to_string())
      } else if let Some(f) = n.as_f64() {
        if f.is_finite() && f.fract() == 0.0 && f >= (i64::MIN as f64) && f <= (i64::MAX as f64) {
          Ok(f as i64)
        } else {
          Err("expected an integer".to_string())
        }
      } else {
        Err("expected an integer".to_string())
      }
    }
    Value::String(s) => {
      let bytes = s.as_bytes();
      if bytes.is_empty() {
        return Err("expected an integer".to_string());
      }
      let start = if bytes[0] == b'-' { 1 } else { 0 };
      if start == bytes.len() || !bytes[start..].iter().all(|b| b.is_ascii_digit()) {
        return Err("expected an integer".to_string());
      }
      s.parse::<i64>()
        .map_err(|_| "integer out of range".to_string())
    }
    _ => Err("expected an integer".to_string()),
  }
}

pub fn parse_optional_positive_usize(args: &Value, key: &str) -> Result<Option<usize>, String> {
  let Some(val) = args.get(key) else {
    return Ok(None);
  };
  if val.is_null() {
    return Ok(None);
  }
  let n = parse_lenient_int(val).map_err(|e| format!("{key}: {e}"))?;
  if n <= 0 {
    return Err(format!("{key} must be a positive integer"));
  }
  usize::try_from(n)
    .map(Some)
    .map_err(|_| format!("{key} out of range"))
}

pub fn parse_optional_nonneg_usize(args: &Value, key: &str) -> Result<Option<usize>, String> {
  let Some(val) = args.get(key) else {
    return Ok(None);
  };
  if val.is_null() {
    return Ok(None);
  }
  let n = parse_lenient_int(val).map_err(|e| format!("{key}: {e}"))?;
  if n < 0 {
    return Err(format!("{key} must be a non-negative integer"));
  }
  usize::try_from(n)
    .map(Some)
    .map_err(|_| format!("{key} out of range"))
}

pub fn parse_optional_lenient_bool(args: &Value, key: &str) -> Result<Option<bool>, String> {
  let Some(val) = args.get(key) else {
    return Ok(None);
  };
  if val.is_null() {
    return Ok(None);
  }
  match val {
    Value::Bool(b) => Ok(Some(*b)),
    Value::String(s) => match s.as_str() {
      "true" | "1" => Ok(Some(true)),
      "false" | "0" => Ok(Some(false)),
      _ => Err(format!(
        "{key} must be a boolean or \"true\"/\"false\"/\"1\"/\"0\""
      )),
    },
    _ => Err(format!("{key} must be a boolean")),
  }
}

pub fn parse_scalar_or_array_nonempty_strings(
  args: &Value,
  key: &str,
  required: bool,
) -> Result<Option<Vec<String>>, String> {
  let Some(val) = args.get(key) else {
    return if required {
      Err(format!("{key} is required"))
    } else {
      Ok(None)
    };
  };
  if val.is_null() {
    return if required {
      Err(format!("{key} is required"))
    } else {
      Ok(None)
    };
  }
  match val {
    Value::String(s) => {
      if s.is_empty() {
        Err(format!("{key} must be a non-empty string"))
      } else {
        Ok(Some(vec![s.clone()]))
      }
    }
    Value::Array(items) => {
      if items.is_empty() {
        return Err(format!("{key} must be a non-empty array"));
      }
      let mut out = Vec::with_capacity(items.len());
      for item in items {
        match item {
          Value::String(s) if !s.is_empty() => out.push(s.clone()),
          _ => return Err(format!("{key} elements must be non-empty strings")),
        }
      }
      Ok(Some(out))
    }
    _ => Err(format!(
      "{key} must be a non-empty string or non-empty array of strings"
    )),
  }
}

pub fn parse_run_value(value: &Value, field: &str) -> Result<FileOrTextValue, String> {
  match value {
    Value::String(s) => Ok(FileOrTextValue::Text(s.clone())),
    Value::Object(map) => match map.get("file") {
      Some(Value::String(path)) if !path.is_empty() => {
        Ok(FileOrTextValue::File { file: path.clone() })
      }
      _ => Err(format!(
        "{field} object must contain a non-empty 'file' string"
      )),
    },
    _ => Err(format!("{field} must be a string or {{file}} object")),
  }
}

pub fn parse_optional_run_args(args: &Value) -> Result<Vec<FileOrTextValue>, String> {
  let Some(val) = args.get("args") else {
    return Ok(Vec::new());
  };
  if val.is_null() {
    return Ok(Vec::new());
  }
  match val {
    Value::Array(items) => {
      let mut out = Vec::with_capacity(items.len());
      for item in items {
        out.push(parse_run_value(item, "args[]")?);
      }
      Ok(out)
    }
    other => Ok(vec![parse_run_value(other, "args")?]),
  }
}

pub fn parse_optional_run_stdin(args: &Value) -> Result<Option<FileOrTextValue>, String> {
  let Some(val) = args.get("stdin") else {
    return Ok(None);
  };
  if val.is_null() {
    return Ok(None);
  }
  parse_run_value(val, "stdin").map(Some)
}

pub fn parse_optional_start_line(args: &Value) -> Result<Option<StartLineArg>, String> {
  let Some(val) = args.get("startLine") else {
    return Ok(None);
  };
  if val.is_null() {
    return Ok(None);
  }
  if let Value::Array(items) = val {
    if items.len() != 2 {
      return Err(RANGE_HINT.to_string());
    }
    let start = parse_strict_positive_int(&items[0]).ok_or_else(|| RANGE_HINT.to_string())?;
    let end = parse_strict_positive_int(&items[1]).ok_or_else(|| RANGE_HINT.to_string())?;
    if end < start {
      return Err(RANGE_HINT.to_string());
    }
    return Ok(Some(StartLineArg::Range(start, end)));
  }
  let n = parse_lenient_int(val).map_err(|_| RANGE_HINT.to_string())?;
  if n <= 0 {
    return Err(RANGE_HINT.to_string());
  }
  usize::try_from(n)
    .map(|v| Some(StartLineArg::Single(v)))
    .map_err(|_| RANGE_HINT.to_string())
}

fn parse_strict_positive_int(val: &Value) -> Option<usize> {
  let Value::Number(n) = val else {
    return None;
  };
  let i = n.as_i64()?;
  if i <= 0 {
    return None;
  }
  usize::try_from(i).ok()
}

pub fn escape_regexp(pattern: &str) -> String {
  let mut out = String::with_capacity(pattern.len() + 8);
  for ch in pattern.chars() {
    if matches!(
      ch,
      '.' | '*' | '+' | '?' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\'
    ) {
      out.push('\\');
    }
    out.push(ch);
  }
  out
}

pub fn resolve_search_query(patterns: &[String], regex: bool) -> (String, bool) {
  if regex {
    return (patterns.join("|"), true);
  }
  if patterns.len() == 1 {
    return (patterns[0].clone(), false);
  }
  let escaped: Vec<String> = patterns.iter().map(|p| escape_regexp(p)).collect();
  (escaped.join("|"), true)
}

pub fn find_pattern_defect(patterns: &[String]) -> Option<PatternDefect> {
  for (index, pattern) in patterns.iter().enumerate() {
    if let Some(reason) = describe_structural_defect(pattern) {
      return Some(PatternDefect {
        index,
        pattern: pattern.clone(),
        reason,
      });
    }
  }
  None
}

fn may_enable_extended_mode(pattern: &str) -> bool {
  let bytes = pattern.as_bytes();
  let mut i = 0;
  while i + 2 < bytes.len() {
    if bytes[i] == b'(' && bytes[i + 1] == b'?' {
      let mut j = i + 2;
      while j < bytes.len() && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'-') {
        if bytes[j] == b'x' {
          return true;
        }
        j += 1;
      }
    }
    i += 1;
  }
  false
}

fn describe_structural_defect(pattern: &str) -> Option<&'static str> {
  if may_enable_extended_mode(pattern) {
    return None;
  }
  let chars: Vec<char> = pattern.chars().collect();
  let mut group_depth: usize = 0;
  let mut class_open = false;
  let mut class_content_start: usize = 0;
  let mut pos: usize = 0;

  while pos < chars.len() {
    let ch = chars[pos];
    if ch == '\\' {
      if pos + 1 == chars.len() {
        return Some("trailing backslash escapes nothing");
      }
      pos += 2;
      continue;
    }

    if class_open {
      if ch == '[' {
        return None;
      }
      if ch == ']' && pos >= class_content_start {
        class_open = false;
      }
      pos += 1;
      continue;
    }

    if ch == '[' {
      class_open = true;
      class_content_start = if chars.get(pos + 1) == Some(&'^') {
        pos + 2
      } else {
        pos + 1
      };
      if chars.get(class_content_start) == Some(&']') {
        class_content_start += 1;
      }
      pos += 1;
      continue;
    }

    if ch == '(' {
      group_depth += 1;
      pos += 1;
      continue;
    }

    if ch == ')' {
      if group_depth == 0 {
        return Some("unmatched closing parenthesis");
      }
      group_depth -= 1;
    }
    pos += 1;
  }

  if class_open {
    return Some("unclosed character class");
  }
  if group_depth > 0 {
    return Some("unclosed group");
  }
  None
}

#[cfg(test)]
mod tests {
  use super::*;
  use serde_json::json;

  #[test]
  fn lenient_codecs_match_ts_rules() {
    assert_eq!(parse_lenient_int(&json!(42)).unwrap(), 42);
    assert_eq!(parse_lenient_int(&json!("42")).unwrap(), 42);
    assert_eq!(parse_lenient_int(&json!("-7")).unwrap(), -7);
    assert!(parse_lenient_int(&json!("42.5")).is_err());
    assert!(parse_lenient_int(&json!(" 42 ")).is_err());

    assert_eq!(
      parse_optional_lenient_bool(&json!({"regex": "true"}), "regex").unwrap(),
      Some(true)
    );
    assert_eq!(
      parse_optional_lenient_bool(&json!({"regex": "0"}), "regex").unwrap(),
      Some(false)
    );
    assert!(parse_optional_lenient_bool(&json!({"regex": "yes"}), "regex").is_err());

    assert_eq!(
      parse_optional_start_line(&json!({"startLine": [2, 5]})).unwrap(),
      Some(StartLineArg::Range(2, 5))
    );
    assert!(parse_optional_start_line(&json!({"startLine": [5, 2]})).is_err());
  }

  #[test]
  fn pattern_defect_scanner_matches_ts_behavior() {
    assert!(find_pattern_defect(&["(?i)alpha".to_string()]).is_none());
    assert!(find_pattern_defect(&["(?x) ( # comment".to_string()]).is_none());
    let d = find_pattern_defect(&["ok".to_string(), "[unclosed".to_string()]).unwrap();
    assert_eq!(d.index, 1);
    assert_eq!(d.reason, "unclosed character class");
  }
}
