use std::fs;
use std::path::{Path, PathBuf};

use atrium_core::artifacts::OutputValue;
use atrium_core::runner::{
  run_executable, FileOrTextValue, RunExecutableInput, StartExecutableRunOptions,
};
use serde_json::{json, Value};

pub fn detect_repo_root() -> Result<PathBuf, String> {
  if let Ok(cwd) = std::env::current_dir() {
    if let Some(found) = walk_up_for_plugin(&cwd) {
      return Ok(found);
    }
  }
  if let Ok(exe) = std::env::current_exe() {
    if let Some(parent) = exe.parent() {
      if let Some(found) = walk_up_for_plugin(parent) {
        return Ok(found);
      }
    }
  }
  Err("could not locate Atrium checkout containing .github/plugin/plugin.json".to_string())
}

fn walk_up_for_plugin(start: &Path) -> Option<PathBuf> {
  let mut cursor = Some(start);
  while let Some(dir) = cursor {
    if dir
      .join(".github")
      .join("plugin")
      .join("plugin.json")
      .is_file()
    {
      return Some(dir.to_path_buf());
    }
    cursor = dir.parent();
  }
  None
}

fn run_copilot(args: &[&str], cwd: &Path) -> Result<String, String> {
  let input = RunExecutableInput {
    tool: "copilot".to_string(),
    args: args
      .iter()
      .map(|s| FileOrTextValue::Text((*s).to_string()))
      .collect(),
    cwd: Some(cwd.to_string_lossy().into_owned()),
    stdin: None,
    timeout_ms: Some(60_000),
  };
  let result = run_executable(&input, StartExecutableRunOptions::default())
    .map_err(|e| format!("copilot launch failed: {e}"))?;
  if !result.ok {
    let msg = result
      .error
      .map(|e| e.message)
      .unwrap_or_else(|| "copilot command failed".to_string());
    return Err(msg);
  }
  let stdout = match result.stdout {
    Some(OutputValue::Inline(s)) => s,
    Some(OutputValue::File(f)) => fs::read_to_string(f.file).unwrap_or_default(),
    None => String::new(),
  };
  Ok(stdout)
}

pub fn install_and_verify_plugin(repo_root: &Path) -> Result<(PathBuf, bool), String> {
  let plugin_root = repo_root.join(".github").join("plugin");
  let manifest_path = plugin_root.join("plugin.json");
  if !manifest_path.is_file() {
    return Err(format!(
      "Atrium plugin manifest not found: {}",
      manifest_path.display()
    ));
  }

  let exe_cmd = std::env::current_exe()
    .map(|p| p.to_string_lossy().into_owned())
    .unwrap_or_else(|_| "atrium".to_string());

  let mcp_json = json!({
    "mcpServers": {
      "atrium": {
        "type": "stdio",
        "command": exe_cmd,
        "args": ["mcp-server"],
        "cwd": repo_root.to_string_lossy(),
        "tools": ["*"],
      }
    }
  });
  fs::write(
    plugin_root.join("mcp.json"),
    format!(
      "{}\n",
      serde_json::to_string_pretty(&mcp_json).map_err(|e| format!("serialize mcp.json: {e}"))?
    ),
  )
  .map_err(|e| format!("write mcp.json: {e}"))?;

  let plugin_str = plugin_root.to_string_lossy().into_owned();
  run_copilot(&["plugin", "install", &plugin_str], repo_root)?;

  let list_stdout = run_copilot(&["plugin", "list", "--json"], repo_root)?;
  let parsed: Value = serde_json::from_str(&list_stdout)
    .map_err(|e| format!("Atrium plugin cache verification failed: {e}"))?;
  let entries = parsed
    .as_array()
    .or_else(|| parsed.get("plugins").and_then(Value::as_array))
    .ok_or_else(|| "Copilot plugin list --json returned an unexpected shape".to_string())?;
  let enabled = entries.iter().any(|entry| {
    entry.get("name").and_then(Value::as_str) == Some("atrium")
      && entry.get("enabled").and_then(Value::as_bool) == Some(true)
  });
  if !enabled {
    return Err(
      "Atrium plugin cache verification failed: plugin atrium is missing or disabled".to_string(),
    );
  }
  Ok((plugin_root, true))
}

pub fn run_install_plugin(args: &[String]) -> Result<i32, String> {
  let mut json_mode = false;
  for arg in args {
    match arg.as_str() {
      "--json" => json_mode = true,
      "-h" | "--help" => {
        println!("Usage: atrium install-plugin [--json]");
        return Ok(0);
      }
      other => return Err(format!("unknown option for install-plugin: {other}")),
    }
  }

  match detect_repo_root().and_then(|repo_root| {
    let (plugin_root, cache_verified) = install_and_verify_plugin(&repo_root)?;
    Ok((repo_root, plugin_root, cache_verified))
  }) {
    Ok((repo_root, plugin_root, cache_verified)) => {
      if json_mode {
        println!(
          "{}",
          serde_json::to_string(&json!({
            "ok": true,
            "command": "install-plugin",
            "data": {
              "repoRoot": repo_root.to_string_lossy(),
              "pluginRoot": plugin_root.to_string_lossy(),
              "installed": true,
              "cacheVerified": cache_verified,
            }
          }))
          .map_err(|e| format!("serialize failed: {e}"))?
        );
      } else {
        println!("Installed Atrium Copilot plugin: {}", plugin_root.display());
      }
      Ok(0)
    }
    Err(hint) => {
      if json_mode {
        println!(
          "{}",
          serde_json::to_string(&json!({
            "ok": false,
            "command": "install-plugin",
            "error": "PLUGIN_INSTALL_FAILED",
            "hint": hint,
          }))
          .map_err(|e| format!("serialize failed: {e}"))?
        );
      } else {
        eprintln!("Atrium plugin install failed: {hint}");
      }
      Ok(1)
    }
  }
}
