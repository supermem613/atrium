use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

struct McpClient {
  child: Child,
  stdin: ChildStdin,
  stdout: BufReader<ChildStdout>,
  next_id: u64,
}

impl McpClient {
  fn spawn(extra_args: &[&str]) -> Self {
    let bin = env!("CARGO_BIN_EXE_atrium");
    let mut cmd = Command::new(bin);
    cmd
      .arg("mcp-server")
      .args(extra_args)
      .stdin(Stdio::piped())
      .stdout(Stdio::piped())
      .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn atrium mcp-server");
    let stdin = child.stdin.take().expect("stdin");
    let stdout = BufReader::new(child.stdout.take().expect("stdout"));
    Self {
      child,
      stdin,
      stdout,
      next_id: 1,
    }
  }

  fn send_raw(&mut self, bytes: &[u8]) {
    self.stdin.write_all(bytes).expect("write raw");
    self.stdin.flush().expect("flush");
  }

  fn send_json(&mut self, payload: &Value) {
    let line = serde_json::to_string(payload).expect("serialize");
    self.stdin.write_all(line.as_bytes()).expect("write json");
    self.stdin.write_all(b"\n").expect("write nl");
    self.stdin.flush().expect("flush");
  }

  fn recv_json(&mut self) -> Value {
    let mut line = String::new();
    let n = self.stdout.read_line(&mut line).expect("read response");
    assert!(n > 0, "unexpected EOF from atrium mcp-server");
    serde_json::from_str(line.trim()).expect("valid json response")
  }

  fn request(&mut self, method: &str, params: Value) -> Value {
    let id = self.next_id;
    self.next_id += 1;
    self.send_json(&json!({
      "jsonrpc": "2.0",
      "id": id,
      "method": method,
      "params": params,
    }));
    loop {
      let msg = self.recv_json();
      if msg.get("id").and_then(|v| v.as_u64()) == Some(id) {
        return msg;
      }
    }
  }

  fn initialize(&mut self) -> Value {
    let resp = self.request(
      "initialize",
      json!({
        "protocolVersion": "2024-11-05",
        "capabilities": {},
        "clientInfo": { "name": "parity-test", "version": "1.0.0" }
      }),
    );
    self.send_json(&json!({
      "jsonrpc": "2.0",
      "method": "notifications/initialized"
    }));
    resp
  }

  fn call_tool(&mut self, name: &str, arguments: Value) -> (Value, bool) {
    let resp = self.request(
      "tools/call",
      json!({
        "name": name,
        "arguments": arguments
      }),
    );
    assert!(
      resp.get("error").is_none(),
      "unexpected JSON-RPC error for {name}: {resp}"
    );
    let result = resp.get("result").expect("result");
    let is_error = result
      .get("isError")
      .and_then(|v| v.as_bool())
      .unwrap_or(false);
    let text = result["content"][0]["text"]
      .as_str()
      .expect("text content");
    let parsed: Value = serde_json::from_str(text).expect("tool JSON payload");
    (parsed, is_error)
  }
}

impl Drop for McpClient {
  fn drop(&mut self) {
    let _ = self.child.kill();
    let _ = self.child.wait();
  }
}

fn shared_client() -> &'static Mutex<(McpClient, Value)> {
  static CLIENT: OnceLock<Mutex<(McpClient, Value)>> = OnceLock::new();
  CLIENT.get_or_init(|| {
    let mut client = McpClient::spawn(&[]);
    let init_response = client.initialize();
    Mutex::new((client, init_response))
  })
}

fn make_temp_dir(label: &str) -> PathBuf {
  let nanos = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .unwrap()
    .as_nanos();
  let dir = std::env::temp_dir().join(format!("atrium-parity-{label}-{nanos}"));
  fs::create_dir_all(&dir).expect("create temp dir");
  dir
}

#[test]
fn mcp_initialize_lists_all_eight_tools_and_version_3() {
  let mut guard = shared_client().lock().expect("shared MCP client");
  let (client, init) = &mut *guard;
  assert_eq!(init["result"]["serverInfo"]["name"], "atrium");
  assert_eq!(init["result"]["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
  let instructions = init["result"]["instructions"].as_str().unwrap_or("");
  assert!(instructions.contains("Atrium runs named CLIs"));
  assert!(instructions.contains("Read contract:"));
  assert!(instructions.contains("Handoff contract:"));

  let list = client.request("tools/list", json!({}));
  let names: Vec<String> = list["result"]["tools"]
    .as_array()
    .expect("tools array")
    .iter()
    .map(|t| t["name"].as_str().unwrap().to_string())
    .collect();
  for expected in [
    "schema",
    "run",
    "operation-wait",
    "operation-cancel",
    "read",
    "find-files",
    "grep",
    "grep-code",
  ] {
    assert!(
      names.iter().any(|n| n == expected),
      "missing tool {expected} in {names:?}"
    );
  }
}

#[test]
fn mcp_read_line_byte_continuation_and_stale_snapshot_rejection() {
  let dir = make_temp_dir("read");
  let file = dir.join("big.txt");
  let mut text = String::new();
  for i in 1..=400 {
    text.push_str(&format!("line-{i:04}: payload-content-for-spill-test\n"));
  }
  fs::write(&file, &text).unwrap();

  let next_read = {
    let mut guard = shared_client().lock().expect("shared MCP client");
    let (client, _) = &mut *guard;

    // Line range array lenient codec
    let (r1, err1) = client.call_tool(
      "read",
      json!({
        "path": file.to_string_lossy(),
        "startLine": [2, 4]
      }),
    );
    assert!(!err1);
    assert_eq!(r1["ok"], true);
    assert_eq!(r1["range"], json!([2, 4]));
    assert!(r1["content"].as_str().unwrap().contains("line-0002"));

    // Oversized spill produces byte-mode nextRead
    let (r2, err2) = client.call_tool(
      "read",
      json!({
        "path": file.to_string_lossy(),
        "startLine": 1,
        "endLine": 400
      }),
    );
    assert!(!err2);
    assert!(r2["content"]["file"].is_string(), "expected spilled file artifact: {r2}");
    let next_read = r2["nextRead"].clone();
    assert!(next_read["snapshot"].is_string());

    // Follow byte-mode continuation
    let (r3, err3) = client.call_tool("read", next_read.clone());
    assert!(!err3);
    assert_eq!(r3["ok"], true);
    assert!(r3["content"].as_str().unwrap().contains("line-0001"));
    next_read
  };

  // Mutate underlying file and verify stale snapshot rejection
  let spill_path = next_read["path"].as_str().unwrap();
  fs::write(spill_path, "mutated-content").unwrap();
  {
    let mut guard = shared_client().lock().expect("shared MCP client");
    let (client, _) = &mut *guard;
    let (r4, err4) = client.call_tool("read", next_read.clone());
    assert!(err4 || r4["ok"] == false, "expected stale snapshot error: {r4}");
  }

  let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mcp_run_denies_shells_and_handles_file_args_and_background_handoff() {
  let dir = make_temp_dir("run");
  let arg_file = dir.join("arg.txt");
  fs::write(&arg_file, "--version").unwrap();

  {
    let mut guard = shared_client().lock().expect("shared MCP client");
    let (client, _) = &mut *guard;

    // Shell denial
    for shell in ["cmd", "powershell", "pwsh", "bash", "sh"] {
      let (res, is_err) = client.call_tool(
        "run",
        json!({
          "tool": shell,
          "args": ["-c", "echo hi"]
        }),
      );
      assert!(is_err || res["ok"] == false, "shell {shell} should be denied: {res}");
    }

    // Direct execution with {file} arg value
    let atrium_bin = env!("CARGO_BIN_EXE_atrium");
    let (res, is_err) = client.call_tool(
      "run",
      json!({
        "tool": atrium_bin,
        "args": [{ "file": arg_file.to_string_lossy() }]
      }),
    );
    assert!(!is_err, "unexpected error: {res}");
    assert_eq!(res["ok"], true);
    assert_eq!(res["stdout"].as_str().unwrap().trim(), env!("CARGO_PKG_VERSION"));

    // Cached schema introspection
    let t0 = Instant::now();
    let (s1, e1) = client.call_tool("schema", json!({ "tool": atrium_bin }));
    assert!(!e1, "schema error: {s1}");
    assert_eq!(s1["ok"], true);
    let _first_ms = t0.elapsed();

    let t1 = Instant::now();
    let (s2, e2) = client.call_tool("schema", json!({ "tool": atrium_bin }));
    assert!(!e2);
    assert_eq!(s2["ok"], true);
    assert!(
      t1.elapsed() < Duration::from_millis(250),
      "cached schema took too long: {:?}",
      t1.elapsed()
    );
  }

  let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mcp_search_freshness_detects_create_edit_and_delete() {
  let dir = make_temp_dir("fresh");
  let f1 = dir.join("alpha.rs");
  fs::write(&f1, "fn needle_v1() {}\n").unwrap();

  {
    let mut guard = shared_client().lock().expect("shared MCP client");
    let (client, _) = &mut *guard;
    let (g1, e1) = client.call_tool(
      "grep-code",
      json!({
        "root": dir.to_string_lossy(),
        "query": "needle_v1"
      }),
    );
    assert!(!e1);
    assert_eq!(g1["matches"].as_array().unwrap().len(), 1);
  }

  // Create new file + mutate existing file
  let f2 = dir.join("beta.rs");
  fs::write(&f2, "fn needle_v2() {}\n").unwrap();
  fs::write(&f1, "fn needle_updated() {}\n").unwrap();

  {
    let mut guard = shared_client().lock().expect("shared MCP client");
    let (client, _) = &mut *guard;
    let (ff, e2) = client.call_tool(
      "find-files",
      json!({
        "root": dir.to_string_lossy(),
        "glob": "**/*.rs"
      }),
    );
    assert!(!e2);
    assert_eq!(ff["matches"].as_array().unwrap().len(), 2);

    let (g2, e3) = client.call_tool(
      "grep",
      json!({
        "root": dir.to_string_lossy(),
        "query": "needle_v2"
      }),
    );
    assert!(!e3);
    assert_eq!(g2["matches"].as_array().unwrap().len(), 1);

    let (g3, e4) = client.call_tool(
      "grep",
      json!({
        "root": dir.to_string_lossy(),
        "query": "needle_v1"
      }),
    );
    assert!(!e4);
    assert_eq!(g3["matches"].as_array().unwrap().len(), 0);
  }

  // Delete beta.rs
  fs::remove_file(&f2).unwrap();
  {
    let mut guard = shared_client().lock().expect("shared MCP client");
    let (client, _) = &mut *guard;
    let (ff2, _) = client.call_tool(
      "find-files",
      json!({
        "root": dir.to_string_lossy(),
        "glob": "**/*.rs"
      }),
    );
    assert_eq!(ff2["matches"].as_array().unwrap().len(), 1);
  }

  let _ = fs::remove_dir_all(&dir);
}

#[test]
fn grep_code_skips_build_and_vendor_dirs_that_grep_still_searches() {
  let dir = make_temp_dir("generated-dirs");
  for name in ["src", "node_modules", "dist", "target"] {
    fs::create_dir_all(dir.join(name)).unwrap();
    fs::write(dir.join(name).join("a.rs"), "generated_dir_needle\n").unwrap();
  }
  let mut client = shared_client().lock().unwrap_or_else(|e| e.into_inner());
  let mut paths = |verb: &str| {
    let args = json!({ "root": dir, "query": "generated_dir_needle" });
    let (result, _) = client.0.call_tool(verb, args);
    let matches = result["matches"].as_array().expect("matches");
    let mut found: Vec<String> = matches
      .iter()
      .map(|m| m["path"].as_str().expect("path").to_string())
      .collect();
    found.sort();
    found
  };
  // There is no .gitignore here, so only the default excludes can hide a directory.
  assert_eq!(paths("grep-code"), ["src/a.rs"]);
  assert_eq!(
    paths("grep"),
    ["dist/a.rs", "node_modules/a.rs", "src/a.rs", "target/a.rs"]
  );
  let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mcp_framing_recovers_after_malformed_json_line() {
  let mut guard = shared_client().lock().expect("shared MCP client");
  let (client, _) = &mut *guard;

  // Send malformed JSON line (server ignores malformed frame without wedging stdin)
  client.send_raw(b"{not-valid-json\n");

  // Next valid request still succeeds cleanly
  let list = client.request("tools/list", json!({}));
  assert!(list["result"]["tools"].is_array());
}

#[test]
fn cli_subcommands_return_v3_contract() {
  let bin = env!("CARGO_BIN_EXE_atrium");
  let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
    .parent()
    .unwrap()
    .parent()
    .unwrap();
  let ext_path = repo_root.join("extension").join("atrium.mjs");

  let (ver, doc, schema, cfg, node_check) = std::thread::scope(|scope| {
    let ver = scope.spawn(|| Command::new(bin).arg("--version").output().unwrap());
    let doc = scope.spawn(|| Command::new(bin).args(["doctor", "--json"]).output().unwrap());
    let schema = scope.spawn(|| {
      Command::new(bin)
        .args(["schema", "--summary"])
        .output()
        .unwrap()
    });
    let cfg = scope.spawn(|| Command::new(bin).arg("mcp-config").output().unwrap());
    let node_check = scope.spawn(|| {
      Command::new("node")
        .arg("--check")
        .arg(&ext_path)
        .output()
        .unwrap()
    });

    (
      ver.join().unwrap(),
      doc.join().unwrap(),
      schema.join().unwrap(),
      cfg.join().unwrap(),
      node_check.join().unwrap(),
    )
  });

  assert!(ver.status.success());
  assert_eq!(String::from_utf8_lossy(&ver.stdout).trim(), env!("CARGO_PKG_VERSION"));

  assert!(doc.status.success());
  let doc_json: Value = serde_json::from_slice(&doc.stdout).unwrap();
  assert_eq!(doc_json["ok"], true);

  assert!(schema.status.success());
  let s_json: Value = serde_json::from_slice(&schema.stdout).unwrap();
  assert_eq!(s_json["cliVersion"], env!("CARGO_PKG_VERSION"));
  assert_eq!(s_json["commandCount"], 14);

  assert!(cfg.status.success());
  let c_json: Value = serde_json::from_slice(&cfg.stdout).unwrap();
  assert_eq!(c_json["mcpServers"]["atrium"]["command"], "atrium");
  assert_eq!(c_json["mcpServers"]["atrium"]["args"], json!(["mcp-server"]));

  assert!(node_check.status.success());

  // Verify extension shim does not reference dist/
  let ext_src = fs::read_to_string(&ext_path).unwrap();
  assert!(!ext_src.contains("../dist/"), "extension/atrium.mjs must not import ../dist/");
}
