use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::artifacts::{materialize_run_output, OutputValue, DEFAULT_INLINE_OUTPUT_LIMIT_BYTES};
use crate::queue::{
  default_execution_queue, ExecutionQueue, ExecutionQueueMetrics, ExecutionQueuePermit,
};
use crate::shells::is_denied_shell;

pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_PROGRESS_OUTPUT_LIMIT_BYTES: usize = 32_768;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum FileOrTextValue {
  Text(String),
  File { file: String },
}

pub type ArgValue = FileOrTextValue;
pub type StdinValue = FileOrTextValue;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunExecutableInput {
  pub tool: String,
  #[serde(default)]
  pub args: Vec<ArgValue>,
  pub cwd: Option<String>,
  pub stdin: Option<StdinValue>,
  pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RunningExecutableProgress {
  pub stdout: String,
  pub stderr: String,
  pub stdout_bytes: usize,
  pub stderr_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RunError {
  pub code: String,
  pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GenericCommandMetrics {
  pub kind: String,
  pub command_hash: String,
  pub command_length: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RunExecutableMetrics {
  pub child_tool: String,
  pub duration_ms: u64,
  pub exit_code: Option<i32>,
  pub signal: Option<String>,
  pub timed_out: bool,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub cancelled: Option<bool>,
  pub stdout_bytes: usize,
  pub stderr_bytes: usize,
  pub stdin_bytes: usize,
  pub arg_count: usize,
  pub arg_hash: String,
  pub arg_shape: Vec<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub cwd_hash: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub queue_limit: Option<usize>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub queue_wait_ms: Option<u64>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub queue_depth_at_enqueue: Option<usize>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub queue_active_at_enqueue: Option<usize>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub queue_active_at_start: Option<usize>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub semantic: Option<GenericCommandMetrics>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RunExecutableResult {
  pub ok: bool,
  pub tool: String,
  pub timing_ms: u64,
  pub metrics: RunExecutableMetrics,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub stdout: Option<OutputValue>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub stderr: Option<OutputValue>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub error: Option<RunError>,
}

#[derive(Clone)]
pub enum ExecutionQueueOption {
  Default,
  Custom(Arc<ExecutionQueue>),
  Disabled,
}

#[derive(Clone)]
pub struct StartExecutableRunOptions {
  pub timeout_ms: Option<u64>,
  pub execution_queue: ExecutionQueueOption,
}

impl Default for StartExecutableRunOptions {
  fn default() -> Self {
    Self {
      timeout_ms: None,
      execution_queue: ExecutionQueueOption::Default,
    }
  }
}

struct RunningState {
  done: Mutex<Option<RunExecutableResult>>,
  condvar: Condvar,
  progress: Mutex<ProgressBuffers>,
  child_pid: AtomicU32,
  cancel_requested: Arc<AtomicBool>,
  queue_for_cancel: Option<Arc<ExecutionQueue>>,
}

struct ProgressBuffers {
  stdout_tail: Vec<u8>,
  stderr_tail: Vec<u8>,
  stdout_bytes: usize,
  stderr_bytes: usize,
}

impl ProgressBuffers {
  fn new() -> Self {
    Self {
      stdout_tail: Vec::new(),
      stderr_tail: Vec::new(),
      stdout_bytes: 0,
      stderr_bytes: 0,
    }
  }

  fn record(&mut self, is_stdout: bool, chunk: &[u8]) {
    let (tail, count) = if is_stdout {
      (&mut self.stdout_tail, &mut self.stdout_bytes)
    } else {
      (&mut self.stderr_tail, &mut self.stderr_bytes)
    };
    *count += chunk.len();
    if chunk.len() >= DEFAULT_PROGRESS_OUTPUT_LIMIT_BYTES {
      tail.clear();
      tail.extend_from_slice(&chunk[chunk.len() - DEFAULT_PROGRESS_OUTPUT_LIMIT_BYTES..]);
    } else {
      tail.extend_from_slice(chunk);
      if tail.len() > DEFAULT_PROGRESS_OUTPUT_LIMIT_BYTES {
        let drop_len = tail.len() - DEFAULT_PROGRESS_OUTPUT_LIMIT_BYTES;
        tail.drain(..drop_len);
      }
    }
  }

  fn snapshot(&self) -> RunningExecutableProgress {
    RunningExecutableProgress {
      stdout: String::from_utf8_lossy(&self.stdout_tail).into_owned(),
      stderr: String::from_utf8_lossy(&self.stderr_tail).into_owned(),
      stdout_bytes: self.stdout_bytes,
      stderr_bytes: self.stderr_bytes,
    }
  }
}

#[derive(Clone)]
pub struct RunningExecutable {
  pub started_at: String,
  state: Arc<RunningState>,
}

impl RunningExecutable {
  pub fn progress(&self) -> RunningExecutableProgress {
    self
      .state
      .progress
      .lock()
      .unwrap_or_else(|e| e.into_inner())
      .snapshot()
  }

  pub fn pid(&self) -> Option<u32> {
    let pid = self.state.child_pid.load(Ordering::Acquire);
    if pid == 0 {
      None
    } else {
      Some(pid)
    }
  }

  pub fn is_finished(&self) -> bool {
    self
      .state
      .done
      .lock()
      .unwrap_or_else(|e| e.into_inner())
      .is_some()
  }

  pub fn try_result(&self) -> Option<RunExecutableResult> {
    self
      .state
      .done
      .lock()
      .unwrap_or_else(|e| e.into_inner())
      .clone()
  }

  pub fn wait(&self) -> RunExecutableResult {
    let mut guard = self.state.done.lock().unwrap_or_else(|e| e.into_inner());
    loop {
      if let Some(result) = guard.as_ref() {
        return result.clone();
      }
      guard = self
        .state
        .condvar
        .wait(guard)
        .unwrap_or_else(|e| e.into_inner());
    }
  }

  pub fn wait_timeout(&self, timeout: Duration) -> Option<RunExecutableResult> {
    let deadline = Instant::now() + timeout;
    let mut guard = self.state.done.lock().unwrap_or_else(|e| e.into_inner());
    loop {
      if let Some(result) = guard.as_ref() {
        return Some(result.clone());
      }
      let now = Instant::now();
      if now >= deadline {
        return None;
      }
      let (next_guard, _) = self
        .state
        .condvar
        .wait_timeout(guard, deadline - now)
        .unwrap_or_else(|e| e.into_inner());
      guard = next_guard;
    }
  }

  pub fn cancel(&self) {
    self.state.cancel_requested.store(true, Ordering::Release);
    if let Some(queue) = &self.state.queue_for_cancel {
      queue.notify_cancel();
    }
    let pid = self.state.child_pid.load(Ordering::Acquire);
    if pid != 0 {
      terminate_owned_process_tree(pid);
    }
    // Wait briefly for the worker thread to observe termination and finalize result.
    let _ = self.wait_timeout(Duration::from_secs(5));
  }
}

pub fn run_executable(
  input: &RunExecutableInput,
  options: StartExecutableRunOptions,
) -> std::io::Result<RunExecutableResult> {
  let running = start_executable_run(input, options)?;
  Ok(running.wait())
}

pub fn start_executable_run(
  input: &RunExecutableInput,
  options: StartExecutableRunOptions,
) -> std::io::Result<RunningExecutable> {
  let resolved_args = resolve_arg_values(&input.args, input.cwd.as_deref())?;
  let resolved_stdin = resolve_stdin_value(input.stdin.as_ref(), input.cwd.as_deref())?;
  let started_instant = Instant::now();
  let started_at = now_iso8601_utc();

  let queue_opt = match options.execution_queue {
    ExecutionQueueOption::Default => Some(Arc::clone(default_execution_queue())),
    ExecutionQueueOption::Custom(q) => Some(q),
    ExecutionQueueOption::Disabled => None,
  };

  let state = Arc::new(RunningState {
    done: Mutex::new(None),
    condvar: Condvar::new(),
    progress: Mutex::new(ProgressBuffers::new()),
    child_pid: AtomicU32::new(0),
    cancel_requested: Arc::new(AtomicBool::new(false)),
    queue_for_cancel: queue_opt.clone(),
  });

  let handle = RunningExecutable {
    started_at,
    state: Arc::clone(&state),
  };

  if input.tool.trim().is_empty() {
    let result = failed_before_spawn(
      input,
      &resolved_args,
      resolved_stdin.as_deref(),
      started_instant,
      "InvalidTool",
      "Tool name is required.",
      None,
    );
    finish_state(&state, result);
    return Ok(handle);
  }

  if is_denied_shell(&input.tool) {
    let result = failed_before_spawn(
      input,
      &resolved_args,
      resolved_stdin.as_deref(),
      started_instant,
      "DeniedShell",
      &format!("{} is denied in Atrium.", input.tool),
      None,
    );
    finish_state(&state, result);
    return Ok(handle);
  }

  let timeout_ms = options
    .timeout_ms
    .or(input.timeout_ms)
    .unwrap_or(DEFAULT_TIMEOUT_MS);
  let input_owned = input.clone();
  let state_worker = Arc::clone(&state);

  thread::spawn(move || {
    let result = execute_worker(
      &input_owned,
      &resolved_args,
      resolved_stdin.as_deref(),
      timeout_ms,
      started_instant,
      queue_opt,
      &state_worker,
    );
    finish_state(&state_worker, result);
  });

  Ok(handle)
}

fn finish_state(state: &Arc<RunningState>, result: RunExecutableResult) {
  let mut guard = state.done.lock().unwrap_or_else(|e| e.into_inner());
  *guard = Some(result);
  state.condvar.notify_all();
}

struct SpawnAttempt {
  stdout: Vec<u8>,
  stderr: Vec<u8>,
  exit_code: Option<i32>,
  signal: Option<String>,
  timed_out: bool,
  cancelled: bool,
  spawn_error: Option<String>,
  stdin_error: Option<String>,
}

fn execute_worker(
  input: &RunExecutableInput,
  args: &[String],
  stdin: Option<&str>,
  timeout_ms: u64,
  started_instant: Instant,
  queue_opt: Option<Arc<ExecutionQueue>>,
  state: &Arc<RunningState>,
) -> RunExecutableResult {
  let permit: Option<ExecutionQueuePermit> = if let Some(queue) = queue_opt {
    match queue.acquire(Some(&state.cancel_requested)) {
      Ok(p) => Some(p),
      Err(_) => {
        return cancelled_result(
          input,
          args,
          stdin,
          started_instant,
          None,
          Vec::new(),
          Vec::new(),
        );
      }
    }
  } else {
    None
  };
  let queue_metrics = permit.as_ref().map(|p| p.metrics().clone());

  if state.cancel_requested.load(Ordering::Acquire) {
    return cancelled_result(
      input,
      args,
      stdin,
      started_instant,
      queue_metrics.as_ref(),
      Vec::new(),
      Vec::new(),
    );
  }

  let resolved_tool = resolve_tool_path(&input.tool).unwrap_or_else(|| input.tool.clone());
  let attempt = spawn_once(
    &resolved_tool,
    args,
    input.cwd.as_deref(),
    stdin,
    timeout_ms,
    state,
  );

  if attempt.cancelled || state.cancel_requested.load(Ordering::Acquire) {
    return cancelled_result(
      input,
      args,
      stdin,
      started_instant,
      queue_metrics.as_ref(),
      attempt.stdout,
      attempt.stderr,
    );
  }

  if let Some(spawn_err) = attempt.spawn_error {
    return failed_before_spawn(
      input,
      args,
      stdin,
      started_instant,
      "SpawnError",
      &spawn_err,
      queue_metrics.as_ref(),
    );
  }

  let timing_ms = started_instant.elapsed().as_millis() as u64;
  let run_output = match materialize_run_output(
    &attempt.stdout,
    &attempt.stderr,
    DEFAULT_INLINE_OUTPUT_LIMIT_BYTES,
  ) {
    Ok(output) => output,
    Err(err) => {
      return failed_before_spawn(
        input,
        args,
        stdin,
        started_instant,
        "OutputMaterializeError",
        &err.to_string(),
        queue_metrics.as_ref(),
      );
    }
  };
  let (stdout_val, stderr_val) = (run_output.stdout, run_output.stderr);

  let error = if attempt.timed_out {
    Some(RunError {
      code: "Timeout".to_string(),
      message: format!("Process exceeded timeoutMs={timeout_ms}."),
    })
  } else if attempt.exit_code != Some(0) {
    Some(RunError {
      code: "NonZeroExit".to_string(),
      message: format!(
        "Process exited with code {}.",
        attempt
          .exit_code
          .map(|c| c.to_string())
          .unwrap_or_else(|| "null".to_string())
      ),
    })
  } else {
    attempt.stdin_error.as_ref().map(|msg| RunError {
      code: "StdinError".to_string(),
      message: format!("Failed to write child stdin: {msg}"),
    })
  };

  RunExecutableResult {
    ok: error.is_none(),
    tool: input.tool.clone(),
    timing_ms,
    metrics: build_run_metrics(
      input,
      args,
      stdin,
      &attempt,
      timing_ms,
      queue_metrics.as_ref(),
      false,
    ),
    stdout: stdout_val,
    stderr: stderr_val,
    error,
  }
}

struct PreparedSpawn {
  command: String,
  args: Vec<String>,
  #[cfg(windows)]
  windows_verbatim_raw_arg: Option<String>,
}

fn prepare_spawn(tool: &str, args: Vec<String>) -> PreparedSpawn {
  #[cfg(windows)]
  {
    let lower = tool.to_ascii_lowercase();
    if lower.ends_with(".cmd") || lower.ends_with(".bat") {
      if let Some(node_script) = read_node_cmd_shim_script_cached(tool) {
        let node_exe = resolve_tool_path("node").unwrap_or_else(|| "node.exe".to_string());
        let mut node_args = Vec::with_capacity(args.len() + 1);
        node_args.push(node_script);
        node_args.extend(args);
        return PreparedSpawn {
          command: node_exe,
          args: node_args,
          windows_verbatim_raw_arg: None,
        };
      }
      let invocation = quote_windows_command_invocation(tool, &args);
      return PreparedSpawn {
        command: "cmd.exe".to_string(),
        args: vec!["/d".to_string(), "/s".to_string(), "/c".to_string()],
        windows_verbatim_raw_arg: Some(invocation),
      };
    }
  }

  PreparedSpawn {
    command: tool.to_string(),
    args,
    #[cfg(windows)]
    windows_verbatim_raw_arg: None,
  }
}

fn spawn_once(
  tool: &str,
  args: &[String],
  cwd: Option<&str>,
  stdin: Option<&str>,
  timeout_ms: u64,
  state: &Arc<RunningState>,
) -> SpawnAttempt {
  let effective_args = with_python_utf8_mode(tool, args);
  let prepared = prepare_spawn(tool, effective_args);

  if state.cancel_requested.load(Ordering::Acquire) {
    return SpawnAttempt {
      stdout: Vec::new(),
      stderr: Vec::new(),
      exit_code: None,
      signal: None,
      timed_out: false,
      cancelled: true,
      spawn_error: None,
      stdin_error: None,
    };
  }

  let mut cmd = Command::new(&prepared.command);
  cmd
    .args(&prepared.args)
    .stdin(if stdin.is_some() {
      Stdio::piped()
    } else {
      Stdio::null()
    })
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

  if let Some(dir) = cwd {
    cmd.current_dir(dir);
  }

  #[cfg(windows)]
  {
    use std::os::windows::process::CommandExt;
    if let Some(raw_tail) = &prepared.windows_verbatim_raw_arg {
      cmd.raw_arg(raw_tail);
    }
    cmd.creation_flags(CREATE_NO_WINDOW);
  }

  #[cfg(unix)]
  {
    crate::platform_ffi::configure_unix_process_group(&mut cmd);
  }

  let mut child: Child = match cmd.spawn() {
    Ok(child) => child,
    Err(err) => {
      return SpawnAttempt {
        stdout: Vec::new(),
        stderr: Vec::new(),
        exit_code: None,
        signal: None,
        timed_out: false,
        cancelled: false,
        spawn_error: Some(format!("spawn {} {}", prepared.command, err)),
        stdin_error: None,
      };
    }
  };

  let child_pid = child.id();
  state.child_pid.store(child_pid, Ordering::Release);

  let child_stdin = child.stdin.take();
  let child_stdout = child.stdout.take();
  let child_stderr = child.stderr.take();

  // Stream stdin on a dedicated thread only when stdin is provided to prevent pipe deadlocks.
  let stdin_thread = stdin.map(|data| {
    let stdin_owned = data.to_owned();
    thread::spawn(move || -> Option<String> {
      let mut writer = child_stdin?;
      if let Err(err) = writer.write_all(stdin_owned.as_bytes()) {
        if err.kind() != std::io::ErrorKind::BrokenPipe {
          return Some(err.to_string());
        }
      }
      let _ = writer.flush();
      drop(writer);
      None
    })
  });

  let state_out = Arc::clone(state);
  let stdout_thread = thread::spawn(move || -> Vec<u8> {
    let mut out = Vec::new();
    let Some(mut reader) = child_stdout else {
      return out;
    };
    let mut buf = [0u8; 65_536];
    while let Ok(n) = reader.read(&mut buf) {
      if n == 0 {
        break;
      }
      out.extend_from_slice(&buf[..n]);
      state_out
        .progress
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record(true, &buf[..n]);
    }
    out
  });

  let state_err = Arc::clone(state);
  let stderr_thread = thread::spawn(move || -> Vec<u8> {
    let mut out = Vec::new();
    let Some(mut reader) = child_stderr else {
      return out;
    };
    let mut buf = [0u8; 65_536];
    while let Ok(n) = reader.read(&mut buf) {
      if n == 0 {
        break;
      }
      out.extend_from_slice(&buf[..n]);
      state_err
        .progress
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record(false, &buf[..n]);
    }
    out
  });

  // Watch for exit, timeout, or cancellation without spinning or coarse Windows sleep ticks.
  let deadline = Instant::now() + Duration::from_millis(timeout_ms);
  let mut timed_out = false;
  let mut cancelled = false;
  let mut killed_once = false;
  #[cfg(not(windows))]
  let mut poll_sleep = Duration::from_millis(1);

  let status = loop {
    match child.try_wait() {
      Ok(Some(exit_status)) => break Some(exit_status),
      Ok(None) => {
        let now = Instant::now();
        if state.cancel_requested.load(Ordering::Acquire) {
          cancelled = true;
          if !killed_once {
            killed_once = true;
            terminate_owned_process_tree(child_pid);
            let _ = child.kill();
          }
        } else if now >= deadline {
          timed_out = true;
          if !killed_once {
            killed_once = true;
            terminate_owned_process_tree(child_pid);
            let _ = child.kill();
          }
        }
        #[cfg(windows)]
        {
          // Wait directly on the Win32 process handle so exit wakes immediately (~0.01ms)
          // instead of waiting for a 15.6ms thread::sleep timer tick.
          let remaining_ms = if killed_once {
            50u32
          } else {
            deadline
              .saturating_duration_since(now)
              .as_millis()
              .clamp(1, 200) as u32
          };
          crate::platform_ffi::wait_for_windows_child_handle(&child, remaining_ms);
        }
        #[cfg(not(windows))]
        {
          thread::sleep(poll_sleep);
          if poll_sleep < Duration::from_millis(10) {
            poll_sleep = (poll_sleep * 2).min(Duration::from_millis(10));
          }
        }
      }
      Err(_) => break None,
    }
  };

  let stdin_error = stdin_thread.and_then(|handle| handle.join().ok().flatten());
  let stdout = stdout_thread.join().unwrap_or_default();
  let stderr = stderr_thread.join().unwrap_or_default();

  let (exit_code, signal) = match status {
    Some(s) => {
      #[cfg(unix)]
      {
        use std::os::unix::process::ExitStatusExt;
        (s.code(), s.signal().map(|sig| format!("SIG{sig}")))
      }
      #[cfg(not(unix))]
      {
        (s.code(), None)
      }
    }
    None => (None, None),
  };

  SpawnAttempt {
    stdout,
    stderr,
    exit_code,
    signal,
    timed_out,
    cancelled,
    spawn_error: None,
    stdin_error,
  }
}

/// Fast in-process executable resolution using PATH + PATHEXT (zero `where.exe` spawn).
pub fn resolve_tool_path(tool: &str) -> Option<String> {
  if tool.is_empty() {
    return None;
  }

  let has_sep = tool.contains('\\') || tool.contains('/');
  if has_sep {
    let p = Path::new(tool);
    if p.is_file() {
      return Some(p.to_string_lossy().into_owned());
    }
    #[cfg(windows)]
    {
      for ext in [".exe", ".cmd", ".bat", ".com"] {
        let candidate = format!("{tool}{ext}");
        if Path::new(&candidate).is_file() {
          return Some(candidate);
        }
      }
    }
    return None;
  }

  let path_env = env::var("PATH").unwrap_or_default();
  let cache_key = format!("{}|{}", tool.to_ascii_lowercase(), path_env.len());

  static TOOL_CACHE: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();
  let cache = TOOL_CACHE.get_or_init(|| RwLock::new(HashMap::new()));

  if let Ok(guard) = cache.read() {
    if let Some(hit) = guard.get(&cache_key) {
      if Path::new(hit).is_file() {
        return Some(hit.clone());
      }
    }
  }

  let resolved = resolve_on_path(tool, &path_env)?;
  if let Ok(mut guard) = cache.write() {
    guard.insert(cache_key, resolved.clone());
  }
  Some(resolved)
}

fn resolve_on_path(tool: &str, path_env: &str) -> Option<String> {
  #[cfg(windows)]
  {
    let has_ext = Path::new(tool).extension().is_some();
    let pathext_raw = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
    let mut exts: Vec<String> = pathext_raw
      .split(';')
      .map(|s| s.trim().to_ascii_lowercase())
      .filter(|s| !s.is_empty())
      .collect();
    for preferred in [".exe", ".cmd", ".bat"] {
      if !exts.iter().any(|e| e == preferred) {
        exts.push(preferred.to_string());
      }
    }

    for dir in env::split_paths(path_env) {
      if dir.as_os_str().is_empty() {
        continue;
      }
      if has_ext {
        let candidate = dir.join(tool);
        if candidate.is_file() {
          return Some(candidate.to_string_lossy().into_owned());
        }
      } else {
        // Prefer .exe / .cmd / .bat over extensionless POSIX scripts in npm/git shims.
        for ext in &exts {
          let candidate = dir.join(format!("{tool}{ext}"));
          if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
          }
        }
        let bare = dir.join(tool);
        if bare.is_file() {
          return Some(bare.to_string_lossy().into_owned());
        }
      }
    }
    None
  }

  #[cfg(not(windows))]
  {
    for dir in env::split_paths(path_env) {
      let candidate = dir.join(tool);
      if candidate.is_file() {
        return Some(candidate.to_string_lossy().into_owned());
      }
    }
    None
  }
}

#[cfg(windows)]
fn read_node_cmd_shim_script_cached(cmd_path: &str) -> Option<String> {
  let meta = fs::metadata(cmd_path).ok()?;
  let mtime = meta
    .modified()
    .ok()
    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
    .map(|d| d.as_nanos())
    .unwrap_or(0);
  let key = format!("{}:{}:{}", cmd_path, meta.len(), mtime);

  static SHIM_CACHE: OnceLock<RwLock<HashMap<String, Option<String>>>> = OnceLock::new();
  let cache = SHIM_CACHE.get_or_init(|| RwLock::new(HashMap::new()));

  if let Ok(guard) = cache.read() {
    if let Some(hit) = guard.get(&key) {
      return hit.clone();
    }
  }

  let parsed = read_node_cmd_shim_script(cmd_path);
  if let Ok(mut guard) = cache.write() {
    guard.insert(key, parsed.clone());
  }
  parsed
}

#[cfg(windows)]
fn read_node_cmd_shim_script(cmd_path: &str) -> Option<String> {
  let content = fs::read_to_string(cmd_path).ok()?;
  let parent = Path::new(cmd_path).parent()?;

  // Pattern 1: "%_prog%" "%dp0%\<script>" %*
  if let Some(script) = extract_dp0_script(&content, "\"%_prog%\"") {
    return Some(parent.join(script).to_string_lossy().into_owned());
  }

  // Pattern 2: SET "VAR=%~dp0\<script>" ... "%NODE%" "%VAR%" %*
  for line in content.lines() {
    let trimmed = line.trim();
    let upper = trimmed.to_ascii_uppercase();
    if let Some(rest) = upper.strip_prefix("SET ") {
      let rest_orig = &trimmed[trimmed.len() - rest.len()..];
      let cleaned = rest_orig.trim().trim_matches('"');
      if let Some((var_name, rhs)) = cleaned.split_once('=') {
        let rhs_lower = rhs.to_ascii_lowercase();
        if let Some(idx) = rhs_lower.find("%~dp0\\") {
          let rel = &rhs[idx + 6..];
          let var_token = format!("\"%{var_name}%\"");
          if content
            .to_ascii_lowercase()
            .contains(&var_token.to_ascii_lowercase())
          {
            return Some(parent.join(rel).to_string_lossy().into_owned());
          }
        }
      }
    }
  }

  None
}

#[cfg(windows)]
fn extract_dp0_script(content: &str, prog_marker: &str) -> Option<String> {
  let mut search_from = 0;
  while let Some(pos) = content[search_from..].find(prog_marker) {
    let after = &content[search_from + pos + prog_marker.len()..];
    let after_trim = after.trim_start();
    if let Some(rest) = after_trim.strip_prefix("\"%dp0%\\") {
      if let Some(end_quote) = rest.find('"') {
        let script = &rest[..end_quote];
        let trailing = rest[end_quote + 1..].trim_start();
        if trailing.starts_with("%*") {
          return Some(script.to_string());
        }
      }
    }
    search_from += pos + prog_marker.len();
  }
  None
}

#[cfg(windows)]
fn quote_windows_command_invocation(command: &str, args: &[String]) -> String {
  let mut parts = Vec::with_capacity(args.len() + 1);
  parts.push(quote_windows_command_part(command));
  for arg in args {
    parts.push(quote_windows_command_argument(arg));
  }
  format!("\"{}\"", parts.join(" "))
}

#[cfg(windows)]
fn quote_windows_command_part(value: &str) -> String {
  let mut escaped = String::with_capacity(value.len() + 2);
  escaped.push('"');
  for ch in value.chars() {
    if matches!(ch, '"' | '^' | '&' | '|' | '<' | '>' | '(' | ')') {
      escaped.push('^');
    }
    escaped.push(ch);
  }
  escaped.push('"');
  escaped
}

#[cfg(windows)]
fn quote_windows_command_argument(value: &str) -> String {
  if value.is_empty()
    || value
      .chars()
      .any(|ch| ch.is_whitespace() || matches!(ch, '"' | '^' | '&' | '|' | '<' | '>' | '(' | ')'))
  {
    quote_windows_command_part(value)
  } else {
    value.to_string()
  }
}

#[cfg(any(windows, test))]
fn is_python_interpreter(tool: &str) -> bool {
  let file_name = Path::new(tool)
    .file_name()
    .and_then(|s| s.to_str())
    .unwrap_or(tool)
    .to_ascii_lowercase();
  let stem = file_name.strip_suffix(".exe").unwrap_or(&file_name);
  let Some(rest) = stem.strip_prefix("python") else {
    return false;
  };
  if rest.is_empty() {
    return true;
  }
  let mut parts = rest.split('.');
  let Some(major) = parts.next() else {
    return false;
  };
  if major.is_empty() || !major.bytes().all(|b| b.is_ascii_digit()) {
    return false;
  }
  match parts.next() {
    None => true,
    Some(minor) => {
      parts.next().is_none() && !minor.is_empty() && minor.bytes().all(|b| b.is_ascii_digit())
    }
  }
}

#[cfg(any(windows, test))]
fn leading_options_request_utf8_mode(args: &[String]) -> bool {
  let mut i = 0;
  while i < args.len() {
    let arg = &args[i];
    if arg == "-c" || arg == "-m" || arg == "--" || arg == "-" || !arg.starts_with('-') {
      return false;
    }
    if arg == "-X" {
      if let Some(val) = args.get(i + 1) {
        let lower = val.to_ascii_lowercase();
        if lower == "utf8" || lower.starts_with("utf8=") {
          return true;
        }
      }
      i += 2;
      continue;
    }
    let lower = arg.to_ascii_lowercase();
    if lower == "-xutf8" || lower.starts_with("-xutf8=") {
      return true;
    }
    i += 1;
  }
  false
}

pub fn with_python_utf8_mode(tool: &str, args: &[String]) -> Vec<String> {
  #[cfg(windows)]
  {
    if !is_python_interpreter(tool) || leading_options_request_utf8_mode(args) {
      return args.to_vec();
    }
    let mut out = Vec::with_capacity(args.len() + 2);
    out.push("-X".to_string());
    out.push("utf8".to_string());
    out.extend_from_slice(args);
    out
  }
  #[cfg(not(windows))]
  {
    let _ = tool;
    args.to_vec()
  }
}

pub fn terminate_owned_process_tree(pid: u32) {
  #[cfg(windows)]
  {
    crate::platform_ffi::terminate_windows_process_tree(pid);
  }

  #[cfg(unix)]
  {
    crate::platform_ffi::signal_unix_process_group(pid, 15); // SIGTERM
    thread::sleep(Duration::from_millis(250));
    if is_process_alive(pid) {
      crate::platform_ffi::signal_unix_process_group(pid, 9); // SIGKILL
    }
  }
}

pub fn is_process_alive(pid: u32) -> bool {
  crate::platform_ffi::is_process_alive(pid)
}

fn resolve_arg_values(args: &[ArgValue], cwd: Option<&str>) -> std::io::Result<Vec<String>> {
  let mut out = Vec::with_capacity(args.len());
  for arg in args {
    match arg {
      FileOrTextValue::Text(s) => out.push(s.clone()),
      FileOrTextValue::File { file } => out.push(read_text_file(file, cwd)?),
    }
  }
  Ok(out)
}

fn resolve_stdin_value(
  stdin: Option<&StdinValue>,
  cwd: Option<&str>,
) -> std::io::Result<Option<String>> {
  match stdin {
    None => Ok(None),
    Some(FileOrTextValue::Text(s)) => Ok(Some(s.clone())),
    Some(FileOrTextValue::File { file }) => Ok(Some(read_text_file(file, cwd)?)),
  }
}

fn read_text_file(file: &str, cwd: Option<&str>) -> std::io::Result<String> {
  let path = Path::new(file);
  let resolved = if path.is_absolute() {
    path.to_path_buf()
  } else {
    let base = match cwd {
      Some(c) => PathBuf::from(c),
      None => env::current_dir()?,
    };
    base.join(path)
  };
  fs::read_to_string(resolved)
}

fn failed_before_spawn(
  input: &RunExecutableInput,
  args: &[String],
  stdin: Option<&str>,
  started_instant: Instant,
  code: &str,
  message: &str,
  queue_metrics: Option<&ExecutionQueueMetrics>,
) -> RunExecutableResult {
  let timing_ms = started_instant.elapsed().as_millis() as u64;
  let empty_attempt = SpawnAttempt {
    stdout: Vec::new(),
    stderr: Vec::new(),
    exit_code: None,
    signal: None,
    timed_out: false,
    cancelled: false,
    spawn_error: None,
    stdin_error: None,
  };
  RunExecutableResult {
    ok: false,
    tool: input.tool.clone(),
    timing_ms,
    metrics: build_run_metrics(
      input,
      args,
      stdin,
      &empty_attempt,
      timing_ms,
      queue_metrics,
      false,
    ),
    stdout: None,
    stderr: None,
    error: Some(RunError {
      code: code.to_string(),
      message: message.to_string(),
    }),
  }
}

fn cancelled_result(
  input: &RunExecutableInput,
  args: &[String],
  stdin: Option<&str>,
  started_instant: Instant,
  queue_metrics: Option<&ExecutionQueueMetrics>,
  stdout: Vec<u8>,
  stderr: Vec<u8>,
) -> RunExecutableResult {
  let timing_ms = started_instant.elapsed().as_millis() as u64;
  let attempt = SpawnAttempt {
    stdout,
    stderr,
    exit_code: None,
    signal: None,
    timed_out: false,
    cancelled: true,
    spawn_error: None,
    stdin_error: None,
  };
  RunExecutableResult {
    ok: false,
    tool: input.tool.clone(),
    timing_ms,
    metrics: build_run_metrics(input, args, stdin, &attempt, timing_ms, queue_metrics, true),
    stdout: None,
    stderr: None,
    error: Some(RunError {
      code: "Cancelled".to_string(),
      message: "Operation was cancelled.".to_string(),
    }),
  }
}

fn build_run_metrics(
  input: &RunExecutableInput,
  args: &[String],
  stdin: Option<&str>,
  attempt: &SpawnAttempt,
  duration_ms: u64,
  queue_metrics: Option<&ExecutionQueueMetrics>,
  cancelled: bool,
) -> RunExecutableMetrics {
  let args_json = serde_json::to_string(args).unwrap_or_else(|_| "[]".to_string());
  let arg_shape: Vec<String> = args
    .iter()
    .enumerate()
    .map(|(i, arg)| shape_arg(args, arg, i))
    .collect();
  let cwd_hash = input.cwd.as_deref().map(|c| {
    let resolved = if Path::new(c).is_absolute() {
      PathBuf::from(c)
    } else {
      env::current_dir()
        .map(|d| d.join(c))
        .unwrap_or_else(|_| PathBuf::from(c))
    };
    short_hash(&resolved.to_string_lossy())
  });
  let first_arg = args.first().map(String::as_str).unwrap_or("");

  RunExecutableMetrics {
    child_tool: normalize_tool_name(&input.tool),
    duration_ms,
    exit_code: attempt.exit_code,
    signal: attempt.signal.clone(),
    timed_out: attempt.timed_out,
    cancelled: if cancelled { Some(true) } else { None },
    stdout_bytes: attempt.stdout.len(),
    stderr_bytes: attempt.stderr.len(),
    stdin_bytes: stdin.map(str::len).unwrap_or(0),
    arg_count: args.len(),
    arg_hash: short_hash(&args_json),
    arg_shape,
    cwd_hash,
    queue_limit: queue_metrics.map(|m| m.queue_limit),
    queue_wait_ms: queue_metrics.map(|m| m.queue_wait_ms),
    queue_depth_at_enqueue: queue_metrics.map(|m| m.queue_depth_at_enqueue),
    queue_active_at_enqueue: queue_metrics.map(|m| m.queue_active_at_enqueue),
    queue_active_at_start: queue_metrics.map(|m| m.queue_active_at_start),
    semantic: Some(GenericCommandMetrics {
      kind: "generic.command".to_string(),
      command_hash: short_hash(first_arg),
      command_length: first_arg.len(),
    }),
  }
}

fn shape_arg(args: &[String], arg: &str, index: usize) -> String {
  if index == 0 {
    return if arg.starts_with('-') {
      "flag".to_string()
    } else {
      "command".to_string()
    };
  }
  if arg.starts_with("--") {
    return format!("flag:{arg}");
  }
  if index > 0 && args[index - 1].starts_with('-') {
    return "flag-value".to_string();
  }
  "value".to_string()
}

fn normalize_tool_name(tool: &str) -> String {
  let last = tool.rsplit(['\\', '/']).next().unwrap_or(tool);
  let lower = last.to_ascii_lowercase();
  for ext in [".cmd", ".exe", ".bat", ".js"] {
    if lower.ends_with(ext) {
      return last[..last.len() - ext.len()].to_string();
    }
  }
  last.to_string()
}

fn short_hash(value: &str) -> String {
  let mut hasher = Sha256::new();
  hasher.update(value.as_bytes());
  let digest = hasher.finalize();
  let mut out = String::with_capacity(16);
  for byte in &digest[..8] {
    use std::fmt::Write;
    let _ = write!(&mut out, "{byte:02x}");
  }
  out
}

/// Zero-dependency UTC ISO-8601 timestamp (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
pub fn now_iso8601_utc() -> String {
  let duration = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .unwrap_or_default();
  let total_secs = duration.as_secs() as i64;
  let millis = duration.subsec_millis();
  let days = total_secs.div_euclid(86_400);
  let secs_of_day = total_secs.rem_euclid(86_400);
  let hour = secs_of_day / 3_600;
  let minute = (secs_of_day % 3_600) / 60;
  let second = secs_of_day % 60;

  // Howard Hinnant civil_from_days algorithm.
  let z = days + 719_468;
  let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
  let doe = (z - era * 146_097) as u64;
  let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
  let y = yoe as i64 + era * 400;
  let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
  let mp = (5 * doy + 2) / 153;
  let day = doy - (153 * mp + 2) / 5 + 1;
  let month = if mp < 10 { mp + 3 } else { mp - 9 };
  let year = if month <= 2 { y + 1 } else { y };

  format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn denies_shells_before_spawn() {
    let result = run_executable(
      &RunExecutableInput {
        tool: "powershell.exe".to_string(),
        args: vec![FileOrTextValue::Text("-Command".to_string())],
        ..Default::default()
      },
      StartExecutableRunOptions::default(),
    )
    .expect("run");

    assert!(!result.ok);
    assert_eq!(result.error.expect("error").code, "DeniedShell");
  }

  #[test]
  fn runs_real_executable_with_inline_stdout_and_metrics() {
    let tool = if cfg!(windows) { "where.exe" } else { "echo" };
    let arg = if cfg!(windows) { "where.exe" } else { "hello" };
    let result = run_executable(
      &RunExecutableInput {
        tool: tool.to_string(),
        args: vec![FileOrTextValue::Text(arg.to_string())],
        ..Default::default()
      },
      StartExecutableRunOptions::default(),
    )
    .expect("run");

    assert!(result.ok, "unexpected error: {:?}", result.error);
    assert_eq!(result.metrics.exit_code, Some(0));
    assert!(result.metrics.stdout_bytes > 0);
    assert_eq!(result.metrics.arg_hash.len(), 16);
  }

  #[test]
  fn detects_python_utf8_injection_rules() {
    assert!(is_python_interpreter("python"));
    assert!(is_python_interpreter("python3.12.exe"));
    assert!(!is_python_interpreter("pytest"));

    assert!(!leading_options_request_utf8_mode(&[
      "-c".to_string(),
      "-X utf8".to_string()
    ]));
    assert!(leading_options_request_utf8_mode(&[
      "-X".to_string(),
      "utf8".to_string(),
      "-c".to_string(),
      "print(1)".to_string()
    ]));
    assert!(leading_options_request_utf8_mode(&[
      "-Xutf8=1".to_string(),
      "script.py".to_string()
    ]));
  }

  #[cfg(windows)]
  #[test]
  fn cancel_ends_grandchildren_that_hold_the_output_pipe() {
    let dir = env::temp_dir().join(format!("atrium-cancel-tree-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("create dir");
    let script = dir.join("tree.cmd");
    fs::write(&script, "@ping -n 60 127.0.0.1\r\n").expect("write script");
    let running = start_executable_run(
      &RunExecutableInput {
        tool: script.to_string_lossy().into_owned(),
        ..Default::default()
      },
      StartExecutableRunOptions::default(),
    )
    .expect("start");

    let deadline = Instant::now() + Duration::from_secs(10);
    while running.progress().stdout_bytes == 0 && Instant::now() < deadline {
      thread::sleep(Duration::from_millis(5));
    }
    assert!(running.progress().stdout_bytes > 0, "ping did not start");

    running.cancel();
    // The run can only finish after ping, the grandchild, closes the inherited stdout pipe.
    let result = running
      .try_result()
      .expect("cancel must end the whole process tree");
    assert_eq!(result.metrics.cancelled, Some(true));
    let _ = fs::remove_dir_all(&dir);
  }

  #[test]
  fn current_process_is_reported_alive() {
    assert!(is_process_alive(std::process::id()));
    assert!(!is_process_alive(0));
  }
}
