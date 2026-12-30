use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use atrium_core::background::{
  cancel_background_run, run_executable_with_handoff, run_search_with_handoff,
  wait_for_background_run, DEFAULT_REQUEST_SAFE_RESPONSE_BUDGET_MS, DEFAULT_WAIT_TIMEOUT_MS,
};
use atrium_core::introspect::introspect_tool;
use atrium_core::queue::{ExecutionQueue, DEFAULT_MAX_CONCURRENT_EXECUTIONS};
use atrium_core::read::{read_text_file_slice, ReadTextFileSliceInput, ReadTextFileSliceOptions};
use atrium_core::runner::{ExecutionQueueOption, RunExecutableInput, StartExecutableRunOptions};
use atrium_core::search::{
  configure_content_search_excludes, glob_is_code_only, search_content_cached, search_files_cached,
  ContentSearchOptions, FilesSearchOptions, Narrower,
};
use serde_json::{json, Value};

use crate::mcp::lenient::{
  find_pattern_defect, parse_optional_lenient_bool, parse_optional_nonempty_string,
  parse_optional_nonneg_usize, parse_optional_positive_usize, parse_optional_run_args,
  parse_optional_run_stdin, parse_optional_start_line, parse_optional_string,
  parse_required_nonempty_string, parse_scalar_or_array_nonempty_strings, resolve_search_query,
  StartLineArg,
};

pub const SURFACE_ORDER: &[&str] = &["core", "read", "search"];
pub const REQUIRED_SURFACES: &[&str] = &["core"];
pub const DEFAULT_SEARCH_TIMEOUT_MS: u64 = 59_000;

pub const SURFACE_OPTION_DESCRIPTION: &str =
  "Comma-separated Atrium surfaces to enable (core is required). Repeatable. Defaults to all surfaces.";

pub const SEARCH_REPOSITORY_EXCLUDE_OPTION_DESCRIPTION: &str =
  "Replace the default repository metadata exclusions. Repeat the flag for multiple patterns.";

const ALL_OPTION_DESCRIPTION: &str =
  "Search every folder, including generated ones such as node_modules and gitignored build output. Accepts a boolean or the strings \"true\"/\"false\". Defaults to false.";

const FILE_MAX_OPTION_DESCRIPTION: &str =
  "Native produced-result cap: maximum number of file paths to return. Truncation is reported.";

const CONTENT_MAX_OPTION_DESCRIPTION: &str =
  "Native produced-result cap: maximum number of matches to return. Truncation is reported.";

#[derive(Debug, Clone)]
pub struct ResolvedSurfaceSelection {
  pub surfaces: Vec<&'static str>,
  pub tool_names: Vec<&'static str>,
  pub is_default: bool,
}

pub fn parse_surface_arg(value: &str, previous: &mut Vec<String>) {
  for entry in value.split(',') {
    let trimmed = entry.trim();
    if !trimmed.is_empty() {
      previous.push(trimmed.to_string());
    }
  }
}

pub fn parse_search_repository_exclude_arg(
  value: &str,
  previous: &mut Vec<String>,
) -> Result<(), String> {
  let trimmed = value.trim();
  if trimmed.is_empty() {
    return Err("--search-repository-exclude requires a non-empty pattern".to_string());
  }
  previous.push(trimmed.to_string());
  Ok(())
}

pub fn resolve_surface_selection(
  selection: Option<&[String]>,
) -> Result<ResolvedSurfaceSelection, String> {
  let Some(items) = selection else {
    let surfaces = SURFACE_ORDER.to_vec();
    let tool_names = surfaces
      .iter()
      .flat_map(|s| tools_for_surface(s).iter().copied())
      .collect();
    return Ok(ResolvedSurfaceSelection {
      surfaces,
      tool_names,
      is_default: true,
    });
  };

  for name in items {
    if !SURFACE_ORDER.contains(&name.as_str()) {
      return Err(format!(
        "Unknown Atrium surface \"{name}\". Known surfaces: {}.",
        SURFACE_ORDER.join(", ")
      ));
    }
  }
  for required in REQUIRED_SURFACES {
    if !items.iter().any(|item| item == required) {
      return Err(format!(
        "Atrium surface \"{required}\" is required and cannot be disabled."
      ));
    }
  }

  let selected_set: HashSet<&str> = items.iter().map(|s| s.as_str()).collect();
  let surfaces: Vec<&'static str> = SURFACE_ORDER
    .iter()
    .copied()
    .filter(|name| selected_set.contains(name))
    .collect();
  let tool_names = surfaces
    .iter()
    .flat_map(|s| tools_for_surface(s).iter().copied())
    .collect();
  let is_default = surfaces.len() == SURFACE_ORDER.len();
  Ok(ResolvedSurfaceSelection {
    surfaces,
    tool_names,
    is_default,
  })
}

pub fn tools_for_surface(surface: &str) -> &'static [&'static str] {
  match surface {
    "core" => &["schema", "run", "operation-wait", "operation-cancel"],
    "read" => &["read"],
    "search" => &["grep", "grep-code", "find-files"],
    _ => &[],
  }
}

pub struct ToolCallOutput {
  pub value: Value,
  pub is_error: bool,
}

impl ToolCallOutput {
  pub fn ok(value: Value) -> Self {
    Self {
      value,
      is_error: false,
    }
  }

  pub fn error(value: Value) -> Self {
    Self {
      value,
      is_error: true,
    }
  }

  pub fn to_mcp_result(&self) -> Value {
    let text = serde_json::to_string(&self.value).unwrap_or_else(|_| "{}".to_string());
    if self.is_error {
      json!({
        "content": [{ "type": "text", "text": text }],
        "isError": true
      })
    } else {
      json!({
        "content": [{ "type": "text", "text": text }]
      })
    }
  }
}

pub struct SurfaceRuntime {
  pub queue: Arc<ExecutionQueue>,
  pub background_handoff_after_ms: u64,
  pub wait_timeout_ms: u64,
  pub content_default_excludes: Vec<String>,
  pub enabled_tools: HashSet<&'static str>,
}

impl SurfaceRuntime {
  pub fn new(
    surfaces: &[&'static str],
    repository_excludes: Option<&[String]>,
    background_handoff_after_ms: Option<u64>,
    wait_timeout_ms: Option<u64>,
  ) -> Self {
    let enabled_tools = surfaces
      .iter()
      .flat_map(|s| tools_for_surface(s).iter().copied())
      .collect();
    Self {
      queue: ExecutionQueue::new(DEFAULT_MAX_CONCURRENT_EXECUTIONS),
      background_handoff_after_ms: background_handoff_after_ms
        .unwrap_or(DEFAULT_REQUEST_SAFE_RESPONSE_BUDGET_MS),
      wait_timeout_ms: wait_timeout_ms.unwrap_or(DEFAULT_WAIT_TIMEOUT_MS),
      content_default_excludes: configure_content_search_excludes(repository_excludes),
      enabled_tools,
    }
  }
}

pub fn list_tool_definitions(surfaces: &[&str]) -> Vec<Value> {
  let mut tools = Vec::new();
  for &surface in surfaces {
    for &tool_name in tools_for_surface(surface) {
      if let Some(def) = tool_definition(tool_name) {
        tools.push(def);
      }
    }
  }
  tools
}

pub fn tool_definition(name: &str) -> Option<Value> {
  let def = match name {
    "schema" => json!({
      "name": "schema",
      "title": "Describe a CLI invocation shape",
      "description": "Discover a CLI invocation shape by running `<tool> schema` and parsing JSON. Falls back to `<tool> --help`. Also describes Atrium's own verbs when tool names one, such as atrium-grep or atrium.read. Prefer this over scraping help through powershell.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "tool": {
            "type": "string",
            "minLength": 1,
            "description": "Binary name or executable path to describe, or an Atrium verb such as atrium-grep, atrium-read, or atrium-run."
          }
        },
        "required": ["tool"]
      }
    }),
    "run" => json!({
      "name": "run",
      "title": "Run a CLI or executable",
      "description": "Execute named CLIs with structured args and structured JSON returns. Results and initial handoffs disclose the original tool, args, and optional cwd in invocation without redaction. File references stay references; stdin and resolved file contents are not echoed. At the fixed 10-second handoff, returns a durable operationId and nextCheck. When atrium-waiter is available, start one background waiter; otherwise call operation-wait directly to terminal.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "tool": {
            "type": "string",
            "minLength": 1,
            "description": "Binary name on PATH or executable path. Shells such as pwsh, powershell, bash, cmd, sh, and zsh are denied."
          },
          "args": {
            "description": "Argument vector. Accepts a single value coerced to exactly one argument, never shell-split, or an array of values. Use {file} to replace that argument with UTF-8 file contents. Do not pass a shell command string. Example: \"status\" or [\"status\"].",
            "anyOf": [
              { "type": "string" },
              {
                "type": "object",
                "properties": { "file": { "type": "string", "minLength": 1 } },
                "required": ["file"]
              },
              {
                "type": "array",
                "items": {
                  "anyOf": [
                    { "type": "string" },
                    {
                      "type": "object",
                      "properties": { "file": { "type": "string", "minLength": 1 } },
                      "required": ["file"]
                    }
                  ]
                }
              }
            ]
          },
          "cwd": {
            "type": "string",
            "description": "Working directory for the process."
          },
          "stdin": {
            "description": "Optional stdin content. Use {file} to read UTF-8 stdin content from a file.",
            "anyOf": [
              { "type": "string" },
              {
                "type": "object",
                "properties": { "file": { "type": "string", "minLength": 1 } },
                "required": ["file"]
              }
            ]
          }
        },
        "required": ["tool"]
      }
    }),
    "operation-wait" => json!({
      "name": "operation-wait",
      "title": "Wait for a durable operation",
      "description": "Wait briefly for a durable operation handed off by any Atrium tool. Returns the terminal result when complete. If still running, returns status continue with the same operationId and nextCheck. The parent should use atrium-waiter instead of fixed polling; direct reattachment is the fallback.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "operationId": {
            "type": "string",
            "minLength": 1,
            "description": "Durable operationId returned by an Atrium tool handoff."
          }
        },
        "required": ["operationId"]
      }
    }),
    "operation-cancel" => json!({
      "name": "operation-cancel",
      "title": "Cancel a durable operation",
      "description": "Cancel a durable Atrium-owned background operation and terminate its owned process tree. Returns alreadyTerminal when the operation is already finished, or an error without killing unverified PIDs.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "operationId": {
            "type": "string",
            "minLength": 1,
            "description": "Durable operationId returned by an Atrium tool handoff."
          }
        },
        "required": ["operationId"]
      }
    }),
    "read" => json!({
      "name": "read",
      "title": "Read text file range",
      "description": "Read a UTF-8 text file with deterministic line-range clamping or byte-range paging. Successful reads always return ok, path, range, meta, content, and nextRead; nextRead is null when there is no continuation. Oversized line-mode results preserve the file-backed artifact in content and return a byte-mode nextRead against content.file with startByte 0, countBytes 8192, and snapshot. The read payload stays inline when it fits the output contract and otherwise uses Atrium's {file, bytes} value contract.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "path": {
            "type": "string",
            "minLength": 1,
            "description": "File path to read."
          },
          "startLine": {
            "description": "First 1-based line to read. Accepts an integer, a numeric string, or [start, end] as an inclusive range of two positive integers. Defaults to 1. A range cannot be combined with endLine or count. Canonical example: {\"startLine\":2,\"endLine\":3}.",
            "anyOf": [
              { "type": "integer", "minimum": 1 },
              {
                "type": "array",
                "minItems": 2,
                "maxItems": 2,
                "items": { "type": "integer", "minimum": 1 }
              }
            ]
          },
          "endLine": {
            "type": "integer",
            "minimum": 1,
            "description": "Last 1-based line to read. Accepts an integer or a numeric string. Mutually exclusive with count."
          },
          "count": {
            "type": "integer",
            "minimum": 1,
            "description": "Maximum number of lines to read. Accepts an integer or a numeric string. Mutually exclusive with endLine."
          },
          "startByte": {
            "type": "integer",
            "minimum": 0,
            "description": "First byte offset to read for byte-mode paging. Accepts an integer or a numeric string."
          },
          "countBytes": {
            "type": "integer",
            "minimum": 1,
            "description": "Maximum number of bytes to read for byte-mode paging. Accepts an integer or a numeric string."
          },
          "snapshot": {
            "type": "string",
            "description": "Optional snapshot token for stale byte-page continuation rejection."
          }
        },
        "required": ["path"]
      }
    }),
    "grep" => content_search_tool_definition(
      "grep",
      "Grep files",
      "Content search across the filesystem, including hidden and gitignored files. When glob matches only code extensions, such as **/*.rs, it skips generated folders and says so in warnings; set all true to include them. Without such a glob it searches everything. Pass query as one pattern string or an array of patterns to match any of. Set regex true to treat patterns as regular expressions. For ignore-aware code search prefer grep-code.",
    ),
    "grep-code" => content_search_tool_definition(
      "grep-code",
      "Grep code",
      "Ignore-aware content search that skips hidden, gitignored, and vendor files. Pass query as one pattern string or an array of patterns to match any of. Set regex true to treat patterns as regular expressions. Prefer this first for symbols, APIs, tests, command handlers, error strings, and docs related to code.",
    ),
    "find-files" => json!({
      "name": "find-files",
      "title": "Find files",
      "description": "List file paths under a root, filtered by glob and exclude. Path discovery only; it never reads file contents. Includes hidden and gitignored files, but skips generated folders: node_modules, repository metadata (.git, and .sd next to it), and build output that Git ignores. Warnings name the skipped build and vendor folders. It searches them when the root or glob names one, when nothing else matches, or when all is true. The tool exposes glob but not a type option.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "root": {
            "type": "string",
            "minLength": 1,
            "description": "Root path to list files from."
          },
          "glob": {
            "type": "string",
            "minLength": 1,
            "description": "Optional glob to constrain the listing by path or name."
          },
          "all": {
            "type": "boolean",
            "description": ALL_OPTION_DESCRIPTION
          },
          "exclude": {
            "description": "Optional exclude pattern or patterns applied as negated globs.",
            "anyOf": [
              { "type": "string", "minLength": 1 },
              { "type": "array", "minItems": 1, "items": { "type": "string", "minLength": 1 } }
            ]
          },
          "max": {
            "type": "integer",
            "minimum": 1,
            "description": format!("{FILE_MAX_OPTION_DESCRIPTION} Accepts an integer or a numeric string. Example: 5 or \"5\".")
          }
        },
        "required": ["root"]
      }
    }),
    _ => return None,
  };
  Some(def)
}

fn content_search_tool_definition(name: &str, title: &str, description: &str) -> Value {
  let mut definition = json!({
    "name": name,
    "title": title,
    "description": description,
    "inputSchema": {
      "type": "object",
      "properties": {
        "root": {
          "type": "string",
          "minLength": 1,
          "description": "Directory to search from. Required unless path is an absolute file."
        },
        "query": {
          "description": "A search pattern, or an array of patterns to match any of. Accepts a single string or a non-empty array. A string matches literally; an array is combined into one alternation. Set regex true to treat patterns as regular expressions. Example: \"needle\" or [\"alpha\", \"beta\"].",
          "anyOf": [
            { "type": "string", "minLength": 1 },
            { "type": "array", "minItems": 1, "items": { "type": "string", "minLength": 1 } }
          ]
        },
        "regex": {
          "type": "boolean",
          "description": "Treat the patterns as regular expressions. Accepts a boolean or the strings \"true\"/\"false\". Defaults to false, which matches patterns literally."
        },
        "path": {
          "type": "string",
          "minLength": 1,
          "description": "Optional single file to restrict the search to. An absolute path may be used without root. A relative path is joined to root."
        },
        "glob": {
          "type": "string",
          "minLength": 1,
          "description": "Optional glob to constrain the search by path or name."
        },
        "exclude": {
          "description": "Optional exclude pattern or patterns applied as negated globs.",
          "anyOf": [
            { "type": "string", "minLength": 1 },
            { "type": "array", "minItems": 1, "items": { "type": "string", "minLength": 1 } }
          ]
        },
        "max": {
          "type": "integer",
          "minimum": 1,
          "description": format!("{CONTENT_MAX_OPTION_DESCRIPTION} Accepts an integer or a numeric string. Example: 5 or \"5\".")
        }
      },
      "required": ["query"]
    }
  });
  // `grep-code` always applies the ignore rules, so it does not take this option.
  if name == "grep" {
    definition["inputSchema"]["properties"]["all"] =
      json!({ "type": "boolean", "description": ALL_OPTION_DESCRIPTION });
  }
  definition
}

fn atrium_verb_description(name: &str) -> Option<Value> {
  let def = tool_definition(name)?;
  let required: HashSet<&str> = def["inputSchema"]["required"]
    .as_array()
    .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
    .unwrap_or_default();
  let mut parameters = Vec::new();
  if let Some(props) = def["inputSchema"]["properties"].as_object() {
    for (param_name, schema) in props {
      parameters.push(json!({
        "name": param_name,
        "required": required.contains(param_name.as_str()),
        "description": schema.get("description").and_then(|d| d.as_str()).unwrap_or("")
      }));
    }
  }
  Some(json!({
    "name": def["name"],
    "title": def["title"],
    "description": def["description"],
    "parameters": parameters
  }))
}

pub fn describe_tool_or_atrium_verb(tool: &str, queue: Option<Arc<ExecutionQueue>>) -> Value {
  let start = Instant::now();
  for prefix in ["atrium-", "atrium."] {
    if let Some(verb_name) = tool.strip_prefix(prefix) {
      if let Some(desc) = atrium_verb_description(verb_name) {
        return json!({
          "ok": true,
          "tool": tool,
          "timingMs": start.elapsed().as_millis() as u64,
          "source": "atrium",
          "data": desc
        });
      }
    }
  }

  let exec_opts = StartExecutableRunOptions {
    execution_queue: match queue {
      Some(q) => ExecutionQueueOption::Custom(q),
      None => ExecutionQueueOption::Default,
    },
    ..Default::default()
  };
  let mut introspected = introspect_tool(tool, None, exec_opts);
  if introspected.ok {
    // The schema is already a JSON value and can exceed 100 KB. Move it into the result, because
    // `to_value` would rebuild every node.
    let data = introspected.data.take();
    let mut value = serde_json::to_value(introspected).unwrap_or_else(|_| json!({ "ok": false }));
    if let (Some(object), Some(data)) = (value.as_object_mut(), data) {
      object.insert("data".to_string(), data);
    }
    return value;
  }

  if let Some(desc) = atrium_verb_description(tool) {
    let err_code = introspected
      .error
      .as_ref()
      .map(|e| e.code.as_str())
      .unwrap_or("IntrospectionFailed");
    let err_msg = introspected
      .error
      .as_ref()
      .map(|e| e.message.as_str())
      .unwrap_or("Introspection failed.");
    return json!({
      "ok": true,
      "tool": tool,
      "timingMs": start.elapsed().as_millis() as u64,
      "source": "atrium",
      "data": desc,
      "executableError": {
        "code": err_code,
        "message": format!("{err_msg} This name also matches an Atrium verb, described above. Pass atrium-{tool} to address the verb unambiguously.")
      }
    });
  }

  let all_verbs: Vec<String> = SURFACE_ORDER
    .iter()
    .flat_map(|s| tools_for_surface(s).iter())
    .map(|name| format!("atrium-{name}"))
    .collect();
  let mut val = serde_json::to_value(&introspected).unwrap_or_else(|_| json!({ "ok": false }));
  let err_code = introspected
    .error
    .as_ref()
    .map(|e| e.code.as_str())
    .unwrap_or("IntrospectionFailed");
  let err_msg = introspected
    .error
    .as_ref()
    .map(|e| e.message.as_str())
    .unwrap_or("Introspection failed.");
  val["error"] = json!({
    "code": err_code,
    "message": format!(
      "{err_msg} The tool field names an external executable on PATH or an executable path, not an Atrium verb. To describe an Atrium verb instead, pass its namespaced name: {}.",
      all_verbs.join(", ")
    )
  });
  val
}

pub fn dispatch_tool_call(
  runtime: &SurfaceRuntime,
  tool_name: &str,
  args: &Value,
  default_cwd: Option<String>,
) -> Result<ToolCallOutput, String> {
  if !runtime.enabled_tools.contains(tool_name) {
    return Err(format!("Unknown or disabled Atrium tool: {tool_name}"));
  }
  if !args.is_object() && !args.is_null() {
    return Err("Tool arguments must be a JSON object".to_string());
  }
  let empty = json!({});
  let args = if args.is_null() { &empty } else { args };

  match tool_name {
    "schema" => {
      let tool = parse_required_nonempty_string(args, "tool")?;
      let result = describe_tool_or_atrium_verb(&tool, Some(Arc::clone(&runtime.queue)));
      Ok(ToolCallOutput::ok(result))
    }
    "run" => handle_run(runtime, args, default_cwd),
    "operation-wait" => {
      let operation_id = parse_required_nonempty_string(args, "operationId")?;
      let res = wait_for_background_run(&operation_id, Some(runtime.wait_timeout_ms));
      Ok(ToolCallOutput::ok(
        serde_json::to_value(res).unwrap_or_else(|_| json!({ "ok": false })),
      ))
    }
    "operation-cancel" => {
      let operation_id = parse_required_nonempty_string(args, "operationId")?;
      let res = cancel_background_run(&operation_id);
      Ok(ToolCallOutput::ok(
        serde_json::to_value(res).unwrap_or_else(|_| json!({ "ok": false })),
      ))
    }
    "read" => handle_read(args),
    "grep" => handle_content_search(runtime, args, true),
    "grep-code" => handle_content_search(runtime, args, false),
    "find-files" => handle_find_files(runtime, args),
    _ => Err(format!("Unknown tool: {tool_name}")),
  }
}

fn handle_run(
  runtime: &SurfaceRuntime,
  args: &Value,
  default_cwd: Option<String>,
) -> Result<ToolCallOutput, String> {
  let tool = parse_required_nonempty_string(args, "tool")?;
  let run_args = parse_optional_run_args(args)?;
  let caller_cwd = parse_optional_string(args, "cwd")?;
  let stdin = parse_optional_run_stdin(args)?;

  let invocation = match &caller_cwd {
    Some(c) => json!({ "tool": tool, "args": run_args, "cwd": c }),
    None => json!({ "tool": tool, "args": run_args }),
  };

  let effective_cwd = caller_cwd.or(default_cwd);
  let start = Instant::now();

  let input = RunExecutableInput {
    tool: tool.clone(),
    args: run_args,
    cwd: effective_cwd,
    stdin,
    timeout_ms: None,
  };
  let exec_opts = StartExecutableRunOptions {
    execution_queue: ExecutionQueueOption::Custom(Arc::clone(&runtime.queue)),
    ..Default::default()
  };

  match run_executable_with_handoff(&input, Some(runtime.background_handoff_after_ms), exec_opts) {
    Ok(outcome) => {
      let mut value = serde_json::to_value(outcome).unwrap_or_else(|_| json!({ "ok": false }));
      if let Some(obj) = value.as_object_mut() {
        obj.insert("invocation".to_string(), invocation);
      }
      Ok(ToolCallOutput::ok(value))
    }
    Err(err) => Ok(ToolCallOutput::error(json!({
      "ok": false,
      "tool": tool,
      "timingMs": start.elapsed().as_millis() as u64,
      "error": {
        "code": "InputFileError",
        "message": err.to_string()
      },
      "invocation": invocation
    }))),
  }
}

fn handle_read(args: &Value) -> Result<ToolCallOutput, String> {
  let path = parse_required_nonempty_string(args, "path")?;
  let start_line_arg = parse_optional_start_line(args)?;
  let end_line = parse_optional_positive_usize(args, "endLine")?;
  let count = parse_optional_positive_usize(args, "count")?;
  let start_byte = parse_optional_nonneg_usize(args, "startByte")?;
  let count_bytes = parse_optional_positive_usize(args, "countBytes")?;
  let snapshot = parse_optional_string(args, "snapshot")?;

  let (start_line, effective_end_line) = match start_line_arg {
    None => (None, end_line),
    Some(StartLineArg::Single(s)) => (Some(s), end_line),
    Some(StartLineArg::Range(s, e)) => {
      if end_line.is_some() || count.is_some() {
        return Ok(ToolCallOutput::ok(json!({
          "ok": false,
          "status": "invalid-args",
          "path": path,
          "hint": "startLine: [start, end] cannot be combined with endLine or count. Retry with correctedRequest to read the tuple range.",
          "correctedRequest": {
            "path": path,
            "startLine": s,
            "endLine": e
          }
        })));
      }
      (Some(s), Some(e))
    }
  };

  match read_text_file_slice(
    &ReadTextFileSliceInput {
      path: path.clone(),
      start_line: start_line.map(|v| v as i64),
      end_line: effective_end_line.map(|v| v as i64),
      count: count.map(|v| v as i64),
      start_byte: start_byte.map(|v| v as i64),
      count_bytes: count_bytes.map(|v| v as i64),
      snapshot,
    },
    ReadTextFileSliceOptions::default(),
  ) {
    Ok(res) => Ok(ToolCallOutput::ok(
      serde_json::to_value(res).unwrap_or_else(|_| json!({ "ok": false })),
    )),
    Err(err) => Ok(ToolCallOutput::error(json!({
      "ok": false,
      "status": "error",
      "path": path,
      "error": { "code": "ReadError", "message": err.to_string() }
    }))),
  }
}

fn resolve_grep_search_root(root: Option<&str>, path: Option<&str>) -> Option<PathBuf> {
  if let Some(p) = path {
    let pb = Path::new(p);
    if pb.is_absolute() {
      return Some(pb.to_path_buf());
    }
    return root.map(|r| Path::new(r).join(pb));
  }
  root.map(PathBuf::from)
}

fn format_search_error(message: &str, timing_ms: u64, root: Option<&str>) -> Value {
  let code = if message.to_ascii_lowercase().starts_with("invalid root:") {
    "InvalidRoot"
  } else {
    "SearchError"
  };
  match root {
    Some(r) => json!({
      "ok": false,
      "error": { "code": code, "message": message },
      "timingMs": timing_ms,
      "root": r
    }),
    None => json!({
      "ok": false,
      "error": { "code": code, "message": message },
      "timingMs": timing_ms
    }),
  }
}

/// How many skipped folders a warning names. The count covers the rest.
const MAX_NAMED_SKIPPED_FOLDERS: usize = 5;

fn name_folders(folders: &[String]) -> String {
  let mut names = folders[..folders.len().min(MAX_NAMED_SKIPPED_FOLDERS)].join(", ");
  if folders.len() > MAX_NAMED_SKIPPED_FOLDERS {
    names.push_str(&format!(
      " and {} more",
      folders.len() - MAX_NAMED_SKIPPED_FOLDERS
    ));
  }
  names
}

/// Runs a search that can skip generated folders and returns a warning about what it skipped. If
/// nothing matches, it searches everything, so that an empty result is true for the whole root.
fn search_narrowed<T>(
  narrow: Option<Arc<Narrower>>,
  excludes: &[String],
  start: Instant,
  search: impl Fn(Option<Arc<Narrower>>, u64) -> Result<T, String>,
  can_retry: impl Fn(&T) -> bool,
  is_empty: impl Fn(&T) -> bool,
) -> Result<(T, Option<String>), String> {
  let outcome = search(narrow.clone(), DEFAULT_SEARCH_TIMEOUT_MS)?;
  let skipped = narrow.map(|n| n.skipped(excludes)).unwrap_or_default();
  if skipped.is_empty() {
    return Ok((outcome, None));
  }
  // Almost every root has repository metadata. A notice on each call would hide the useful ones.
  let is_metadata = |dir: &str| matches!(dir.rsplit('/').next(), Some(".git" | ".sd"));
  let notable: Vec<String> = skipped
    .iter()
    .filter(|dir| !is_metadata(dir))
    .cloned()
    .collect();
  if is_empty(&outcome) && can_retry(&outcome) {
    let elapsed = start.elapsed().as_millis() as u64;
    // A timeout of 0 means "stop at once", so keep at least 1 ms.
    let remaining = DEFAULT_SEARCH_TIMEOUT_MS.saturating_sub(elapsed).max(1);
    let full = search(None, remaining)?;
    let warning = (!is_empty(&full)).then(|| {
      let names = name_folders(if notable.is_empty() {
        &skipped
      } else {
        &notable
      });
      format!("nothing matched outside generated folders ({names}), so Atrium searched them too")
    });
    return Ok((full, warning));
  }
  let notice = (!notable.is_empty()).then(|| {
    format!(
      "skipped generated folders: {}. Set all true to include them.",
      name_folders(&notable)
    )
  });
  Ok((outcome, notice))
}

fn handle_content_search(
  runtime: &SurfaceRuntime,
  args: &Value,
  all: bool,
) -> Result<ToolCallOutput, String> {
  let root = parse_optional_nonempty_string(args, "root")?;
  let patterns = parse_scalar_or_array_nonempty_strings(args, "query", true)?.unwrap_or_default();
  let regex = parse_optional_lenient_bool(args, "regex")?.unwrap_or(false);
  let path = parse_optional_nonempty_string(args, "path")?;
  let glob = parse_optional_nonempty_string(args, "glob")?;
  let exclude = parse_scalar_or_array_nonempty_strings(args, "exclude", false)?;
  let max = parse_optional_positive_usize(args, "max")?;
  // `grep-code` has its own scope. A plain `grep` is narrowed only when the glob asks for code.
  let can_narrow = all
    && !parse_optional_lenient_bool(args, "all")?.unwrap_or(false)
    && glob.as_deref().is_some_and(glob_is_code_only);

  if regex {
    if let Some(defect) = find_pattern_defect(&patterns) {
      let msg = if patterns.len() == 1 {
        format!(
          "Regex pattern is invalid: {}. Fix {}, or omit regex to match it literally.",
          defect.reason,
          serde_json::to_string(&defect.pattern).unwrap_or_default()
        )
      } else {
        format!(
          "Regex pattern at index {} of {} is invalid: {}. Atrium joins array elements into one alternation, so the search engine would have reported a composite pattern you never wrote. Fix {}, or omit regex to match every element literally.",
          defect.index,
          patterns.len(),
          defect.reason,
          serde_json::to_string(&defect.pattern).unwrap_or_default()
        )
      };
      return Ok(ToolCallOutput::ok(json!({
        "ok": false,
        "error": {
          "code": "InvalidPatternElement",
          "index": defect.index,
          "pattern": defect.pattern,
          "message": msg
        }
      })));
    }
  }

  let Some(search_root) = resolve_grep_search_root(root.as_deref(), path.as_deref()) else {
    return Ok(ToolCallOutput::ok(json!({
      "ok": false,
      "error": {
        "code": "MissingSearchLocation",
        "message": "provide root, or an absolute path"
      }
    })));
  };

  let (resolved_query, resolved_regex) = resolve_search_query(&patterns, regex);
  let base_excludes = if all {
    Vec::new()
  } else {
    runtime.content_default_excludes.clone()
  };
  let root_display = search_root.to_string_lossy().into_owned();
  let handoff_ms = runtime.background_handoff_after_ms;

  let result = run_search_with_handoff(handoff_ms, move || {
    let start = Instant::now();
    let meta = match fs::metadata(&search_root) {
      Ok(m) => m,
      Err(err) => {
        return format_search_error(
          &format!("invalid root: {err}"),
          start.elapsed().as_millis() as u64,
          Some(&root_display),
        );
      }
    };
    let (effective_root, root_is_file, root_name) = if meta.is_file() {
      let parent = search_root
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
      let name = search_root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned());
      (parent, true, name)
    } else {
      (search_root.clone(), false, None)
    };

    let mut combined_excludes = base_excludes.clone();
    if let Some(user_ex) = &exclude {
      for ex in user_ex {
        let norm = if ex.starts_with('!') {
          ex.clone()
        } else {
          format!("!{ex}")
        };
        if !combined_excludes.contains(&norm) {
          combined_excludes.push(norm);
        }
      }
    }

    let narrow = (can_narrow && !root_is_file)
      .then(|| Narrower::for_search(&effective_root, glob.as_deref()))
      .flatten();
    let options = ContentSearchOptions {
      root: effective_root,
      query: resolved_query,
      regex: resolved_regex,
      all,
      globs: glob.map(|g| vec![g]),
      excludes: if combined_excludes.is_empty() {
        None
      } else {
        Some(combined_excludes)
      },
      type_defs: None,
      type_select: None,
      type_negate: None,
      max,
      timeout_ms: Some(DEFAULT_SEARCH_TIMEOUT_MS),
      perf: false,
      root_is_file,
      root_name,
      priority_lanes: !resolved_regex,
      narrow: None,
    };

    let searched = search_narrowed(
      narrow,
      exclude.as_deref().unwrap_or_default(),
      start,
      |narrow, timeout_ms| {
        let options = ContentSearchOptions {
          narrow,
          timeout_ms: Some(timeout_ms),
          ..options.clone()
        };
        search_content_cached(&options, &base_excludes)
      },
      |outcome| !outcome.timed_out,
      |outcome| outcome.matches.is_empty(),
    );
    match searched {
      Ok((outcome, skip_warning)) => {
        let mut warnings = Vec::from_iter(skip_warning);
        if outcome.timed_out {
          warnings.push(format!(
            "search stopped after {DEFAULT_SEARCH_TIMEOUT_MS} ms"
          ));
        }
        if outcome.truncated {
          warnings.push("search output was truncated".to_string());
        }
        json!({
          "kind": "content",
          "matches": outcome.matches,
          "warnings": warnings,
          "timingMs": start.elapsed().as_millis() as u64
        })
      }
      Err(err) => format_search_error(
        &err,
        start.elapsed().as_millis() as u64,
        Some(&root_display),
      ),
    }
  });

  Ok(ToolCallOutput::ok(result))
}

fn handle_find_files(runtime: &SurfaceRuntime, args: &Value) -> Result<ToolCallOutput, String> {
  let root = parse_required_nonempty_string(args, "root")?;
  let glob = parse_optional_nonempty_string(args, "glob")?;
  let exclude = parse_scalar_or_array_nonempty_strings(args, "exclude", false)?;
  let max = parse_optional_positive_usize(args, "max")?;
  let all = parse_optional_lenient_bool(args, "all")?.unwrap_or(false);
  let handoff_ms = runtime.background_handoff_after_ms;

  let result = run_search_with_handoff(handoff_ms, move || {
    let start = Instant::now();
    let root_path = PathBuf::from(&root);
    let meta = match fs::metadata(&root_path) {
      Ok(m) => m,
      Err(err) => {
        return format_search_error(
          &format!("invalid root: {err}"),
          start.elapsed().as_millis() as u64,
          Some(&root),
        );
      }
    };
    let (effective_root, root_is_file, root_name) = if meta.is_file() {
      let parent = root_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
      let name = root_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned());
      (parent, true, name)
    } else {
      (root_path, false, None)
    };

    let narrow = (!all && !root_is_file)
      .then(|| Narrower::for_search(&effective_root, glob.as_deref()))
      .flatten();
    let norm_excludes = exclude.clone().map(|list| {
      list
        .into_iter()
        .map(|ex| {
          if ex.starts_with('!') {
            ex
          } else {
            format!("!{ex}")
          }
        })
        .collect::<Vec<_>>()
    });

    let options = FilesSearchOptions {
      root: effective_root,
      all: true,
      globs: glob.map(|g| vec![g]),
      excludes: norm_excludes,
      max,
      timeout_ms: Some(DEFAULT_SEARCH_TIMEOUT_MS),
      perf: false,
      root_is_file,
      root_name,
      narrow: None,
    };

    let searched = search_narrowed(
      narrow,
      exclude.as_deref().unwrap_or_default(),
      start,
      |narrow, timeout_ms| {
        let options = FilesSearchOptions {
          narrow,
          timeout_ms: Some(timeout_ms),
          ..options.clone()
        };
        search_files_cached(&options, &[])
      },
      |outcome| !outcome.timed_out,
      |outcome| outcome.paths.is_empty(),
    );
    match searched {
      Ok((outcome, skip_warning)) => {
        let mut warnings = Vec::from_iter(skip_warning);
        if outcome.timed_out {
          warnings.push(format!(
            "search stopped after {DEFAULT_SEARCH_TIMEOUT_MS} ms"
          ));
        }
        if outcome.truncated {
          warnings.push("search output was truncated".to_string());
        }
        let matches: Vec<Value> = outcome
          .paths
          .into_iter()
          .map(|p| json!({ "path": p }))
          .collect();
        json!({
          "kind": "files",
          "matches": matches,
          "warnings": warnings,
          "timingMs": start.elapsed().as_millis() as u64
        })
      }
      Err(err) => format_search_error(&err, start.elapsed().as_millis() as u64, Some(&root)),
    }
  });

  Ok(ToolCallOutput::ok(result))
}
