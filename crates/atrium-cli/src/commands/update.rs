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

fn is_atrium_checkout(dir: &Path) -> bool {
  dir.join("Cargo.toml").is_file() && dir.join("crates").join("atrium-cli").is_dir()
}

fn compile_time_checkout_root() -> Option<PathBuf> {
  Path::new(env!("CARGO_MANIFEST_DIR"))
    .parent()
    .and_then(|p| p.parent())
    .map(Path::to_path_buf)
}

fn find_checkout_root() -> Result<PathBuf, String> {
  if let Ok(found) = detect_repo_root() {
    if is_atrium_checkout(&found) {
      return Ok(found);
    }
  }
  if let Ok(cwd) = std::env::current_dir() {
    if is_atrium_checkout(&cwd) {
      return Ok(cwd);
    }
  }
  if let Some(candidate) = compile_time_checkout_root() {
    if is_atrium_checkout(&candidate) {
      return Ok(candidate);
    }
  }
  Err("cannot locate Atrium Rust checkout from cwd, binary path, or build root".to_string())
}

#[cfg(windows)]
struct WindowsExeSlot {
  current: PathBuf,
  backup: PathBuf,
}

#[cfg(windows)]
fn cleanup_stale_windows_backups(parent: &Path, file_name: &str) {
  let prefix = format!("{file_name}.old");
  if let Ok(entries) = fs::read_dir(parent) {
    for entry in entries.flatten() {
      if let Some(name) = entry.file_name().to_str() {
        if name == prefix || name.starts_with(&format!("{prefix}.")) {
          let _ = fs::remove_file(entry.path());
        }
      }
    }
  }
}

#[cfg(windows)]
fn prepare_windows_exe_slot() -> Result<WindowsExeSlot, String> {
  let current = std::env::current_exe()
    .map_err(|e| format!("could not resolve current executable path: {e}"))?;
  let file_name = current
    .file_name()
    .and_then(|n| n.to_str())
    .ok_or_else(|| "current executable path has non-UTF-8 file name".to_string())?;
  if let Some(parent) = current.parent() {
    cleanup_stale_windows_backups(parent, file_name);
  }
  let backup = current.with_file_name(format!("{file_name}.old.{}", std::process::id()));
  let _ = fs::remove_file(&backup);
  // Windows locks a running executable against overwrite, but allows renaming it on
  // the same volume so `cargo install` can write the fresh binary directly into place.
  fs::rename(&current, &backup).map_err(|e| {
    format!(
      "could not move running executable {} aside before cargo install: {e}",
      current.display()
    )
  })?;
  Ok(WindowsExeSlot { current, backup })
}

#[cfg(windows)]
fn restore_windows_exe_if_missing(slot: &WindowsExeSlot) {
  if !slot.current.exists() && slot.backup.exists() {
    let _ = fs::rename(&slot.backup, &slot.current);
  }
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

    #[cfg(windows)]
    let exe_slot = prepare_windows_exe_slot()?;

    let install_res = exec_checked(
      "cargo",
      &[
        "install",
        "--path",
        "crates/atrium-cli",
        "--locked",
        "--force",
      ],
      &repo_root,
    );

    #[cfg(windows)]
    if let Err(err) = install_res {
      restore_windows_exe_if_missing(&exe_slot);
      return Err(err);
    }

    #[cfg(not(windows))]
    install_res?;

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

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn embedded_build_source_root_is_atrium_checkout() {
    let root = compile_time_checkout_root().expect("compile-time checkout root");
    assert!(
      is_atrium_checkout(&root),
      "expected embedded build source root to be an Atrium checkout: {}",
      root.display()
    );
  }

  #[cfg(windows)]
  #[test]
  fn restore_windows_exe_moves_backup_back_when_current_missing() {
    let dir = std::env::temp_dir().join(format!("atrium-update-slot-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    let current = dir.join("atrium.exe");
    let backup = dir.join("atrium.exe.old");
    fs::write(&backup, b"old-binary").expect("write backup");
    let slot = WindowsExeSlot {
      current: current.clone(),
      backup: backup.clone(),
    };

    restore_windows_exe_if_missing(&slot);

    assert!(current.is_file());
    assert!(!backup.exists());
    assert_eq!(fs::read(&current).expect("read restored"), b"old-binary");
    let _ = fs::remove_dir_all(&dir);
  }
}
