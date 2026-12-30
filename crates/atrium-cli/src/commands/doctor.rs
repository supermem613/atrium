use serde::Serialize;
use serde_json::json;

#[derive(Debug, Clone, Serialize)]
pub struct CheckResult {
  pub name: String,
  pub ok: bool,
  pub detail: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub hint: Option<String>,
}

pub fn run_checks(version: &str) -> Vec<CheckResult> {
  let exe_detail = std::env::current_exe()
    .map(|p| format!("native Rust atrium v{version} ({})", p.display()))
    .unwrap_or_else(|_| format!("native Rust atrium v{version}"));

  let temp_dir = atrium_core::temp_paths::atrium_temp_dir(&[]);
  let temp_ok = std::fs::create_dir_all(&temp_dir).is_ok();

  vec![
    CheckResult {
      name: "runtime".to_string(),
      ok: true,
      detail: exe_detail,
      hint: None,
    },
    CheckResult {
      name: "native-search-engine".to_string(),
      ok: true,
      detail:
        "in-process Rust parallel search + SIMD cache compiled in; zero Node/addon dependency"
          .to_string(),
      hint: None,
    },
    CheckResult {
      name: "temp-artifacts-dir".to_string(),
      ok: temp_ok,
      detail: if temp_ok {
        format!("writable ({})", temp_dir.display())
      } else {
        format!("cannot create {}", temp_dir.display())
      },
      hint: if temp_ok {
        None
      } else {
        Some("Ensure the system temporary directory is writable.".to_string())
      },
    },
  ]
}

pub fn run_doctor(args: &[String], version: &str) -> Result<i32, String> {
  let mut json_mode = false;
  for arg in args {
    match arg.as_str() {
      "--json" => json_mode = true,
      "-h" | "--help" => {
        println!("Usage: atrium doctor [--json]");
        return Ok(0);
      }
      other => return Err(format!("unknown option for doctor: {other}")),
    }
  }

  let checks = run_checks(version);
  let all_ok = checks.iter().all(|c| c.ok);

  if json_mode {
    let payload = json!({ "ok": all_ok, "checks": checks });
    println!(
      "{}",
      serde_json::to_string_pretty(&payload)
        .map_err(|e| format!("serialize doctor failed: {e}"))?
    );
    return Ok(if all_ok { 0 } else { 1 });
  }

  println!("atrium doctor\n");
  for check in &checks {
    let icon = if check.ok { "✓" } else { "✗" };
    println!("  {icon} {:.<22} {}", check.name, check.detail);
    if let Some(hint) = &check.hint {
      println!("      {hint}");
    }
  }
  println!();
  if all_ok {
    println!("All checks passed.");
    Ok(0)
  } else {
    println!("One or more checks failed.");
    Ok(1)
  }
}
