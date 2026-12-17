const DENIED_SHELL_NAMES: &[&str] = &["bash", "cmd", "powershell", "pwsh", "sh", "zsh"];

pub fn normalize_tool_name(tool: &str) -> String {
  // Split on both POSIX and Windows separators so denylist normalization behaves identically on every host OS.
  let trimmed = tool.trim_end_matches(['\\', '/']);
  let base = trimmed
    .rsplit(['\\', '/'])
    .next()
    .unwrap_or(trimmed)
    .to_ascii_lowercase();
  for ext in [".cmd", ".exe", ".bat"] {
    if let Some(stripped) = base.strip_suffix(ext) {
      return stripped.to_string();
    }
  }
  base
}

pub fn is_denied_shell(tool: &str) -> bool {
  let normalized = normalize_tool_name(tool);
  DENIED_SHELL_NAMES.contains(&normalized.as_str())
}

pub fn shell_denylist() -> Vec<&'static str> {
  DENIED_SHELL_NAMES.to_vec()
}

pub fn needs_windows_command_shell(tool: &str) -> bool {
  if !cfg!(windows) {
    return false;
  }
  let lower = tool.to_ascii_lowercase();
  lower.ends_with(".cmd") || lower.ends_with(".bat")
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn detects_denied_shells_with_paths_and_extensions() {
    assert!(is_denied_shell("pwsh"));
    assert_eq!(normalize_tool_name("C:\\Windows\\System32\\cmd.exe"), "cmd");
    assert!(is_denied_shell("C:\\Windows\\System32\\cmd.exe"));
    assert!(is_denied_shell("/bin/bash"));
    assert!(is_denied_shell("/usr/bin/zsh/"));
    assert!(!is_denied_shell("node"));
    assert!(!is_denied_shell("cargo.exe"));
  }
}
