mod mcp;

use std::env;
use std::process::ExitCode;

use crate::mcp::server::{run_stdio_server, McpServerConfig};
use crate::mcp::surfaces::{parse_search_repository_exclude_arg, parse_surface_arg};

fn main() -> ExitCode {
  let args: Vec<String> = env::args().skip(1).collect();
  if args.is_empty() {
    println!("atrium {}", env!("CARGO_PKG_VERSION"));
    return ExitCode::SUCCESS;
  }

  match args[0].as_str() {
    "--version" | "-V" => {
      println!("{}", env!("CARGO_PKG_VERSION"));
      ExitCode::SUCCESS
    }
    "mcp-server" => run_mcp_server_cmd(&args[1..]),
    other => {
      eprintln!("Unknown command: {other}");
      ExitCode::from(2)
    }
  }
}

fn run_mcp_server_cmd(args: &[String]) -> ExitCode {
  let mut surfaces: Vec<String> = Vec::new();
  let mut repo_excludes: Vec<String> = Vec::new();
  let mut i = 0;

  while i < args.len() {
    match args[i].as_str() {
      "--surface" => {
        i += 1;
        let Some(val) = args.get(i) else {
          eprintln!("--surface requires a value");
          return ExitCode::from(2);
        };
        parse_surface_arg(val, &mut surfaces);
      }
      "--search-repository-exclude" => {
        i += 1;
        let Some(val) = args.get(i) else {
          eprintln!("--search-repository-exclude requires a value");
          return ExitCode::from(2);
        };
        if let Err(err) = parse_search_repository_exclude_arg(val, &mut repo_excludes) {
          eprintln!("{err}");
          return ExitCode::from(2);
        }
      }
      other if other.starts_with("--surface=") => {
        parse_surface_arg(&other["--surface=".len()..], &mut surfaces);
      }
      other if other.starts_with("--search-repository-exclude=") => {
        if let Err(err) = parse_search_repository_exclude_arg(
          &other["--search-repository-exclude=".len()..],
          &mut repo_excludes,
        ) {
          eprintln!("{err}");
          return ExitCode::from(2);
        }
      }
      unknown => {
        eprintln!("Unknown mcp-server option: {unknown}");
        return ExitCode::from(2);
      }
    }
    i += 1;
  }

  let config = McpServerConfig {
    surfaces: if surfaces.is_empty() {
      None
    } else {
      Some(surfaces)
    },
    search_repository_excludes: if repo_excludes.is_empty() {
      None
    } else {
      Some(repo_excludes)
    },
    ..Default::default()
  };

  match run_stdio_server(config) {
    Ok(()) => ExitCode::SUCCESS,
    Err(err) => {
      eprintln!("{err}");
      ExitCode::from(1)
    }
  }
}
