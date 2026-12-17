mod commands;
mod mcp;

use std::env;
use std::process::ExitCode;

use crate::commands::{doctor, mcp_config, mcp_debug, plugin, schema, update};
use crate::mcp::server::{run_stdio_server, McpServerConfig};
use crate::mcp::surfaces::{parse_search_repository_exclude_arg, parse_surface_arg};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn print_help() {
  println!(
    "Usage: atrium [options] [command]

Copilot CLI extension that supersedes built-in tool primitives with native Rust speed.

Options:
  -V, --version                   output the version number
  -h, --help                      display help for command

Commands:
  doctor [--json]                 Health check: verify environment and configuration
  schema [path...] [--summary]    Emit the machine-readable command catalog
  mcp-config [options]            Emit MCP config JSON for registering Atrium with Copilot CLI
  mcp-server [options]            Start the Atrium stdio MCP server
  mcp-schema <tool> [--perf]      Investigate an MCP schema call locally
  mcp-run <tool> [args...]        Investigate an MCP run call locally
  mcp-operation-wait <id>         Investigate a durable operation wait locally
  mcp-operation-cancel <id>       Investigate a durable operation cancel locally
  mcp-read <path> [options]       Investigate an MCP read call locally
  mcp-find-files <root> [options] Investigate an MCP find-files call locally
  mcp-grep <root> [options]       Investigate an MCP grep call locally
  mcp-grep-code <root> [options]  Investigate an MCP grep-code call locally
  install-plugin [--json]         Install the Atrium Copilot CLI plugin from this checkout
  update [--json]                 Self-update this Atrium checkout and rebuild native binary"
  );
}

fn exit_from_result(res: Result<(), String>) -> ExitCode {
  match res {
    Ok(()) => ExitCode::SUCCESS,
    Err(err) => {
      eprintln!("{err}");
      ExitCode::from(1)
    }
  }
}

fn exit_from_code(res: Result<i32, String>) -> ExitCode {
  match res {
    Ok(code) => ExitCode::from(code as u8),
    Err(err) => {
      eprintln!("{err}");
      ExitCode::from(1)
    }
  }
}

fn main() -> ExitCode {
  let args: Vec<String> = env::args().skip(1).collect();
  if args.is_empty() {
    println!("atrium v{VERSION}\n");
    print_help();
    return ExitCode::SUCCESS;
  }

  match args[0].as_str() {
    "--version" | "-V" => {
      println!("{VERSION}");
      ExitCode::SUCCESS
    }
    "--help" | "-h" | "help" => {
      print_help();
      ExitCode::SUCCESS
    }
    "doctor" => exit_from_code(doctor::run_doctor(&args[1..], VERSION)),
    "schema" => exit_from_result(schema::run_schema(&args[1..], VERSION)),
    "mcp-config" => exit_from_result(mcp_config::run_mcp_config(&args[1..])),
    "mcp-server" => run_mcp_server_cmd(&args[1..]),
    "mcp-schema" => exit_from_result(mcp_debug::run_mcp_schema(&args[1..])),
    "mcp-run" => exit_from_result(mcp_debug::run_mcp_run(&args[1..])),
    "mcp-operation-wait" => exit_from_result(mcp_debug::run_mcp_operation_wait(&args[1..])),
    "mcp-operation-cancel" => exit_from_result(mcp_debug::run_mcp_operation_cancel(&args[1..])),
    "mcp-read" => exit_from_result(mcp_debug::run_mcp_read(&args[1..])),
    "mcp-find-files" => exit_from_result(mcp_debug::run_mcp_find_files(&args[1..])),
    "mcp-grep" => exit_from_result(mcp_debug::run_mcp_grep(&args[1..], "grep")),
    "mcp-grep-code" => exit_from_result(mcp_debug::run_mcp_grep(&args[1..], "grep-code")),
    "install-plugin" => exit_from_code(plugin::run_install_plugin(&args[1..])),
    "update" => exit_from_code(update::run_update(&args[1..])),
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
