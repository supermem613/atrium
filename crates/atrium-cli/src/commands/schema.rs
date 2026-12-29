use serde_json::{json, Value};

use crate::mcp::surfaces::{
  SEARCH_REPOSITORY_EXCLUDE_OPTION_DESCRIPTION, SURFACE_OPTION_DESCRIPTION,
};

const FILE_MAX_DESC: &str =
  "Native produced-result cap: maximum number of file paths to return. Truncation is reported.";
const CONTENT_MAX_DESC: &str =
  "Native produced-result cap: maximum number of matches to return. Truncation is reported.";
const ALL_DESC: &str =
  "Search every folder, including generated ones such as node_modules and gitignored build output.";
const PERF_DESC: &str =
  "Emit a CLI-only detailed report for this single CLI rerun. Normal MCP responses stay token-light.";

pub fn command_specs() -> Vec<Value> {
  vec![
    json!({
      "path": ["doctor"],
      "summary": "Verify environment and configuration.",
      "effect": "read",
      "input": {
        "positionals": [],
        "flags": [
          { "name": "--json", "type": "boolean", "summary": "Emit machine-readable JSON instead of human output." }
        ]
      },
      "output": { "documented": true, "schema": "HealthCheckResult[]" },
      "examples": ["doctor --json"]
    }),
    json!({
      "path": ["schema"],
      "summary": "Emit the machine-readable command catalog.",
      "effect": "read",
      "input": {
        "positionals": ["path"],
        "flags": [
          { "name": "--summary", "type": "boolean", "summary": "Return only version, command count, and command paths." }
        ]
      },
      "output": { "documented": true, "schema": "CommandCatalog" },
      "examples": ["schema", "schema doctor --summary"]
    }),
    json!({
      "path": ["mcp-config"],
      "summary": "Emit MCP config JSON for registering Atrium with Copilot CLI.",
      "effect": "read",
      "input": {
        "positionals": [],
        "flags": [
          { "name": "--surface", "type": "string", "summary": SURFACE_OPTION_DESCRIPTION },
          { "name": "--search-repository-exclude", "type": "string", "summary": SEARCH_REPOSITORY_EXCLUDE_OPTION_DESCRIPTION }
        ]
      },
      "output": { "documented": true, "schema": "McpConfig" },
      "examples": ["mcp-config"]
    }),
    json!({
      "path": ["mcp-server"],
      "summary": "Start the Atrium stdio MCP server.",
      "effect": "local",
      "input": {
        "positionals": [],
        "flags": [
          { "name": "--surface", "type": "string", "summary": SURFACE_OPTION_DESCRIPTION },
          { "name": "--search-repository-exclude", "type": "string", "summary": SEARCH_REPOSITORY_EXCLUDE_OPTION_DESCRIPTION }
        ]
      },
      "output": { "documented": false, "schema": "MCP stdio transport" },
      "examples": ["mcp-server"]
    }),
    json!({
      "path": ["mcp-schema"],
      "summary": "Investigate an MCP schema call locally; rerun through the Atrium CLI with --perf for a CLI-only detailed trace.",
      "effect": "read",
      "input": {
        "positionals": ["tool"],
        "flags": [
          { "name": "--perf", "type": "boolean", "summary": PERF_DESC }
        ]
      },
      "output": { "documented": true, "schema": "AtriumMcpSchemaResult" },
      "examples": ["mcp-schema node", "mcp-schema node --perf"]
    }),
    json!({
      "path": ["mcp-run"],
      "summary": "Investigate an MCP run call locally; rerun through the Atrium CLI with --perf for a CLI-only detailed trace.",
      "effect": "local",
      "input": {
        "positionals": ["tool", "args"],
        "flags": [
          { "name": "--cwd", "type": "string", "summary": "Working directory for the command." },
          { "name": "--stdin", "type": "string", "summary": "stdin content to pass to the command." },
          { "name": "--stdin-file", "type": "string", "summary": "Read stdin content from a UTF-8 file." },
          { "name": "--request-timeout-ms", "type": "number", "summary": "MCP client request timeout in milliseconds. Debug command only." },
          { "name": "--perf", "type": "boolean", "summary": PERF_DESC }
        ]
      },
      "output": { "documented": true, "schema": "AtriumMcpRunResult" },
      "examples": ["mcp-run node --version", "mcp-run node --version --perf"]
    }),
    json!({
      "path": ["mcp-operation-wait"],
      "summary": "Investigate a durable operation wait locally; rerun through the Atrium CLI with --perf for a CLI-only detailed trace.",
      "effect": "read",
      "input": {
        "positionals": ["operationId"],
        "flags": [
          { "name": "--perf", "type": "boolean", "summary": PERF_DESC }
        ]
      },
      "output": { "documented": true, "schema": "AtriumOperationWaitResult" },
      "examples": ["mcp-operation-wait op_123"]
    }),
    json!({
      "path": ["mcp-operation-cancel"],
      "summary": "Investigate a durable operation cancel locally; rerun through the Atrium CLI with --perf for a CLI-only detailed trace.",
      "effect": "write",
      "input": {
        "positionals": ["operationId"],
        "flags": [
          { "name": "--perf", "type": "boolean", "summary": PERF_DESC }
        ]
      },
      "output": { "documented": true, "schema": "AtriumOperationCancelResult" },
      "examples": ["mcp-operation-cancel op_123"]
    }),
    json!({
      "path": ["mcp-read"],
      "summary": "Investigate an MCP read call locally; rerun through the Atrium CLI with --perf for a CLI-only detailed trace.",
      "effect": "read",
      "input": {
        "positionals": ["path"],
        "flags": [
          { "name": "--start-line", "type": "number", "summary": "1-based line number to start the read window." },
          { "name": "--end-line", "type": "number", "summary": "1-based line number to end the read window." },
          { "name": "--start-byte", "type": "number", "summary": "Byte offset to start the read window." },
          { "name": "--count-bytes", "type": "number", "summary": "Maximum number of bytes to read." },
          { "name": "--snapshot", "type": "string", "summary": "Snapshot token for byte-page continuation rejection." },
          { "name": "--perf", "type": "boolean", "summary": PERF_DESC }
        ]
      },
      "output": { "documented": true, "schema": "AtriumReadResult" },
      "examples": ["mcp-read README.md --start-line 1 --end-line 40"]
    }),
    json!({
      "path": ["mcp-find-files"],
      "summary": "Investigate an MCP find-files call locally with Atrium's native file discovery; rerun with --perf for a CLI-only detailed trace.",
      "effect": "read",
      "input": {
        "positionals": ["root"],
        "flags": [
          { "name": "--glob", "type": "string", "summary": "Glob pattern to match files." },
          { "name": "--exclude", "type": "string", "summary": "Glob pattern to exclude." },
          { "name": "--max", "type": "number", "summary": FILE_MAX_DESC },
          { "name": "--all", "type": "boolean", "summary": ALL_DESC },
          { "name": "--perf", "type": "boolean", "summary": PERF_DESC }
        ]
      },
      "output": { "documented": true, "schema": "AtriumFindFilesResult" },
      "examples": ["mcp-find-files . --glob **/*.rs --max 20"]
    }),
    json!({
      "path": ["mcp-grep"],
      "summary": "Investigate an MCP grep call locally with Atrium's in-process native search; rerun with --perf for a CLI-only detailed trace.",
      "effect": "read",
      "input": {
        "positionals": ["root"],
        "flags": [
          { "name": "--query", "type": "string", "summary": "One or more query patterns to match." },
          { "name": "--regex", "type": "boolean", "summary": "Treat query patterns as regular expressions." },
          { "name": "--glob", "type": "string", "summary": "Glob pattern to constrain searched paths." },
          { "name": "--exclude", "type": "string", "summary": "Glob pattern to exclude." },
          { "name": "--max", "type": "number", "summary": CONTENT_MAX_DESC },
          { "name": "--all", "type": "boolean", "summary": ALL_DESC },
          { "name": "--perf", "type": "boolean", "summary": PERF_DESC }
        ]
      },
      "output": { "documented": true, "schema": "AtriumGrepResult" },
      "examples": ["mcp-grep /tmp --query alpha --max 5", "mcp-grep /tmp --perf"]
    }),
    json!({
      "path": ["mcp-grep-code"],
      "summary": "Investigate an MCP grep-code call locally with Atrium's native ignore-aware search; rerun with --perf for a CLI-only detailed trace.",
      "effect": "read",
      "input": {
        "positionals": ["root"],
        "flags": [
          { "name": "--query", "type": "string", "summary": "One or more query patterns to match." },
          { "name": "--regex", "type": "boolean", "summary": "Treat query patterns as regular expressions." },
          { "name": "--glob", "type": "string", "summary": "Glob pattern to constrain searched paths." },
          { "name": "--exclude", "type": "string", "summary": "Glob pattern to exclude." },
          { "name": "--max", "type": "number", "summary": CONTENT_MAX_DESC },
          { "name": "--perf", "type": "boolean", "summary": PERF_DESC }
        ]
      },
      "output": { "documented": true, "schema": "AtriumGrepCodeResult" },
      "examples": ["mcp-grep-code /tmp --query alpha --max 5", "mcp-grep-code /tmp --perf"]
    }),
    json!({
      "path": ["install-plugin"],
      "summary": "Install the Atrium Copilot CLI plugin from this checkout.",
      "effect": "write",
      "input": {
        "positionals": [],
        "flags": [
          { "name": "--json", "type": "boolean", "summary": "Emit machine-readable JSON instead of human output." }
        ]
      },
      "output": { "documented": true, "schema": "PluginInstallResult" },
      "examples": ["install-plugin --json"]
    }),
    json!({
      "path": ["update"],
      "summary": "Self-update this atrium checkout with auto-detected sd or git pull and native Rust rebuild.",
      "effect": "write",
      "input": {
        "positionals": [],
        "flags": [
          { "name": "--json", "type": "boolean", "summary": "Emit machine-readable JSON instead of human output." }
        ]
      },
      "output": { "documented": true, "schema": "UpdateResult" },
      "examples": ["update --json"]
    }),
  ]
}

fn path_matches_prefix(spec: &Value, prefix: &[String]) -> bool {
  let Some(arr) = spec.get("path").and_then(Value::as_array) else {
    return false;
  };
  if prefix.len() > arr.len() {
    return false;
  }
  prefix
    .iter()
    .enumerate()
    .all(|(i, part)| arr.get(i).and_then(Value::as_str) == Some(part.as_str()))
}

pub fn build_schema(cli_version: &str, path_prefix: &[String], summary: bool) -> Value {
  let commands: Vec<Value> = command_specs()
    .into_iter()
    .filter(|spec| path_matches_prefix(spec, path_prefix))
    .collect();

  if summary {
    let command_paths: Vec<Value> = commands
      .iter()
      .filter_map(|c| c.get("path").cloned())
      .collect();
    return json!({
      "schemaVersion": 1,
      "cliVersion": cli_version,
      "commandCount": commands.len(),
      "commandPaths": command_paths,
    });
  }

  json!({
    "schemaVersion": 1,
    "cliVersion": cli_version,
    "envelope": {
      "stdout": "JSON only for non-interactive commands when --json or schema is used",
      "stderr": "progress, diagnostics, and human narration",
      "successEnvelope": ["ok", "command", "data", "warnings"],
      "errorEnvelope": ["ok", "command", "error", "hint"],
    },
    "globalFlags": [
      { "name": "--help", "type": "boolean", "summary": "Show command help." },
      { "name": "--version", "type": "boolean", "summary": "Show CLI version." },
    ],
    "commands": commands,
    "errorCodes": [],
    "exitCodes": [
      { "code": 0, "meaning": "Success." },
      { "code": 1, "meaning": "Command failed." },
    ],
  })
}

pub fn run_schema(args: &[String], version: &str) -> Result<(), String> {
  let mut summary = false;
  let mut prefix = Vec::new();
  for arg in args {
    match arg.as_str() {
      "--summary" => summary = true,
      "-h" | "--help" => {
        println!("Usage: atrium schema [path...] [--summary]");
        return Ok(());
      }
      other if other.starts_with('-') => {
        return Err(format!("unknown option for schema: {other}"));
      }
      other => prefix.push(other.to_string()),
    }
  }
  let out = build_schema(version, &prefix, summary);
  println!(
    "{}",
    serde_json::to_string(&out).map_err(|e| format!("serialize schema failed: {e}"))?
  );
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn schema_catalog_covers_all_14_commands_and_filters_by_prefix() {
    let full = build_schema("3.0.0", &[], false);
    assert_eq!(full["cliVersion"], "3.0.0");
    assert_eq!(full["commands"].as_array().map(|a| a.len()), Some(14));

    let summary = build_schema("3.0.0", &["doctor".to_string()], true);
    assert_eq!(summary["commandCount"], 1);
    assert_eq!(summary["commandPaths"], json!([["doctor"]]));
  }
}
