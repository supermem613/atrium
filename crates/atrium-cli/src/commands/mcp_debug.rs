use std::time::Instant;

use serde_json::{json, Map, Value};

use crate::mcp::surfaces::{dispatch_tool_call, SurfaceRuntime};

fn emit_debug_output(
  tool_name: &str,
  mut payload: Value,
  perf: bool,
  elapsed_ms: f64,
) -> Result<(), String> {
  if perf {
    if let Value::Object(ref mut map) = payload {
      map.insert(
        "perf".to_string(),
        json!({
          "tool": tool_name,
          "elapsedMs": (elapsed_ms * 1000.0).round() / 1000.0,
          "mode": "in-process-native",
        }),
      );
    }
  }
  println!(
    "{}",
    serde_json::to_string_pretty(&payload).map_err(|e| format!("serialize failed: {e}"))?
  );
  Ok(())
}

fn dispatch_local(tool_name: &str, arguments: Value, perf: bool) -> Result<(), String> {
  let start = Instant::now();
  let runtime = SurfaceRuntime::new(&["core", "read", "search"], None, None, None);
  let output = dispatch_tool_call(&runtime, tool_name, &arguments, None)?;
  let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
  emit_debug_output(tool_name, output.value, perf, elapsed_ms)
}

pub fn run_mcp_schema(args: &[String]) -> Result<(), String> {
  let mut perf = false;
  let mut tool: Option<String> = None;
  for arg in args {
    match arg.as_str() {
      "--perf" => perf = true,
      "-h" | "--help" => {
        println!("Usage: atrium mcp-schema <tool> [--perf]");
        return Ok(());
      }
      other if other.starts_with('-') => return Err(format!("unknown option: {other}")),
      other => {
        if tool.is_none() {
          tool = Some(other.to_string());
        } else {
          return Err(format!("unexpected extra argument: {other}"));
        }
      }
    }
  }
  let tool = tool.ok_or_else(|| "missing required <tool> argument".to_string())?;
  dispatch_local("schema", json!({ "tool": tool }), perf)
}

pub fn run_mcp_run(args: &[String]) -> Result<(), String> {
  let mut perf = false;
  let mut cwd: Option<String> = None;
  let mut stdin_text: Option<String> = None;
  let mut stdin_file: Option<String> = None;
  let mut tool: Option<String> = None;
  let mut tool_args: Vec<String> = Vec::new();
  let mut i = 0;

  while i < args.len() {
    let arg = &args[i];
    if tool.is_none() && (arg == "-h" || arg == "--help") {
      println!("Usage: atrium mcp-run <tool> [--cwd <path>] [--stdin <text>] [--stdin-file <path>] [--perf] [--] [args...]");
      println!("Use -- to pass all following arguments to the tool unchanged.");
      return Ok(());
    }
    match arg.as_str() {
      "--" if tool.is_some() => {
        tool_args.extend_from_slice(&args[i + 1..]);
        break;
      }
      "--perf" => {
        perf = true;
        i += 1;
      }
      "--cwd" => {
        cwd = Some(
          args
            .get(i + 1)
            .ok_or_else(|| "--cwd requires a value".to_string())?
            .clone(),
        );
        i += 2;
      }
      "--stdin" => {
        stdin_text = Some(
          args
            .get(i + 1)
            .ok_or_else(|| "--stdin requires a value".to_string())?
            .clone(),
        );
        i += 2;
      }
      "--stdin-file" => {
        stdin_file = Some(
          args
            .get(i + 1)
            .ok_or_else(|| "--stdin-file requires a value".to_string())?
            .clone(),
        );
        i += 2;
      }
      "--request-timeout-ms" => {
        let _ = args
          .get(i + 1)
          .ok_or_else(|| "--request-timeout-ms requires a value".to_string())?;
        i += 2;
      }
      _ => {
        if tool.is_none() {
          tool = Some(arg.clone());
        } else {
          tool_args.push(arg.clone());
        }
        i += 1;
      }
    }
  }

  let tool = tool.ok_or_else(|| "missing required <tool> argument".to_string())?;
  let mut obj = Map::new();
  obj.insert("tool".to_string(), json!(tool));
  obj.insert("args".to_string(), json!(tool_args));
  if let Some(c) = cwd {
    obj.insert("cwd".to_string(), json!(c));
  }
  if let Some(file) = stdin_file {
    obj.insert("stdin".to_string(), json!({ "file": file }));
  } else if let Some(text) = stdin_text {
    obj.insert("stdin".to_string(), json!(text));
  }

  dispatch_local("run", Value::Object(obj), perf)
}

pub fn run_mcp_operation_wait(args: &[String]) -> Result<(), String> {
  let mut perf = false;
  let mut op_id: Option<String> = None;
  for arg in args {
    match arg.as_str() {
      "--perf" => perf = true,
      "-h" | "--help" => {
        println!("Usage: atrium mcp-operation-wait <operationId> [--perf]");
        return Ok(());
      }
      other if other.starts_with('-') => return Err(format!("unknown option: {other}")),
      other => op_id = Some(other.to_string()),
    }
  }
  let op_id = op_id.ok_or_else(|| "missing required <operationId> argument".to_string())?;
  dispatch_local("operation-wait", json!({ "operationId": op_id }), perf)
}

pub fn run_mcp_operation_cancel(args: &[String]) -> Result<(), String> {
  let mut perf = false;
  let mut op_id: Option<String> = None;
  for arg in args {
    match arg.as_str() {
      "--perf" => perf = true,
      "-h" | "--help" => {
        println!("Usage: atrium mcp-operation-cancel <operationId> [--perf]");
        return Ok(());
      }
      other if other.starts_with('-') => return Err(format!("unknown option: {other}")),
      other => op_id = Some(other.to_string()),
    }
  }
  let op_id = op_id.ok_or_else(|| "missing required <operationId> argument".to_string())?;
  dispatch_local("operation-cancel", json!({ "operationId": op_id }), perf)
}

pub fn run_mcp_read(args: &[String]) -> Result<(), String> {
  let mut perf = false;
  let mut path: Option<String> = None;
  let mut obj = Map::new();
  let mut i = 0;

  while i < args.len() {
    match args[i].as_str() {
      "--perf" => {
        perf = true;
        i += 1;
      }
      "--start-line" => {
        let v = args
          .get(i + 1)
          .ok_or_else(|| "--start-line requires a value".to_string())?;
        obj.insert("startLine".to_string(), json!(v));
        i += 2;
      }
      "--end-line" => {
        let v = args
          .get(i + 1)
          .ok_or_else(|| "--end-line requires a value".to_string())?;
        obj.insert("endLine".to_string(), json!(v));
        i += 2;
      }
      "--count" => {
        let v = args
          .get(i + 1)
          .ok_or_else(|| "--count requires a value".to_string())?;
        obj.insert("count".to_string(), json!(v));
        i += 2;
      }
      "--start-byte" => {
        let v = args
          .get(i + 1)
          .ok_or_else(|| "--start-byte requires a value".to_string())?;
        obj.insert("startByte".to_string(), json!(v));
        i += 2;
      }
      "--count-bytes" => {
        let v = args
          .get(i + 1)
          .ok_or_else(|| "--count-bytes requires a value".to_string())?;
        obj.insert("countBytes".to_string(), json!(v));
        i += 2;
      }
      "--snapshot" => {
        let v = args
          .get(i + 1)
          .ok_or_else(|| "--snapshot requires a value".to_string())?;
        obj.insert("snapshot".to_string(), json!(v));
        i += 2;
      }
      "-h" | "--help" => {
        println!("Usage: atrium mcp-read <path> [--start-line N] [--end-line N] [--start-byte N] [--count-bytes N] [--snapshot TOKEN] [--perf]");
        return Ok(());
      }
      other if other.starts_with('-') => return Err(format!("unknown option: {other}")),
      other => {
        path = Some(other.to_string());
        i += 1;
      }
    }
  }

  let path = path.ok_or_else(|| "missing required <path> argument".to_string())?;
  obj.insert("path".to_string(), json!(path));
  dispatch_local("read", Value::Object(obj), perf)
}

pub fn run_mcp_find_files(args: &[String]) -> Result<(), String> {
  let mut perf = false;
  let mut root: Option<String> = None;
  let mut obj = Map::new();
  let mut i = 0;

  while i < args.len() {
    match args[i].as_str() {
      "--perf" => {
        perf = true;
        i += 1;
      }
      "--all" => {
        obj.insert("all".to_string(), json!(true));
        i += 1;
      }
      "--glob" => {
        let v = args
          .get(i + 1)
          .ok_or_else(|| "--glob requires a value".to_string())?;
        obj.insert("glob".to_string(), json!(v));
        i += 2;
      }
      "--exclude" => {
        let v = args
          .get(i + 1)
          .ok_or_else(|| "--exclude requires a value".to_string())?;
        obj.insert("exclude".to_string(), json!(v));
        i += 2;
      }
      "--max" => {
        let v = args
          .get(i + 1)
          .ok_or_else(|| "--max requires a value".to_string())?;
        obj.insert("max".to_string(), json!(v));
        i += 2;
      }
      "-h" | "--help" => {
        println!("Usage: atrium mcp-find-files <root> [--glob PATTERN] [--exclude PATTERN] [--max N] [--all] [--perf]");
        return Ok(());
      }
      other if other.starts_with('-') => return Err(format!("unknown option: {other}")),
      other => {
        root = Some(other.to_string());
        i += 1;
      }
    }
  }

  let root = root.ok_or_else(|| "missing required <root> argument".to_string())?;
  obj.insert("root".to_string(), json!(root));
  dispatch_local("find-files", Value::Object(obj), perf)
}

pub fn run_mcp_grep(args: &[String], tool_name: &str) -> Result<(), String> {
  let mut perf = false;
  let mut root: Option<String> = None;
  let mut queries: Vec<String> = Vec::new();
  let mut obj = Map::new();
  let mut i = 0;

  while i < args.len() {
    match args[i].as_str() {
      "--perf" => {
        perf = true;
        i += 1;
      }
      "--all" if tool_name == "grep" => {
        obj.insert("all".to_string(), json!(true));
        i += 1;
      }
      "--regex" => {
        obj.insert("regex".to_string(), json!(true));
        i += 1;
      }
      "--query" => {
        i += 1;
        let start_q = queries.len();
        while i < args.len() && !args[i].starts_with('-') {
          queries.push(args[i].clone());
          i += 1;
        }
        if queries.len() == start_q {
          return Err("--query requires at least one pattern".to_string());
        }
      }
      "--glob" => {
        let v = args
          .get(i + 1)
          .ok_or_else(|| "--glob requires a value".to_string())?;
        obj.insert("glob".to_string(), json!(v));
        i += 2;
      }
      "--exclude" => {
        let v = args
          .get(i + 1)
          .ok_or_else(|| "--exclude requires a value".to_string())?;
        obj.insert("exclude".to_string(), json!(v));
        i += 2;
      }
      "--max" => {
        let v = args
          .get(i + 1)
          .ok_or_else(|| "--max requires a value".to_string())?;
        obj.insert("max".to_string(), json!(v));
        i += 2;
      }
      "-h" | "--help" => {
        let all = if tool_name == "grep" { " [--all]" } else { "" };
        println!("Usage: atrium mcp-{tool_name} <root> --query <patterns...> [--regex] [--glob PATTERN] [--exclude PATTERN] [--max N]{all} [--perf]");
        return Ok(());
      }
      other if other.starts_with('-') => return Err(format!("unknown option: {other}")),
      other => {
        root = Some(other.to_string());
        i += 1;
      }
    }
  }

  let root = root.ok_or_else(|| "missing required <root> argument".to_string())?;
  if queries.is_empty() {
    return Err("missing required --query <pattern>".to_string());
  }
  obj.insert("root".to_string(), json!(root));
  if queries.len() == 1 {
    obj.insert("query".to_string(), json!(queries[0]));
  } else {
    obj.insert("query".to_string(), json!(queries));
  }
  dispatch_local(tool_name, Value::Object(obj), perf)
}
