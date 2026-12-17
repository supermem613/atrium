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
