use serde_json::{json, Value};

use crate::mcp::surfaces::{
  parse_search_repository_exclude_arg, parse_surface_arg, resolve_surface_selection,
};

pub fn build_mcp_config(
  selection: Option<&[String]>,
  search_repository_excludes: Option<&[String]>,
) -> Result<Value, String> {
  let resolved = resolve_surface_selection(selection)?;
  let mut args: Vec<String> = if resolved.is_default {
    vec!["mcp-server".to_string()]
  } else {
    vec![
      "mcp-server".to_string(),
      "--surface".to_string(),
      resolved.surfaces.join(","),
    ]
  };

  if let Some(excludes) = search_repository_excludes {
    for pattern in excludes {
      args.push("--search-repository-exclude".to_string());
      args.push(pattern.clone());
    }
  }

  let tools: Vec<String> = if resolved.is_default {
    vec!["*".to_string()]
  } else {
    resolved
      .tool_names
      .iter()
      .map(|s| (*s).to_string())
      .collect()
  };

  Ok(json!({
    "mcpServers": {
      "atrium": {
        "type": "local",
        "command": "atrium",
        "args": args,
        "tools": tools,
      }
    }
  }))
}

pub fn run_mcp_config(args: &[String]) -> Result<(), String> {
  let mut surfaces: Vec<String> = Vec::new();
  let mut repo_excludes: Vec<String> = Vec::new();
  let mut has_excludes = false;
  let mut i = 0;

  while i < args.len() {
    match args[i].as_str() {
      "--surface" => {
        let Some(val) = args.get(i + 1) else {
          return Err("--surface requires a value".to_string());
        };
        parse_surface_arg(val, &mut surfaces);
        i += 2;
      }
      other if other.starts_with("--surface=") => {
        parse_surface_arg(&other["--surface=".len()..], &mut surfaces);
        i += 1;
      }
      "--search-repository-exclude" => {
        let Some(val) = args.get(i + 1) else {
          return Err("--search-repository-exclude requires a value".to_string());
        };
        has_excludes = true;
        parse_search_repository_exclude_arg(val, &mut repo_excludes)?;
        i += 2;
      }
      other if other.starts_with("--search-repository-exclude=") => {
        has_excludes = true;
        parse_search_repository_exclude_arg(
          &other["--search-repository-exclude=".len()..],
          &mut repo_excludes,
        )?;
        i += 1;
      }
      "-h" | "--help" => {
        println!(
          "Usage: atrium mcp-config [--surface <names>] [--search-repository-exclude <pattern>]"
        );
        return Ok(());
      }
      other => return Err(format!("unknown option for mcp-config: {other}")),
    }
  }

  let selection = if surfaces.is_empty() {
    None
  } else {
    Some(surfaces.as_slice())
  };
  let excludes = if has_excludes {
    Some(repo_excludes.as_slice())
  } else {
    None
  };

  let config = build_mcp_config(selection, excludes)?;
  println!(
    "{}",
    serde_json::to_string_pretty(&config)
      .map_err(|e| format!("serialize mcp-config failed: {e}"))?
  );
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn default_mcp_config_uses_wildcard_tools_and_atrium_binary() {
    let cfg = build_mcp_config(None, None).expect("default config");
    assert_eq!(cfg["mcpServers"]["atrium"]["command"], "atrium");
    assert_eq!(cfg["mcpServers"]["atrium"]["args"], json!(["mcp-server"]));
    assert_eq!(cfg["mcpServers"]["atrium"]["tools"], json!(["*"]));
  }

  #[test]
  fn explicit_surface_selection_restricts_args_and_tools() {
    let surfaces = vec!["core".to_string(), "read".to_string()];
    let cfg = build_mcp_config(Some(&surfaces), None).expect("scoped config");
    assert_eq!(
      cfg["mcpServers"]["atrium"]["args"],
      json!(["mcp-server", "--surface", "core,read"])
    );
    assert_eq!(
      cfg["mcpServers"]["atrium"]["tools"],
      json!([
        "schema",
        "run",
        "operation-wait",
        "operation-cancel",
        "read"
      ])
    );
  }
}
