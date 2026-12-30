#[cfg(windows)]
use std::process::Child;

#[cfg(unix)]
use std::process::Command;

#[cfg(unix)]
unsafe extern "C" {
  fn kill(pid: i32, sig: i32) -> i32;
  fn setpgid(pid: i32, pgid: i32) -> i32;
}

/// Configure a Unix child command to start in its own process group so tree
/// termination reaches descendants cleanly.
#[cfg(unix)]
pub fn configure_unix_process_group(cmd: &mut Command) {
  use std::os::unix::process::CommandExt;
  unsafe {
    cmd.pre_exec(|| {
      if setpgid(0, 0) != 0 {
        return Err(std::io::Error::last_os_error());
      }
      Ok(())
    });
  }
}

/// Send a POSIX signal to the negative process group id (`-pid`).
#[cfg(unix)]
pub fn signal_unix_process_group(pid: u32, sig: i32) {
  let pgid = -(pid as i32);
  unsafe {
    let _ = kill(pgid, sig);
  }
}

/// Check whether an OS process id is currently alive.
pub fn is_process_alive(pid: u32) -> bool {
  if pid == 0 {
    return false;
  }
  #[cfg(windows)]
  {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;

    unsafe extern "system" {
      fn OpenProcess(access: u32, inherit_handle: i32, process_id: u32) -> isize;
      fn GetExitCodeProcess(process: isize, exit_code: *mut u32) -> i32;
      fn CloseHandle(handle: isize) -> i32;
    }

    unsafe {
      let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
      if handle == 0 {
        return false;
      }
      let mut exit_code: u32 = 0;
      let ok = GetExitCodeProcess(handle, &mut exit_code);
      let _ = CloseHandle(handle);
      ok != 0 && exit_code == STILL_ACTIVE
    }
  }

  #[cfg(unix)]
  {
    unsafe {
      if kill(pid as i32, 0) == 0 {
        return true;
      }
      // EPERM (1) means the process exists even though we cannot signal it.
      std::io::Error::last_os_error().raw_os_error() == Some(1)
    }
  }
}

/// Block on the Windows child process handle up to `timeout_ms` so normal exit
/// wakes immediately without waiting for coarse `thread::sleep` timer ticks.
#[cfg(windows)]
pub fn wait_for_windows_child_handle(child: &Child, timeout_ms: u32) {
  use std::os::windows::io::AsRawHandle;

  unsafe extern "system" {
    fn WaitForSingleObject(handle: *mut std::ffi::c_void, milliseconds: u32) -> u32;
  }

  let handle = child.as_raw_handle();
  unsafe {
    let _ = WaitForSingleObject(handle, timeout_ms);
  }
}

/// End `root_pid` and every process that descends from it, without starting `taskkill.exe`.
///
/// Parents end before the next snapshot, so they cannot start more children that a finished scan
/// would miss. The scan repeats until a snapshot shows no new descendant. Handles stay open for
/// the whole scan because an open handle stops Windows from reusing that process id. A process
/// that is older than its recorded parent only has a reused parent id, so it is not a descendant.
#[cfg(windows)]
pub fn terminate_windows_process_tree(root_pid: u32) {
  use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

  type RawHandle = *mut std::ffi::c_void;
  const PROCESS_TERMINATE: u32 = 0x0001;
  const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
  const SYNCHRONIZE: u32 = 0x0010_0000;
  const TH32CS_SNAPPROCESS: u32 = 0x0002;
  const INVALID_HANDLE: isize = -1;
  // Upper bound only. The wait returns when the process ends. Killing a parent and child took
  // less than 20 ms in total on Windows 11.
  const EXIT_WAIT_MS: u32 = 1_000;

  #[repr(C)]
  struct ProcessEntry32W {
    size: u32,
    usage: u32,
    process_id: u32,
    default_heap_id: usize,
    module_id: u32,
    threads: u32,
    parent_process_id: u32,
    base_priority: i32,
    flags: u32,
    exe_file: [u16; 260],
  }

  unsafe extern "system" {
    fn OpenProcess(access: u32, inherit_handle: i32, process_id: u32) -> isize;
    fn TerminateProcess(process: RawHandle, exit_code: u32) -> i32;
    fn WaitForSingleObject(handle: RawHandle, milliseconds: u32) -> u32;
    fn GetProcessTimes(
      process: RawHandle,
      creation: *mut u64,
      exit: *mut u64,
      kernel: *mut u64,
      user: *mut u64,
    ) -> i32;
    fn GetSystemTimePreciseAsFileTime(time: *mut u64);
    fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> RawHandle;
    fn Process32FirstW(snapshot: RawHandle, entry: *mut ProcessEntry32W) -> i32;
    fn Process32NextW(snapshot: RawHandle, entry: *mut ProcessEntry32W) -> i32;
  }

  struct Target {
    pid: u32,
    created: u64,
    handle: OwnedHandle,
  }

  fn open_target(pid: u32) -> Option<Target> {
    let access = PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE;
    unsafe {
      let raw = OpenProcess(access, 0, pid) as RawHandle;
      if raw.is_null() {
        return None;
      }
      let handle = OwnedHandle::from_raw_handle(raw);
      let (mut created, mut exited, mut kernel, mut user) = (0u64, 0u64, 0u64, 0u64);
      if GetProcessTimes(raw, &mut created, &mut exited, &mut kernel, &mut user) == 0 {
        return None;
      }
      Some(Target {
        pid,
        created,
        handle,
      })
    }
  }

  fn end_and_wait(targets: &[Target]) {
    unsafe {
      for target in targets {
        let _ = TerminateProcess(target.handle.as_raw_handle(), 1);
      }
      for target in targets {
        let _ = WaitForSingleObject(target.handle.as_raw_handle(), EXIT_WAIT_MS);
      }
    }
  }

  /// Returns `(process id, parent process id)` for every process.
  fn list_processes() -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    unsafe {
      let raw = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
      if raw as isize == INVALID_HANDLE {
        let err = std::io::Error::last_os_error();
        eprintln!("atrium: cannot list processes, so child processes may still run: {err}");
        return out;
      }
      let snapshot = OwnedHandle::from_raw_handle(raw);
      let mut entry: ProcessEntry32W = std::mem::zeroed();
      entry.size = std::mem::size_of::<ProcessEntry32W>() as u32;
      let mut more = Process32FirstW(snapshot.as_raw_handle(), &mut entry);
      if more == 0 {
        let err = std::io::Error::last_os_error();
        eprintln!("atrium: cannot read the process list, so child processes may still run: {err}");
      }
      while more != 0 {
        out.push((entry.process_id, entry.parent_process_id));
        more = Process32NextW(snapshot.as_raw_handle(), &mut entry);
      }
    }
    out
  }

  let Some(root) = open_target(root_pid) else {
    return;
  };
  let mut ended = vec![root];
  end_and_wait(&ended);
  loop {
    let mut found: Vec<Target> = Vec::new();
    let processes = list_processes();
    // A process that is newer than the snapshot has a reused id and is not the listed process.
    let mut listed_at = 0u64;
    unsafe { GetSystemTimePreciseAsFileTime(&mut listed_at) };
    for (pid, parent_pid) in processes {
      let Some(parent) = ended.iter().find(|t| t.pid == parent_pid) else {
        continue;
      };
      if ended.iter().any(|t| t.pid == pid) {
        continue;
      }
      if let Some(target) = open_target(pid) {
        if (parent.created..=listed_at).contains(&target.created) {
          found.push(target);
        }
      }
    }
    if found.is_empty() {
      return;
    }
    end_and_wait(&found);
    ended.append(&mut found);
  }
}
