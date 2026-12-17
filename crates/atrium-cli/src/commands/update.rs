use std::fs;
use std::path::{Path, PathBuf};

use atrium_core::artifacts::OutputValue;
use atrium_core::runner::{
  run_executable, FileOrTextValue, RunExecutableInput, StartExecutableRunOptions,
};
use serde_json::json;

use crate::commands::plugin::{detect_repo_root, install_and_verify_plugin};

fn has_soda_workspace(dir: &Path) -> bool {
  let sd_dir = dir.join(".sd");
  let meta = sd_dir.join("meta.json");
  let repo_id = sd_dir.join("repo-id");
  if !meta.is_file() || !repo_id.is_file() {
    return false;
  }
  fs::read_to_string(repo_id)
    .map(|s| !s.trim().is_empty())
    .unwrap_or(false)
}

fn exec_checked(tool: &str, args: &[&str], cwd: &Path) -> Result<String, String> {
  let input = RunExecutableInput {
    tool: tool.to_string(),
    args: args
      .iter()
      .map(|s| FileOrTextValue::Text((*s).to_string()))
      .collect(),
    cwd: Some(cwd.to_string_lossy().into_owned()),
    stdin: None,
    timeout_ms: Some(600_000),
  };
  let res = run_executable(&input, StartExecutableRunOptions::default())
    .map_err(|e| format!("{tool} launch failed: {e}"))?;
  let stdout = match res.stdout {
    Some(OutputValue::Inline(s)) => s,
    Some(OutputValue::File(f)) => fs::read_to_string(f.file).unwrap_or_default(),
    None => String::new(),
  };
  if !res.ok {
    let msg = res
      .error
      .map(|e| e.message)
      .unwrap_or_else(|| format!("{tool} failed"));
    return Err(msg);
  }
  Ok(stdout)
}

fn find_checkout_root() -> Result<PathBuf, String> {
  if let Ok(found) = detect_repo_root() {
    return Ok(found);
  }
  if let Ok(cwd) = std::env::current_dir() {
    if cwd.join("Cargo.toml").is_file() && cwd.join("crates").join("atrium-cli").is_dir() {
      return Ok(cwd);
    }
  }
  Err("cannot locate Atrium Rust checkout from cwd or binary path".to_string())
}

pub fn run_update(args: &[String]) -> Result<i32, String> {
  let mut json_mode = false;
  for arg in args {
    match arg.as_str() {
      "--json" => json_mode = true,
      "-h" | "--help" => {
        println!("Usage: atrium update [--json]");
        return Ok(0);
      }
      other => return Err(format!("unknown option for update: {other}")),
    }
  }

  let outcome = (|| -> Result<serde_json::Value, String> {
    let repo_root = find_checkout_root()?;
    let before_rev = exec_checked("git", &["rev-parse", "HEAD"], &repo_root)
      .ok()
      .map(|s| s.trim().to_string())
      .filter(|s| !s.is_empty());

    let pulled = if has_soda_workspace(&repo_root) {
      let _ = exec_checked("sd", &["pull"], &repo_root)?;
      true
    } else if repo_root.join(".git").exists() {
      let out = exec_checked("git", &["pull"], &repo_root)?;
      !out.to_ascii_lowercase().contains("already up to date")
        && !out.to_ascii_lowercase().contains("already up-to-date")
    } else {
      false
    };

    let after_rev = exec_checked("git", &["rev-parse", "HEAD"], &repo_root)
      .ok()
      .map(|s| s.trim().to_string())
      .filter(|s| !s.is_empty());

    let _ = exec_checked(
      "cargo",
      &["install", "--path", "crates/atrium-cli", "--force"],
      &repo_root,
    )?;

    let plugin_installed = install_and_verify_plugin(&repo_root).is_ok();
    let already_up_to_date = !pulled && before_rev == after_rev;

    Ok(json!({
      "repoRoot": repo_root.to_string_lossy(),
      "beforeRevision": before_rev,
      "afterRevision": after_rev,
      "pulled": pulled,
      "alreadyUpToDate": already_up_to_date,
      "installed": true,
      "built": true,
      "pluginInstalled": plugin_installed,
    }))
  })();

  match outcome {
    Ok(data) => {
      if json_mode {
        println!(
          "{}",
          serde_json::to_string(&json!({
            "ok": true,
            "command": "update",
            "data": data,
          }))
          .map_err(|e| format!("serialize failed: {e}"))?
        );
      } else {
        println!(
          "Updated Atrium from {} (installed native Rust binary).",
          data["repoRoot"].as_str().unwrap_or("")
        );
      }
      Ok(0)
    }
    Err(hint) => {
      if json_mode {
        println!(
          "{}",
          serde_json::to_string(&json!({
            "ok": false,
            "command": "update",
            "error": "UPDATE_FAILED",
            "hint": hint,
          }))
          .map_err(|e| format!("serialize failed: {e}"))?
        );
      } else {
        eprintln!("Atrium update failed: {hint}");
      }
      Ok(1)
    }
  }
}
