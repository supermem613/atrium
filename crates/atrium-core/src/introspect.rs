use std::collections::{HashMap, VecDeque};
use std::fs;
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::artifacts::OutputValue;
use crate::runner::{
  resolve_tool_path, run_executable, FileOrTextValue, RunExecutableInput, StartExecutableRunOptions,
};

pub const INTROSPECTION_TIMEOUT_MS: u64 = 30_000;
pub const HELP_INLINE_BYTES: usize = 4_000;
const MAX_INTROSPECT_CACHE_ENTRIES: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IntrospectError {
  pub code: String,
  pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IntrospectToolResult {
  pub ok: bool,
  pub tool: String,
  pub timing_ms: u64,
  pub source: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub data: Option<Value>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub text: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub stdout: Option<OutputValue>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub stderr: Option<OutputValue>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub error: Option<IntrospectError>,
}

/// Minimal outcome returned by the runner when probing `schema` or `--help`.
#[derive(Debug, Clone)]
pub struct ProbeRunOutcome {
  pub ok: bool,
  pub stdout: Option<OutputValue>,
  pub stderr: Option<OutputValue>,
  pub error: Option<IntrospectError>,
}

struct IntrospectCache {
  entries: HashMap<String, IntrospectToolResult>,
  order: VecDeque<String>,
}

impl IntrospectCache {
  fn new() -> Self {
    Self {
      entries: HashMap::with_capacity(MAX_INTROSPECT_CACHE_ENTRIES),
      order: VecDeque::with_capacity(MAX_INTROSPECT_CACHE_ENTRIES),
    }
  }

  fn get(&self, key: &str) -> Option<IntrospectToolResult> {
    self.entries.get(key).cloned()
  }

  fn insert(&mut self, key: String, value: IntrospectToolResult) {
    if let std::collections::hash_map::Entry::Occupied(mut existing) =
      self.entries.entry(key.clone())
    {
      existing.insert(value);
      return;
    }
    if self.entries.len() >= MAX_INTROSPECT_CACHE_ENTRIES {
      if let Some(oldest) = self.order.pop_front() {
        self.entries.remove(&oldest);
      }
    }
    self.order.push_back(key.clone());
    self.entries.insert(key, value);
  }
}

fn introspect_cache() -> &'static Mutex<IntrospectCache> {
  static CACHE: OnceLock<Mutex<IntrospectCache>> = OnceLock::new();
  CACHE.get_or_init(|| Mutex::new(IntrospectCache::new()))
}

pub fn clear_introspect_cache() {
  if let Ok(mut cache) = introspect_cache().lock() {
    cache.entries.clear();
    cache.order.clear();
  }
}

/// Build an mtime+size+cwd validated cache key for an already-resolved executable path.
pub fn build_executable_cache_key(resolved_exe_path: &str, cwd: &str) -> Option<String> {
  let meta = fs::metadata(resolved_exe_path).ok()?;
  if !meta.is_file() {
    return None;
  }
  let mtime_nanos = meta
    .modified()
    .ok()
    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
    .map(|d| d.as_nanos())
    .unwrap_or(0);
  Some(format!(
    "{}:{}:{}:{}",
    resolved_exe_path,
    meta.len(),
    mtime_nanos,
    cwd
  ))
}

/// Introspect an executable by probing `schema` (JSON) then `--help`, with
/// mtime+size+cwd validated caching.
pub fn introspect_tool(
  tool: &str,
  cwd: Option<&str>,
  options: StartExecutableRunOptions,
) -> IntrospectToolResult {
  let effective_cwd = cwd.map(str::to_owned).or_else(|| {
    std::env::current_dir()
      .ok()
      .map(|p| p.to_string_lossy().into_owned())
  });
  let cache_key = resolve_tool_path(tool).and_then(|resolved| {
    build_executable_cache_key(&resolved, effective_cwd.as_deref().unwrap_or(""))
  });

  introspect_tool_with_runner(tool, cache_key.as_deref(), |t, probe_args, timeout_ms| {
    let input = RunExecutableInput {
      tool: t.to_string(),
      args: probe_args
        .iter()
        .map(|s| FileOrTextValue::Text((*s).to_string()))
        .collect(),
      cwd: cwd.map(str::to_owned),
      stdin: None,
      timeout_ms: Some(timeout_ms),
    };
    match run_executable(&input, options.clone()) {
      Ok(res) => ProbeRunOutcome {
        ok: res.ok,
        stdout: res.stdout,
        stderr: res.stderr,
        error: res.error.map(|e| IntrospectError {
          code: e.code,
          message: e.message,
        }),
      },
      Err(err) => ProbeRunOutcome {
        ok: false,
        stdout: None,
        stderr: None,
        error: Some(IntrospectError {
          code: "SpawnError".to_string(),
          message: err.to_string(),
        }),
      },
    }
  })
}

pub fn introspect_tool_with_runner<F>(
  tool: &str,
  cache_key: Option<&str>,
  mut run_probe: F,
) -> IntrospectToolResult
where
  F: FnMut(&str, &[&str], u64) -> ProbeRunOutcome,
{
  let started = Instant::now();

  if let Some(key) = cache_key {
    if let Ok(cache) = introspect_cache().lock() {
      if let Some(mut cached) = cache.get(key) {
        // Verify any spilled artifact file still exists before returning a cached result.
        let stdout_valid = match &cached.stdout {
          Some(OutputValue::File(f)) => fs::metadata(&f.file).is_ok(),
          _ => true,
        };
        if stdout_valid {
          cached.tool = tool.to_string();
          cached.timing_ms = started.elapsed().as_millis() as u64;
          return cached;
        }
      }
    }
  }

  let schema_result = run_probe(tool, &["schema"], INTROSPECTION_TIMEOUT_MS);
  if schema_result.ok {
    if let Some(schema_text) = read_output_text(schema_result.stdout.as_ref()) {
      if let Ok(parsed) = serde_json::from_str::<Value>(&schema_text) {
        let result = IntrospectToolResult {
          ok: true,
          tool: tool.to_string(),
          timing_ms: started.elapsed().as_millis() as u64,
          source: "schema".to_string(),
          data: Some(parsed),
          text: None,
          stdout: schema_result.stdout,
          stderr: schema_result.stderr,
          error: None,
        };
        store_cache(cache_key, &result);
        return result;
      }
    }
  }

  let help_result = run_probe(tool, &["--help"], INTROSPECTION_TIMEOUT_MS);
  if help_result.ok {
    if let Some(help_text) = read_output_text(help_result.stdout.as_ref()) {
      let result = IntrospectToolResult {
        ok: true,
        tool: tool.to_string(),
        timing_ms: started.elapsed().as_millis() as u64,
        source: "help".to_string(),
        data: None,
        text: Some(trim_help(&help_text)),
        stdout: help_result.stdout,
        stderr: help_result.stderr,
        error: None,
      };
      store_cache(cache_key, &result);
      return result;
    }
  }

  IntrospectToolResult {
    ok: false,
    tool: tool.to_string(),
    timing_ms: started.elapsed().as_millis() as u64,
    source: "none".to_string(),
    data: None,
    text: None,
    stdout: None,
    stderr: None,
    error: Some(
      help_result
        .error
        .or(schema_result.error)
        .unwrap_or_else(|| IntrospectError {
          code: "IntrospectionFailed".to_string(),
          message: "Tool did not return JSON from `schema` or help from `--help`.".to_string(),
        }),
    ),
  }
}

fn store_cache(cache_key: Option<&str>, result: &IntrospectToolResult) {
  if let Some(key) = cache_key {
    if let Ok(mut cache) = introspect_cache().lock() {
      cache.insert(key.to_string(), result.clone());
    }
  }
}

fn read_output_text(output: Option<&OutputValue>) -> Option<String> {
  match output? {
    OutputValue::Inline(text) => Some(text.clone()),
    OutputValue::File(file_ref) => fs::read_to_string(&file_ref.file).ok(),
  }
}

pub fn trim_help(help_text: &str) -> String {
  if help_text.len() <= HELP_INLINE_BYTES {
    return help_text.to_string();
  }
  let mut cut = HELP_INLINE_BYTES;
  while cut > 0 && !help_text.is_char_boundary(cut) {
    cut -= 1;
  }
  format!(
    "{}\n[help truncated. Full output is in stdout.file]",
    &help_text[..cut]
  )
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::sync::atomic::{AtomicUsize, Ordering};

  #[test]
  fn returns_json_schema_when_schema_probe_succeeds() {
    let result = introspect_tool_with_runner("sd", None, |_tool, args, _timeout| {
      assert_eq!(args, &["schema"]);
      ProbeRunOutcome {
        ok: true,
        stdout: Some(OutputValue::Inline(
          r#"{"commands":["status"]}"#.to_string(),
        )),
        stderr: Some(OutputValue::Inline(String::new())),
        error: None,
      }
    });

    assert!(result.ok);
    assert_eq!(result.source, "schema");
    assert_eq!(
      result.data,
      Some(serde_json::json!({ "commands": ["status"] }))
    );
  }

  #[test]
  fn falls_back_to_trimmed_help_and_caches_by_key() {
    clear_introspect_cache();
    let calls = AtomicUsize::new(0);
    let long_help = "a".repeat(5_000);

    let first = introspect_tool_with_runner("node", Some("test-key-node-v1"), |_tool, args, _| {
      calls.fetch_add(1, Ordering::Relaxed);
      if args == ["schema"] {
        ProbeRunOutcome {
          ok: false,
          stdout: None,
          stderr: None,
          error: Some(IntrospectError {
            code: "NonZeroExit".to_string(),
            message: "exit 1".to_string(),
          }),
        }
      } else {
        ProbeRunOutcome {
          ok: true,
          stdout: Some(OutputValue::Inline(long_help.clone())),
          stderr: Some(OutputValue::Inline(String::new())),
          error: None,
        }
      }
    });

    assert!(first.ok);
    assert_eq!(first.source, "help");
    assert!(first
      .text
      .as_deref()
      .expect("text")
      .contains("[help truncated. Full output is in stdout.file]"));
    assert_eq!(calls.load(Ordering::Relaxed), 2);

    // Second call with same cache key must not re-run any probes
    let second = introspect_tool_with_runner("node", Some("test-key-node-v1"), |_, _, _| {
      calls.fetch_add(1, Ordering::Relaxed);
      unreachable!("cache hit must skip probe execution")
    });
    assert!(second.ok);
    assert_eq!(second.source, "help");
    assert_eq!(calls.load(Ordering::Relaxed), 2);
  }

  #[test]
  fn returns_none_with_help_error_when_both_probes_fail() {
    let result = introspect_tool_with_runner("missing-tool", None, |_, args, _| {
      let code = if args == ["schema"] {
        "SchemaFailed"
      } else {
        "SpawnError"
      };
      ProbeRunOutcome {
        ok: false,
        stdout: None,
        stderr: None,
        error: Some(IntrospectError {
          code: code.to_string(),
          message: "nope".to_string(),
        }),
      }
    });

    assert!(!result.ok);
    assert_eq!(result.source, "none");
    assert_eq!(result.error.expect("error").code, "SpawnError");
  }
}
