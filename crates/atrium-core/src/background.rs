use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::artifacts::OutputValue;
use crate::runner::{
  is_process_alive, now_iso8601_utc, start_executable_run, RunError, RunExecutableInput,
  RunExecutableResult, RunningExecutable, RunningExecutableProgress, StartExecutableRunOptions,
};
use crate::temp_paths::atrium_temp_dir;

/// Last-resort stop for a hung program, which otherwise keeps its execution queue slot.
/// Marcus Markiewicz chose 24 hours so that jobs longer than the earlier 4 hours can finish.
pub const DEFAULT_LONG_RUNNING_TIMEOUT_MS: u64 = 86_400_000;
pub const DEFAULT_REQUEST_SAFE_RESPONSE_BUDGET_MS: u64 = 10_000;
pub const DEFAULT_WAIT_TIMEOUT_MS: u64 = DEFAULT_REQUEST_SAFE_RESPONSE_BUDGET_MS;

pub fn resolve_request_safe_budget_ms(override_ms: Option<u64>) -> u64 {
  override_ms.unwrap_or(DEFAULT_REQUEST_SAFE_RESPONSE_BUDGET_MS)
}

pub fn with_long_running_default(mut input: RunExecutableInput) -> RunExecutableInput {
  if input.timeout_ms.is_none() {
    input.timeout_ms = Some(DEFAULT_LONG_RUNNING_TIMEOUT_MS);
  }
  input
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OperationNextCheckArgs {
  pub operation_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OperationNextCheck {
  pub tool: String,
  pub arguments: OperationNextCheckArgs,
  pub call_in_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundRunHandle {
  pub ok: bool,
  pub status: String,
  pub operation_id: String,
  pub result_path: String,
  pub started_at: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub child_pid: Option<u32>,
  pub next_check: OperationNextCheck,
  pub message: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub stdout_bytes: Option<usize>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub stderr_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundRunSnapshot {
  pub ok: bool,
  pub status: String,
  pub operation_id: String,
  pub result_path: String,
  pub started_at: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub completed_at: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub owner_pid: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub child_pid: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub result: Option<Value>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub error: Option<RunError>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub next_check: Option<OperationNextCheck>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub message: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub stdout: Option<OutputValue>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub stderr: Option<OutputValue>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub stdout_bytes: Option<usize>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub stderr_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundRunWaitContinue {
  pub ok: bool,
  pub status: String,
  pub operation_id: String,
  pub result_path: String,
  pub started_at: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub child_pid: Option<u32>,
  pub next_wait_after_ms: u64,
  pub must_reissue_wait: bool,
  pub next_check: OperationNextCheck,
  pub message: String,
  pub stdout_bytes: usize,
  pub stderr_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum BackgroundRunWaitResult {
  Snapshot(Box<BackgroundRunSnapshot>),
  Continue(Box<BackgroundRunWaitContinue>),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundRunCancelResult {
  pub ok: bool,
  pub status: String,
  pub cancelled: bool,
  pub operation_id: String,
  pub result_path: String,
  pub started_at: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub completed_at: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub already_terminal: Option<bool>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub owner_pid: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub child_pid: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub message: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub error: Option<RunError>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum RunOrBackgroundResult {
  Completed(Box<RunExecutableResult>),
  Background(Box<BackgroundRunHandle>),
}

struct RecordState {
  status: String,
  completed_at: Option<String>,
  child_pid: Option<u32>,
  result: Option<Value>,
  stdout: Option<OutputValue>,
  stderr: Option<OutputValue>,
  error: Option<RunError>,
  progress: RunningExecutableProgress,
}

struct BackgroundRunRecord {
  operation_id: String,
  result_path: String,
  started_at: String,
  owner_pid: u32,
  running: RunningExecutable,
  state: Mutex<RecordState>,
  condvar: Condvar,
}

fn runs_registry() -> &'static Mutex<HashMap<String, Arc<BackgroundRunRecord>>> {
  static REGISTRY: OnceLock<Mutex<HashMap<String, Arc<BackgroundRunRecord>>>> = OnceLock::new();
  REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Fast path: run executable synchronously up to `request_safe_budget_ms`, handing off to a
/// durable background run ONLY if it exceeds the budget (zero disk I/O for fast commands).
pub fn run_executable_with_handoff(
  input: &RunExecutableInput,
  request_safe_budget_ms: Option<u64>,
  options: StartExecutableRunOptions,
) -> std::io::Result<RunOrBackgroundResult> {
  let effective_input = with_long_running_default(input.clone());
  let running = start_executable_run(&effective_input, options)?;
  let budget_ms = resolve_request_safe_budget_ms(request_safe_budget_ms);

  if let Some(completed) = running.wait_timeout(Duration::from_millis(budget_ms)) {
    return Ok(RunOrBackgroundResult::Completed(Box::new(completed)));
  }

  let handle = adopt_background_run(running)?;
  Ok(RunOrBackgroundResult::Background(Box::new(handle)))
}

/// Runs a search closure with the same fixed request-safe handoff budget as `run`.
/// Fast searches (< budget) complete inline with zero disk I/O. Long searches hand off
/// to a durable `operationId` + `result.json` compatible with `operation-wait`.
pub fn run_search_with_handoff<F>(request_safe_budget_ms: u64, task: F) -> Value
where
  F: FnOnce() -> Value + Send + 'static,
{
  let started_at = now_iso8601_utc();
  let pair: Arc<(Mutex<Option<Value>>, Condvar)> = Arc::new((Mutex::new(None), Condvar::new()));
  let result_path_slot: Arc<Mutex<Option<(String, String)>>> = Arc::new(Mutex::new(None));

  let bg_pair = Arc::clone(&pair);
  let bg_slot = Arc::clone(&result_path_slot);
  let bg_started_at = started_at.clone();

  thread::spawn(move || {
    let value = task();
    let completed_at = now_iso8601_utc();

    let adopted = bg_slot.lock().ok().and_then(|g| g.clone());
    if let Some((operation_id, result_path)) = adopted {
      let ok = value.get("ok").and_then(|v| v.as_bool()).unwrap_or(true);
      let status = if ok { "completed" } else { "failed" };
      let snapshot = BackgroundRunSnapshot {
        ok,
        status: status.to_string(),
        operation_id,
        result_path: result_path.clone(),
        started_at: bg_started_at,
        completed_at: Some(completed_at),
        owner_pid: Some(std::process::id()),
        child_pid: None,
        result: Some(value.clone()),
        error: None,
        next_check: None,
        message: None,
        stdout: None,
        stderr: None,
        stdout_bytes: None,
        stderr_bytes: None,
      };
      let _ = persist_snapshot_at_path(&result_path, &snapshot);
    }

    let (lock, cvar) = &*bg_pair;
    if let Ok(mut guard) = lock.lock() {
      *guard = Some(value);
      cvar.notify_all();
    }
  });

  let (lock, cvar) = &*pair;
  let deadline = Instant::now() + Duration::from_millis(request_safe_budget_ms);
  let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
  while guard.is_none() {
    let now = Instant::now();
    if now >= deadline {
      break;
    }
    let (next, timeout) = cvar
      .wait_timeout(guard, deadline - now)
      .unwrap_or_else(|e| e.into_inner());
    guard = next;
    if timeout.timed_out() {
      break;
    }
  }
  if let Some(done) = guard.take() {
    return done;
  }

  let operation_id = create_operation_id();
  let dir = atrium_temp_dir(&["background-runs", &operation_id]);
  let _ = fs::create_dir_all(&dir);
  let result_path = dir.join("result.json").to_string_lossy().into_owned();
  if let Ok(mut slot) = result_path_slot.lock() {
    *slot = Some((operation_id.clone(), result_path.clone()));
  }
  let initial_snapshot = BackgroundRunSnapshot {
    ok: true,
    status: "running".to_string(),
    operation_id: operation_id.clone(),
    result_path: result_path.clone(),
    started_at: started_at.clone(),
    completed_at: None,
    owner_pid: Some(std::process::id()),
    child_pid: None,
    result: None,
    error: None,
    next_check: Some(OperationNextCheck {
      tool: "operation-wait".to_string(),
      arguments: OperationNextCheckArgs {
        operation_id: operation_id.clone(),
      },
      call_in_ms: 0,
    }),
    message: Some("Search is still running in the background. Call operation-wait with this operationId until terminal.".to_string()),
    stdout: None,
    stderr: None,
    stdout_bytes: None,
    stderr_bytes: None,
  };
  let _ = persist_snapshot_at_path(&result_path, &initial_snapshot);
  drop(guard);

  let handle = BackgroundRunHandle {
    ok: true,
    status: "running".to_string(),
    operation_id: operation_id.clone(),
    result_path,
    started_at,
    child_pid: None,
    next_check: OperationNextCheck {
      tool: "operation-wait".to_string(),
      arguments: OperationNextCheckArgs { operation_id },
      call_in_ms: 0,
    },
    message: "Search is still running in the background. Call operation-wait with this operationId until terminal.".to_string(),
    stdout_bytes: None,
    stderr_bytes: None,
  };
  serde_json::to_value(handle).unwrap_or_else(|_| serde_json::json!({ "ok": false }))
}

pub fn adopt_background_run(running: RunningExecutable) -> std::io::Result<BackgroundRunHandle> {
  let operation_id = create_operation_id();
  let dir = atrium_temp_dir(&["background-runs", &operation_id]);
  fs::create_dir_all(&dir)?;
  let result_path = dir.join("result.json").to_string_lossy().into_owned();

  // Give the newly spawned child up to 200ms to populate its PID.
  let pid_deadline = Instant::now() + Duration::from_millis(200);
  let mut child_pid = running.pid();
  while child_pid.is_none() && !running.is_finished() && Instant::now() < pid_deadline {
    thread::sleep(Duration::from_millis(2));
    child_pid = running.pid();
  }

  let progress = running.progress();
  let record = Arc::new(BackgroundRunRecord {
    operation_id: operation_id.clone(),
    result_path: result_path.clone(),
    started_at: running.started_at.clone(),
    owner_pid: std::process::id(),
    running: running.clone(),
    state: Mutex::new(RecordState {
      status: "running".to_string(),
      completed_at: None,
      child_pid,
      result: None,
      stdout: None,
      stderr: None,
      error: None,
      progress,
    }),
    condvar: Condvar::new(),
  });

  {
    let mut reg = runs_registry().lock().unwrap_or_else(|e| e.into_inner());
    reg.insert(operation_id.clone(), Arc::clone(&record));
  }

  let initial_snapshot = to_snapshot(&record);
  persist_snapshot_at_path(&record.result_path, &initial_snapshot)?;

  // Spawn background monitor thread to await completion or external cancel.json.
  let record_bg = Arc::clone(&record);
  let cancel_path = dir.join("cancel.json");
  thread::spawn(move || {
    monitor_background_record(&record_bg, &cancel_path);
  });

  Ok(to_handle(&record))
}

fn monitor_background_record(record: &Arc<BackgroundRunRecord>, cancel_path: &Path) {
  loop {
    if let Some(finished) = record.running.wait_timeout(Duration::from_millis(50)) {
      let mut st = record.state.lock().unwrap_or_else(|e| e.into_inner());
      if st.status != "cancelled" {
        st.progress = record.running.progress();
        st.child_pid = record.running.pid().or(st.child_pid);
        st.stdout = finished.stdout.clone();
        st.stderr = finished.stderr.clone();
        st.result = serde_json::to_value(&finished).ok();
        st.status = "completed".to_string();
        st.completed_at = Some(now_iso8601_utc());
      }
      drop(st);
      let snap = to_snapshot(record);
      let _ = persist_snapshot_at_path(&record.result_path, &snap);
      record.condvar.notify_all();
      return;
    }

    // Check if already cancelled in-memory or requested via cross-process cancel.json.
    {
      let st = record.state.lock().unwrap_or_else(|e| e.into_inner());
      if st.status != "running" {
        return;
      }
    }
    if cancel_path.exists() {
      let _ = cancel_background_run(&record.operation_id);
      return;
    }
  }
}

pub fn get_background_run(operation_id: &str) -> BackgroundRunSnapshot {
  if !is_safe_operation_id(operation_id) {
    return unknown_run(
      operation_id,
      "",
      "Operation id must be a single safe path segment.",
    );
  }

  let record_opt = runs_registry()
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .get(operation_id)
    .cloned();

  if let Some(record) = record_opt {
    sync_record_progress(&record);
    return to_snapshot(&record);
  }

  let persisted = read_available_persisted_snapshot(operation_id);
  if persisted.status == "running" {
    return reconcile_abandoned_run(operation_id, persisted);
  }
  persisted
}

pub fn wait_for_background_run(
  operation_id: &str,
  request_safe_wait_ms: Option<u64>,
) -> BackgroundRunWaitResult {
  if !is_safe_operation_id(operation_id) {
    return BackgroundRunWaitResult::Snapshot(Box::new(unknown_run(
      operation_id,
      "",
      "Operation id must be a single safe path segment.",
    )));
  }

  let wait_ms = request_safe_wait_ms
    .unwrap_or(DEFAULT_WAIT_TIMEOUT_MS)
    .min(DEFAULT_WAIT_TIMEOUT_MS);

  let record_opt = runs_registry()
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .get(operation_id)
    .cloned();

  if let Some(record) = record_opt {
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    let mut st = record.state.lock().unwrap_or_else(|e| e.into_inner());
    loop {
      if st.status != "running" {
        drop(st);
        sync_record_progress(&record);
        return BackgroundRunWaitResult::Snapshot(Box::new(to_snapshot(&record)));
      }
      let now = Instant::now();
      if now >= deadline {
        drop(st);
        sync_record_progress(&record);
        return BackgroundRunWaitResult::Continue(Box::new(to_continue(&to_snapshot(&record))));
      }
      let (next_st, _) = record
        .condvar
        .wait_timeout(st, deadline - now)
        .unwrap_or_else(|e| e.into_inner());
      st = next_st;
    }
  }

  // Persisted cross-process wait loop (bounded polling at 25ms intervals).
  let initial = read_available_persisted_snapshot(operation_id);
  let reconciled = if initial.status == "running" {
    reconcile_abandoned_run(operation_id, initial)
  } else {
    initial
  };
  if reconciled.status != "running" {
    return BackgroundRunWaitResult::Snapshot(Box::new(reconciled));
  }

  let deadline = Instant::now() + Duration::from_millis(wait_ms);
  let mut latest = reconciled;
  while Instant::now() < deadline {
    thread::sleep(Duration::from_millis(25));
    let next = read_available_persisted_snapshot(operation_id);
    if next.error.as_ref().is_some_and(|e| e.code == "UnknownRun") {
      continue;
    }
    latest = if next.status == "running" {
      reconcile_abandoned_run(operation_id, next)
    } else {
      next
    };
    if latest.status != "running" {
      return BackgroundRunWaitResult::Snapshot(Box::new(latest));
    }
  }

  if latest.status == "running" {
    BackgroundRunWaitResult::Continue(Box::new(to_continue(&latest)))
  } else {
    BackgroundRunWaitResult::Snapshot(Box::new(latest))
  }
}

pub fn cancel_background_run(operation_id: &str) -> BackgroundRunCancelResult {
  if !is_safe_operation_id(operation_id) {
    return BackgroundRunCancelResult {
      ok: false,
      status: "failed".to_string(),
      cancelled: false,
      operation_id: operation_id.to_string(),
      result_path: String::new(),
      started_at: String::new(),
      completed_at: None,
      already_terminal: None,
      owner_pid: None,
      child_pid: None,
      message: None,
      error: Some(RunError {
        code: "UnknownRun".to_string(),
        message: "Operation id must be a single safe path segment.".to_string(),
      }),
    };
  }

  let record_opt = runs_registry()
    .lock()
    .unwrap_or_else(|e| e.into_inner())
    .get(operation_id)
    .cloned();

  if let Some(record) = record_opt {
    sync_record_progress(&record);
    {
      let mut st = record.state.lock().unwrap_or_else(|e| e.into_inner());
      if st.status != "running" {
        let snap = snapshot_from_locked(&record, &st);
        return terminal_cancel_result(&snap);
      }
      st.status = "cancelled".to_string();
    }
    record.condvar.notify_all();
    record.running.cancel();

    let completed_at = now_iso8601_utc();
    let child_pid = record.running.pid();
    {
      let mut st = record.state.lock().unwrap_or_else(|e| e.into_inner());
      st.progress = record.running.progress();
      st.child_pid = child_pid.or(st.child_pid);
      st.completed_at = Some(completed_at.clone());
      st.error = Some(RunError {
        code: "Cancelled".to_string(),
        message: "Operation was cancelled.".to_string(),
      });
    }
    let snap = to_snapshot(&record);
    let _ = persist_snapshot_at_path(&record.result_path, &snap);
    record.condvar.notify_all();

    return BackgroundRunCancelResult {
      ok: true,
      status: "cancelled".to_string(),
      cancelled: true,
      operation_id: record.operation_id.clone(),
      result_path: record.result_path.clone(),
      started_at: record.started_at.clone(),
      completed_at: Some(completed_at),
      already_terminal: None,
      owner_pid: Some(record.owner_pid),
      child_pid: snap.child_pid,
      message: Some("Operation cancelled.".to_string()),
      error: None,
    };
  }

  // Cross-process cancel via cancel.json protocol.
  let persisted = read_available_persisted_snapshot(operation_id);
  if persisted
    .error
    .as_ref()
    .is_some_and(|e| e.code == "UnknownRun")
  {
    return BackgroundRunCancelResult {
      ok: false,
      status: "failed".to_string(),
      cancelled: false,
      operation_id: operation_id.to_string(),
      result_path: persisted.result_path,
      started_at: persisted.started_at,
      completed_at: None,
      already_terminal: None,
      owner_pid: None,
      child_pid: None,
      message: None,
      error: persisted.error,
    };
  }

  if persisted.status != "running" {
    return terminal_cancel_result(&persisted);
  }

  let Some(owner_pid) = persisted.owner_pid else {
    return BackgroundRunCancelResult {
      ok: false,
      status: "failed".to_string(),
      cancelled: false,
      operation_id: operation_id.to_string(),
      result_path: persisted.result_path,
      started_at: persisted.started_at,
      completed_at: None,
      already_terminal: None,
      owner_pid: None,
      child_pid: persisted.child_pid,
      message: None,
      error: Some(RunError {
        code: "CancelNotAcknowledged".to_string(),
        message: "The owner process could not be verified.".to_string(),
      }),
    };
  };

  if !is_process_alive(owner_pid) {
    let reconciled = reconcile_abandoned_run(operation_id, persisted);
    return BackgroundRunCancelResult {
      ok: false,
      status: "failed".to_string(),
      cancelled: false,
      operation_id: operation_id.to_string(),
      result_path: reconciled.result_path,
      started_at: reconciled.started_at,
      completed_at: reconciled.completed_at,
      already_terminal: None,
      owner_pid: reconciled.owner_pid.or(Some(owner_pid)),
      child_pid: reconciled.child_pid,
      message: None,
      error: reconciled.error.or_else(|| {
        Some(RunError {
          code: "OwnerProcessExited".to_string(),
          message: format!("Owner process {owner_pid} exited before the background run completed."),
        })
      }),
    };
  }

  let _ = write_cancel_json(&persisted);
  let deadline = Instant::now() + Duration::from_secs(5);
  while Instant::now() < deadline {
    thread::sleep(Duration::from_millis(25));
    let latest = read_available_persisted_snapshot(operation_id);
    if latest.status == "cancelled" {
      return BackgroundRunCancelResult {
        ok: true,
        status: "cancelled".to_string(),
        cancelled: true,
        operation_id: operation_id.to_string(),
        result_path: latest.result_path,
        started_at: latest.started_at,
        completed_at: latest.completed_at,
        already_terminal: None,
        owner_pid: latest.owner_pid,
        child_pid: latest.child_pid,
        message: Some("Operation cancelled.".to_string()),
        error: None,
      };
    }
    if latest.status == "completed" || latest.status == "failed" {
      return terminal_cancel_result(&latest);
    }
  }

  let latest = read_available_persisted_snapshot(operation_id);
  BackgroundRunCancelResult {
    ok: false,
    status: "failed".to_string(),
    cancelled: false,
    operation_id: operation_id.to_string(),
    result_path: latest.result_path,
    started_at: latest.started_at,
    completed_at: latest.completed_at,
    already_terminal: None,
    owner_pid: latest.owner_pid,
    child_pid: latest.child_pid,
    message: None,
    error: Some(RunError {
      code: "CancelNotAcknowledged".to_string(),
      message: "The operation cancellation was not acknowledged within 5000ms.".to_string(),
    }),
  }
}

pub fn reconcile_abandoned_run(
  operation_id: &str,
  snapshot: BackgroundRunSnapshot,
) -> BackgroundRunSnapshot {
  if snapshot.status != "running" {
    return snapshot;
  }
  let Some(owner_pid) = snapshot.owner_pid else {
    return snapshot;
  };
  if is_process_alive(owner_pid) {
    return snapshot;
  }

  let refreshed = read_available_persisted_snapshot(operation_id);
  if refreshed.status != "running" || refreshed.owner_pid != Some(owner_pid) {
    return refreshed;
  }

  let child_liveness = match refreshed.child_pid {
    Some(cpid) if is_process_alive(cpid) => format!(" Child process {cpid} is still alive."),
    Some(cpid) => format!(" Child process {cpid} is no longer alive."),
    None => String::new(),
  };

  let failed = BackgroundRunSnapshot {
    ok: false,
    status: "failed".to_string(),
    operation_id: operation_id.to_string(),
    result_path: refreshed.result_path.clone(),
    started_at: refreshed.started_at,
    completed_at: Some(now_iso8601_utc()),
    owner_pid: Some(owner_pid),
    child_pid: refreshed.child_pid,
    result: None,
    error: Some(RunError {
      code: "OwnerProcessExited".to_string(),
      message: format!(
        "Owner process {owner_pid} exited before the background run completed.{child_liveness}"
      ),
    }),
    next_check: None,
    message: None,
    stdout: None,
    stderr: None,
    stdout_bytes: None,
    stderr_bytes: None,
  };
  let _ = persist_snapshot_at_path(&refreshed.result_path, &failed);
  failed
}

fn sync_record_progress(record: &BackgroundRunRecord) {
  let mut st = record.state.lock().unwrap_or_else(|e| e.into_inner());
  st.progress = record.running.progress();
  if let Some(pid) = record.running.pid() {
    st.child_pid = Some(pid);
  }
}

fn to_handle(record: &BackgroundRunRecord) -> BackgroundRunHandle {
  let st = record.state.lock().unwrap_or_else(|e| e.into_inner());
  BackgroundRunHandle {
    ok: true,
    status: "running".to_string(),
    operation_id: record.operation_id.clone(),
    result_path: record.result_path.clone(),
    started_at: record.started_at.clone(),
    child_pid: st.child_pid,
    next_check: make_next_check(&record.operation_id),
    message: running_message().to_string(),
    stdout_bytes: Some(st.progress.stdout_bytes),
    stderr_bytes: Some(st.progress.stderr_bytes),
  }
}

fn to_snapshot(record: &BackgroundRunRecord) -> BackgroundRunSnapshot {
  let st = record.state.lock().unwrap_or_else(|e| e.into_inner());
  snapshot_from_locked(record, &st)
}

fn snapshot_from_locked(record: &BackgroundRunRecord, st: &RecordState) -> BackgroundRunSnapshot {
  let is_running = st.status == "running";
  BackgroundRunSnapshot {
    ok: is_running || st.status == "completed",
    status: st.status.clone(),
    operation_id: record.operation_id.clone(),
    result_path: record.result_path.clone(),
    started_at: record.started_at.clone(),
    completed_at: st.completed_at.clone(),
    owner_pid: Some(record.owner_pid),
    child_pid: st.child_pid,
    result: st.result.clone(),
    error: st.error.clone(),
    next_check: if is_running {
      Some(make_next_check(&record.operation_id))
    } else {
      None
    },
    message: if is_running {
      Some(running_message().to_string())
    } else {
      None
    },
    stdout: if is_running { None } else { st.stdout.clone() },
    stderr: if is_running { None } else { st.stderr.clone() },
    stdout_bytes: if is_running {
      Some(st.progress.stdout_bytes)
    } else {
      None
    },
    stderr_bytes: if is_running {
      Some(st.progress.stderr_bytes)
    } else {
      None
    },
  }
}

fn to_continue(snapshot: &BackgroundRunSnapshot) -> BackgroundRunWaitContinue {
  BackgroundRunWaitContinue {
    ok: true,
    status: "continue".to_string(),
    operation_id: snapshot.operation_id.clone(),
    result_path: snapshot.result_path.clone(),
    started_at: snapshot.started_at.clone(),
    child_pid: snapshot.child_pid,
    next_wait_after_ms: 0,
    must_reissue_wait: true,
    next_check: make_next_check(&snapshot.operation_id),
    message: running_message().to_string(),
    stdout_bytes: snapshot.stdout_bytes.unwrap_or(0),
    stderr_bytes: snapshot.stderr_bytes.unwrap_or(0),
  }
}

fn make_next_check(operation_id: &str) -> OperationNextCheck {
  OperationNextCheck {
    tool: "atrium.operation-wait".to_string(),
    arguments: OperationNextCheckArgs {
      operation_id: operation_id.to_string(),
    },
    call_in_ms: 0,
  }
}

fn running_message() -> &'static str {
  "Still running. Call atrium.operation-wait with this operationId. Repeat until status is completed, failed, or cancelled."
}

fn terminal_cancel_result(snapshot: &BackgroundRunSnapshot) -> BackgroundRunCancelResult {
  let message = match snapshot.status.as_str() {
    "cancelled" => "Operation already cancelled.",
    "completed" => "Operation already completed.",
    _ => "Operation already failed.",
  };
  BackgroundRunCancelResult {
    ok: true,
    status: snapshot.status.clone(),
    cancelled: false,
    already_terminal: Some(true),
    operation_id: snapshot.operation_id.clone(),
    result_path: snapshot.result_path.clone(),
    started_at: snapshot.started_at.clone(),
    completed_at: snapshot.completed_at.clone(),
    owner_pid: snapshot.owner_pid,
    child_pid: snapshot.child_pid,
    message: Some(message.to_string()),
    error: snapshot.error.clone(),
  }
}

fn read_available_persisted_snapshot(operation_id: &str) -> BackgroundRunSnapshot {
  let deadline = Instant::now() + Duration::from_millis(100);
  let mut snap = read_persisted_snapshot(operation_id);
  if !snap.error.as_ref().is_some_and(|e| e.code == "UnknownRun") {
    return snap;
  }
  let dir = atrium_temp_dir(&["background-runs", operation_id]);
  if !dir.exists() {
    return snap;
  }
  while snap.error.as_ref().is_some_and(|e| e.code == "UnknownRun") && Instant::now() < deadline {
    thread::sleep(Duration::from_millis(5));
    snap = read_persisted_snapshot(operation_id);
  }
  snap
}

fn read_persisted_snapshot(operation_id: &str) -> BackgroundRunSnapshot {
  let result_path = atrium_temp_dir(&["background-runs", operation_id]).join("result.json");
  let result_path_str = result_path.to_string_lossy().into_owned();
  match read_snapshot_file(&result_path) {
    Ok(snap) => snap,
    Err(err) => {
      let prev_path = PathBuf::from(format!("{result_path_str}.previous"));
      if prev_path.exists() {
        if let Ok(snap) = read_snapshot_file(&prev_path) {
          return snap;
        }
      }
      unknown_run(operation_id, &result_path_str, &err)
    }
  }
}

fn read_snapshot_file(path: &Path) -> Result<BackgroundRunSnapshot, String> {
  let raw = fs::read_to_string(path).map_err(|e| e.to_string())?;
  let mut snap: BackgroundRunSnapshot = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
  if snap.status == "running" {
    snap.next_check = Some(make_next_check(&snap.operation_id));
    snap.message = Some(running_message().to_string());
  }
  Ok(snap)
}

fn persist_snapshot_at_path(
  result_path: &str,
  snapshot: &BackgroundRunSnapshot,
) -> std::io::Result<()> {
  let tmp_path = format!("{result_path}.{}.tmp", Uuid::new_v4());
  let serialized = serde_json::to_string(snapshot)
    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
  fs::write(&tmp_path, format!("{serialized}\n"))?;

  for attempt in 1..=5u64 {
    match fs::rename(&tmp_path, result_path) {
      Ok(()) => return Ok(()),
      Err(err) => {
        if attempt == 5 {
          let _ = fs::remove_file(&tmp_path);
          return Err(err);
        }
        thread::sleep(Duration::from_millis(attempt * 2));
      }
    }
  }
  let _ = fs::remove_file(&tmp_path);
  Ok(())
}

fn write_cancel_json(snapshot: &BackgroundRunSnapshot) -> std::io::Result<()> {
  let dir = Path::new(&snapshot.result_path)
    .parent()
    .unwrap_or_else(|| Path::new("."));
  fs::create_dir_all(dir)?;
  let cancel_path = dir.join("cancel.json");
  let tmp_path = dir.join(format!("cancel.json.{}.tmp", Uuid::new_v4()));
  let payload = serde_json::json!({
    "operationId": snapshot.operation_id,
    "ownerPid": snapshot.owner_pid,
    "requestedAt": now_iso8601_utc(),
    "childPid": snapshot.child_pid,
  });
  fs::write(&tmp_path, format!("{payload}\n"))?;
  if fs::rename(&tmp_path, &cancel_path).is_err() {
    let _ = fs::remove_file(&cancel_path);
    fs::rename(&tmp_path, &cancel_path)?;
  }
  Ok(())
}

fn unknown_run(operation_id: &str, result_path: &str, cause: &str) -> BackgroundRunSnapshot {
  BackgroundRunSnapshot {
    ok: false,
    status: "failed".to_string(),
    operation_id: operation_id.to_string(),
    result_path: result_path.to_string(),
    started_at: String::new(),
    completed_at: None,
    owner_pid: None,
    child_pid: None,
    result: None,
    error: Some(RunError {
      code: "UnknownRun".to_string(),
      message: format!("No background run found for operationId={operation_id}: {cause}"),
    }),
    next_check: None,
    message: None,
    stdout: None,
    stderr: None,
    stdout_bytes: None,
    stderr_bytes: None,
  }
}

fn create_operation_id() -> String {
  let millis = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .unwrap_or_default()
    .as_millis();
  format!("atrium-{millis:x}-{}", Uuid::new_v4())
}

pub fn is_safe_operation_id(operation_id: &str) -> bool {
  let bytes = operation_id.as_bytes();
  if bytes.is_empty() || !bytes[0].is_ascii_alphanumeric() {
    return false;
  }
  bytes
    .iter()
    .all(|&b| b.is_ascii_alphanumeric() || b == b'-')
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::runner::FileOrTextValue;

  #[test]
  fn validates_safe_operation_ids() {
    assert!(is_safe_operation_id("atrium-123-abc"));
    assert!(!is_safe_operation_id(""));
    assert!(!is_safe_operation_id("../escape"));
    assert!(!is_safe_operation_id("a/b"));
  }

  #[test]
  fn fast_command_completes_inline_without_background_handoff() {
    let tool = if cfg!(windows) { "where.exe" } else { "echo" };
    let arg = if cfg!(windows) { "where.exe" } else { "fast" };
    let res = run_executable_with_handoff(
      &RunExecutableInput {
        tool: tool.to_string(),
        args: vec![FileOrTextValue::Text(arg.to_string())],
        ..Default::default()
      },
      Some(5_000),
      StartExecutableRunOptions::default(),
    )
    .expect("handoff run");

    assert!(matches!(res, RunOrBackgroundResult::Completed(_)));
  }

  #[test]
  fn wait_and_cancel_reject_unsafe_or_unknown_ids() {
    let res = wait_for_background_run("../bad", Some(50));
    let BackgroundRunWaitResult::Snapshot(snap) = res else {
      panic!("expected snapshot failure");
    };
    assert!(!snap.ok);
    assert_eq!(snap.error.expect("error").code, "UnknownRun");

    let cancel = cancel_background_run("nonexistent-op-id-xyz");
    assert!(!cancel.ok);
    assert_eq!(cancel.error.expect("error").code, "UnknownRun");
  }
}
