use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::mcp::framing::{
  frame_too_large_response, read_next_frame, FrameEvent, DEFAULT_FRAME_BYTES,
};
use crate::mcp::instructions::compose_instructions;
use crate::mcp::surfaces::{
  dispatch_tool_call, list_tool_definitions, resolve_surface_selection, SurfaceRuntime,
};

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
  &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";
const ROOTS_REQUEST_TIMEOUT_MS: u64 = 500;

#[derive(Debug, Clone, Default)]
pub struct McpServerConfig {
  pub surfaces: Option<Vec<String>>,
  pub search_repository_excludes: Option<Vec<String>>,
  pub background_handoff_after_ms: Option<u64>,
  pub wait_timeout_ms: Option<u64>,
  pub max_frame_bytes: Option<usize>,
}

struct PendingWaiter {
  pair: Arc<(Mutex<Option<Value>>, Condvar)>,
}

struct ClientRootsState {
  supports_roots: AtomicBool,
  cached_root: Mutex<Option<String>>,
  dirty: AtomicBool,
  refresh_generation: AtomicU64,
}

impl ClientRootsState {
  fn new() -> Self {
    Self {
      supports_roots: AtomicBool::new(false),
      cached_root: Mutex::new(None),
      dirty: AtomicBool::new(true),
      refresh_generation: AtomicU64::new(0),
    }
  }
}

struct ServerState {
  surfaces: Vec<&'static str>,
  instructions: String,
  runtime: SurfaceRuntime,
  writer: Mutex<BufWriter<io::Stdout>>,
  next_server_req_id: AtomicU64,
  pending_client_responses: Mutex<HashMap<u64, PendingWaiter>>,
  roots: ClientRootsState,
}

impl ServerState {
  fn send_json(&self, msg: &Value) -> io::Result<()> {
    let mut serialized =
      serde_json::to_string(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    serialized.push('\n');
    let mut guard = self
      .writer
      .lock()
      .map_err(|_| io::Error::other("stdout writer lock poisoned"))?;
    guard.write_all(serialized.as_bytes())?;
    guard.flush()
  }

  fn request_client_roots(&self) -> Option<String> {
    if !self.roots.supports_roots.load(Ordering::Acquire) {
      return None;
    }

    let generation = self.roots.refresh_generation.load(Ordering::Acquire);
    let req_id = self.next_server_req_id.fetch_add(1, Ordering::AcqRel);
    let pair = Arc::new((Mutex::new(None), Condvar::new()));

    if let Ok(mut pending) = self.pending_client_responses.lock() {
      pending.insert(
        req_id,
        PendingWaiter {
          pair: Arc::clone(&pair),
        },
      );
    }

    let req = json!({
      "jsonrpc": "2.0",
      "id": req_id,
      "method": "roots/list"
    });
    if self.send_json(&req).is_err() {
      if let Ok(mut pending) = self.pending_client_responses.lock() {
        pending.remove(&req_id);
      }
      return self.roots.cached_root.lock().ok().and_then(|g| g.clone());
    }

    let (lock, cvar) = &*pair;
    let deadline = Instant::now() + Duration::from_millis(ROOTS_REQUEST_TIMEOUT_MS);
    let response = if let Ok(mut guard) = lock.lock() {
      loop {
        if guard.is_some() {
          break guard.take();
        }
        let now = Instant::now();
        if now >= deadline {
          break None;
        }
        match cvar.wait_timeout(guard, deadline - now) {
          Ok((next, timeout)) => {
            guard = next;
            if timeout.timed_out() {
              break guard.take();
            }
          }
          Err(_) => break None,
        }
      }
    } else {
      None
    };

    if let Ok(mut pending) = self.pending_client_responses.lock() {
      pending.remove(&req_id);
    }

    if let Some(resp) = response {
      if let Some(roots_arr) = resp
        .get("result")
        .and_then(|r| r.get("roots"))
        .and_then(|r| r.as_array())
      {
        let first_file_root = roots_arr
          .iter()
          .filter_map(|entry| entry.get("uri").and_then(|u| u.as_str()))
          .find_map(file_url_to_path);
        if self.roots.refresh_generation.load(Ordering::Acquire) == generation {
          if let Ok(mut cached) = self.roots.cached_root.lock() {
            *cached = first_file_root;
          }
          self.roots.dirty.store(false, Ordering::Release);
        }
      }
    }

    self.roots.cached_root.lock().ok().and_then(|g| g.clone())
  }

  fn resolve_default_cwd(&self) -> Option<String> {
    if !self.roots.supports_roots.load(Ordering::Acquire) {
      return None;
    }
    let cached_empty = self
      .roots
      .cached_root
      .lock()
      .map(|g| g.is_none())
      .unwrap_or(true);
    if self.roots.dirty.load(Ordering::Acquire) || cached_empty {
      return self.request_client_roots();
    }
    self.roots.cached_root.lock().ok().and_then(|g| g.clone())
  }
}

pub fn run_stdio_server(config: McpServerConfig) -> Result<(), String> {
  let selection = resolve_surface_selection(config.surfaces.as_deref())?;
  let instructions = compose_instructions(&selection.surfaces);
  let runtime = SurfaceRuntime::new(
    &selection.surfaces,
    config.search_repository_excludes.as_deref(),
    config.background_handoff_after_ms,
    config.wait_timeout_ms,
  );
  let max_frame_bytes = config.max_frame_bytes.unwrap_or(DEFAULT_FRAME_BYTES);

  let state = Arc::new(ServerState {
    surfaces: selection.surfaces,
    instructions,
    runtime,
    writer: Mutex::new(BufWriter::new(io::stdout())),
    next_server_req_id: AtomicU64::new(100_000),
    pending_client_responses: Mutex::new(HashMap::new()),
    roots: ClientRootsState::new(),
  });

  let stdin = io::stdin();
  let mut reader = BufReader::with_capacity(64 * 1024, stdin.lock());

  loop {
    match read_next_frame(&mut reader, max_frame_bytes) {
      Ok(FrameEvent::Eof) => break,
      Ok(FrameEvent::Oversized { request_id, bytes }) => {
        eprintln!("atrium-mcp: dropped oversized frame ({bytes} bytes > {max_frame_bytes} limit)");
        if let Some(id) = request_id {
          let _ = state.send_json(&frame_too_large_response(id));
        }
      }
      Ok(FrameEvent::Malformed { diagnostic }) => {
        eprintln!("atrium-mcp: skipped malformed frame: {diagnostic}");
      }
      Ok(FrameEvent::Message(msg)) => {
        handle_incoming_message(&state, msg);
      }
      Err(err) => {
        eprintln!("atrium-mcp: stdio read error: {err}");
        break;
      }
    }
  }

  Ok(())
}

fn handle_incoming_message(state: &Arc<ServerState>, msg: Value) {
  // Check if this is a client response to one of our server-initiated requests (e.g., roots/list).
  if msg.get("method").is_none() {
    if let Some(id_num) = msg.get("id").and_then(|v| v.as_u64()) {
      let waiter = state
        .pending_client_responses
        .lock()
        .ok()
        .and_then(|mut map| map.remove(&id_num));
      if let Some(w) = waiter {
        let (lock, cvar) = &*w.pair;
        if let Ok(mut guard) = lock.lock() {
          *guard = Some(msg);
          cvar.notify_all();
        }
      }
    }
    return;
  }

  let Some(method) = msg.get("method").and_then(|m| m.as_str()) else {
    return;
  };
  let id = msg.get("id").cloned();
  let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

  match method {
    "initialize" => {
      if params
        .get("capabilities")
        .and_then(|c| c.get("roots"))
        .is_some()
      {
        state.roots.supports_roots.store(true, Ordering::Release);
      }
      let requested_version = params
        .get("protocolVersion")
        .and_then(|v| v.as_str())
        .unwrap_or(DEFAULT_PROTOCOL_VERSION);
      let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested_version) {
        requested_version
      } else {
        DEFAULT_PROTOCOL_VERSION
      };
      if let Some(req_id) = id {
        let resp = json!({
          "jsonrpc": "2.0",
          "id": req_id,
          "result": {
            "protocolVersion": negotiated,
            "capabilities": {
              "tools": {
                "listChanged": false
              }
            },
            "serverInfo": {
              "name": "atrium",
              "version": env!("CARGO_PKG_VERSION")
            },
            "instructions": state.instructions
          }
        });
        let _ = state.send_json(&resp);
      }
    }
    "notifications/initialized" => {
      state.roots.dirty.store(true, Ordering::Release);
      if state.roots.supports_roots.load(Ordering::Acquire) {
        let state_bg = Arc::clone(state);
        thread::spawn(move || {
          let _ = state_bg.request_client_roots();
        });
      }
    }
    "notifications/roots/list_changed" => {
      state.roots.dirty.store(true, Ordering::Release);
      state
        .roots
        .refresh_generation
        .fetch_add(1, Ordering::AcqRel);
      if state.roots.supports_roots.load(Ordering::Acquire) {
        let state_bg = Arc::clone(state);
        thread::spawn(move || {
          let _ = state_bg.request_client_roots();
        });
      }
    }
    "notifications/cancelled" => {}
    "ping" => {
      if let Some(req_id) = id {
        let _ = state.send_json(&json!({
          "jsonrpc": "2.0",
          "id": req_id,
          "result": {}
        }));
      }
    }
    "tools/list" => {
      if let Some(req_id) = id {
        let tools = list_tool_definitions(&state.surfaces);
        let _ = state.send_json(&json!({
          "jsonrpc": "2.0",
          "id": req_id,
          "result": {
            "tools": tools
          }
        }));
      }
    }
    "tools/call" => {
      let Some(req_id) = id else {
        return;
      };
      let state_bg = Arc::clone(state);
      thread::spawn(move || {
        let tool_name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
        let tool_args = params
          .get("arguments")
          .cloned()
          .unwrap_or_else(|| json!({}));

        let default_cwd = if tool_name == "run" && tool_args.get("cwd").is_none() {
          state_bg.resolve_default_cwd()
        } else {
          None
        };

        let response =
          match dispatch_tool_call(&state_bg.runtime, tool_name, &tool_args, default_cwd) {
            Ok(output) => json!({
              "jsonrpc": "2.0",
              "id": req_id,
              "result": output.to_mcp_result()
            }),
            Err(err_msg) => json!({
              "jsonrpc": "2.0",
              "id": req_id,
              "error": {
                "code": -32602,
                "message": err_msg
              }
            }),
          };
        let _ = state_bg.send_json(&response);
      });
    }
    _ => {
      if let Some(req_id) = id {
        let _ = state.send_json(&json!({
          "jsonrpc": "2.0",
          "id": req_id,
          "error": {
            "code": -32601,
            "message": format!("Method not found: {method}")
          }
        }));
      }
    }
  }
}

/// Decodes a `file://` URI into a local filesystem path (matching Node's `fileURLToPath`).
pub fn file_url_to_path(uri: &str) -> Option<String> {
  let rest = uri.strip_prefix("file://")?;
  let raw_path = if let Some(after_localhost) = rest.strip_prefix("localhost/") {
    format!("/{after_localhost}")
  } else if rest.starts_with('/') {
    rest.to_string()
  } else {
    // UNC path `file://server/share/...` on Windows
    #[cfg(windows)]
    {
      let decoded = percent_decode(rest);
      return Some(format!("\\\\{}", decoded.replace('/', "\\")));
    }
    #[cfg(not(windows))]
    {
      return None;
    }
  };

  let decoded = percent_decode(&raw_path);
  #[cfg(windows)]
  {
    let bytes = decoded.as_bytes();
    if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
      return Some(decoded[1..].replace('/', "\\"));
    }
    Some(decoded.replace('/', "\\"))
  }
  #[cfg(not(windows))]
  {
    Some(decoded)
  }
}

fn percent_decode(input: &str) -> String {
  let bytes = input.as_bytes();
  let mut out = Vec::with_capacity(bytes.len());
  let mut i = 0;
  while i < bytes.len() {
    if bytes[i] == b'%' && i + 2 < bytes.len() {
      if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
        out.push((hi << 4) | lo);
        i += 3;
        continue;
      }
    }
    out.push(bytes[i]);
    i += 1;
  }
  String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
  match b {
    b'0'..=b'9' => Some(b - b'0'),
    b'a'..=b'f' => Some(b - b'a' + 10),
    b'A'..=b'F' => Some(b - b'A' + 10),
    _ => None,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn decodes_file_uris_cleanly() {
    #[cfg(windows)]
    {
      assert_eq!(
        file_url_to_path("file:///C:/Users/marcusm/repos/atrium").as_deref(),
        Some("C:\\Users\\marcusm\\repos\\atrium")
      );
      assert_eq!(
        file_url_to_path("file:///C:/My%20Repo/src").as_deref(),
        Some("C:\\My Repo\\src")
      );
    }
    #[cfg(not(windows))]
    {
      assert_eq!(
        file_url_to_path("file:///tmp/my%20repo").as_deref(),
        Some("/tmp/my repo")
      );
    }
  }
}
