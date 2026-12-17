use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use ignore::overrides::{Override, OverrideBuilder};
use ignore::WalkBuilder;

/// Default parallelism cap for directory walks. Measured on 22-core Windows:
/// 16 threads saturate local NVMe + filesystem metadata without oversubscribing
/// when multiple MCP search calls run concurrently.
const MAX_WALK_THREADS: usize = 16;

/// Check the system clock every N units of work instead of on every file/match
/// to avoid per-file `Instant::now()` syscall overhead.
pub const DEADLINE_CHECK_STRIDE: usize = 32;

pub fn parallel_threads() -> usize {
  std::thread::available_parallelism()
    .map(|n| n.get().clamp(2, MAX_WALK_THREADS))
    .unwrap_or(4)
}

/// Choose thread count adaptively so tiny subtrees (e.g. a narrow glob prefix
/// directory with no nested subdirectories) avoid multi-millisecond OS thread
/// creation overhead on Windows.
pub fn adaptive_walk_threads(walk_root: &Path) -> usize {
  let Ok(entries) = std::fs::read_dir(walk_root) else {
    return 1;
  };
  let mut dirs = 0usize;
  let mut total = 0usize;
  for entry in entries.flatten() {
    total += 1;
    if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
      dirs += 1;
    }
    if dirs >= 3 || total >= 64 {
      return parallel_threads();
    }
  }
  if dirs == 0 && total < 64 {
    1
  } else {
    parallel_threads().min(dirs.saturating_add(1).max(2))
  }
}

pub fn normalize_glob_separators(patterns: &Option<Vec<String>>) -> Option<Vec<String>> {
  patterns.as_ref().map(|patterns| {
    patterns
      .iter()
      .map(|pattern| pattern.replace('\\', "/"))
      .collect()
  })
}

/// Shared lock-free cooperative stop control for parallel directory walks.
pub struct SharedControl {
  deadline: Option<Instant>,
  max: Option<usize>,
  pub stopped: AtomicBool,
  pub timed_out: AtomicBool,
  pub truncated: AtomicBool,
  pub produced: AtomicUsize,
}

impl SharedControl {
  pub fn new(start: Instant, timeout_ms: Option<u64>, max: Option<usize>) -> Self {
    let deadline = timeout_ms.map(|ms| start + Duration::from_millis(ms));
    let immediate_timeout = timeout_ms == Some(0);
    let immediate_max = max == Some(0);
    SharedControl {
      deadline,
      max,
      stopped: AtomicBool::new(immediate_timeout || immediate_max),
      timed_out: AtomicBool::new(immediate_timeout),
      truncated: AtomicBool::new(!immediate_timeout && immediate_max),
      produced: AtomicUsize::new(0),
    }
  }

  #[inline]
  pub fn is_stopped(&self) -> bool {
    self.stopped.load(Ordering::Relaxed)
  }

  #[inline]
  pub fn max(&self) -> Option<usize> {
    self.max
  }

  /// Check deadline cooperatively. Callers should throttle invocation with
  /// `DEADLINE_CHECK_STRIDE` inside hot loops.
  #[inline]
  pub fn check_deadline(&self) -> bool {
    if self.is_stopped() {
      return true;
    }
    if let Some(deadline) = self.deadline {
      if Instant::now() >= deadline {
        self.timed_out.store(true, Ordering::Relaxed);
        self.stopped.store(true, Ordering::Relaxed);
        return true;
      }
    }
    false
  }

  /// Record one emitted match/path for non-bucketed walks. Returns true if the
  /// caller should stop emitting further items.
  #[inline]
  pub fn record_produced(&self) -> bool {
    if let Some(max) = self.max {
      let prev = self.produced.fetch_add(1, Ordering::Relaxed);
      if prev + 1 >= max {
        self.truncated.store(true, Ordering::Relaxed);
        self.stopped.store(true, Ordering::Relaxed);
        return true;
      }
    }
    self.is_stopped()
  }
}

pub fn safe_walk_root(root: &Path, globs_opt: &Option<Vec<String>>) -> PathBuf {
  let Some(globs) = globs_opt.as_ref() else {
    return root.to_path_buf();
  };

  let mut prefixes: Vec<Vec<String>> = Vec::new();
  for glob in globs {
    let Some(prefix) = literal_directory_prefix(glob) else {
      return root.to_path_buf();
    };
    prefixes.push(prefix);
  }

  if prefixes.is_empty() {
    return root.to_path_buf();
  }

  let mut common = prefixes[0].clone();
  for prefix in prefixes.iter().skip(1) {
    let len = common.len().min(prefix.len());
    let mut shared_len = 0;
    while shared_len < len && common[shared_len] == prefix[shared_len] {
      shared_len += 1;
    }
    common.truncate(shared_len);
    if common.is_empty() {
      break;
    }
  }

  if common.is_empty() {
    root.to_path_buf()
  } else {
    let walk_root = root.join(PathBuf::from(common.join("/")));
    if walk_root == root {
      root.to_path_buf()
    } else {
      walk_root
    }
  }
}

fn literal_directory_prefix(glob: &str) -> Option<Vec<String>> {
  if glob.is_empty()
    || glob.starts_with('/')
    || glob.starts_with('!')
    || glob.contains('\\')
    || glob.contains('{')
    || glob.contains('}')
    || glob.contains('[')
    || glob.contains(']')
  {
    return None;
  }
  if Path::new(glob).components().any(|component| {
    matches!(
      component,
      Component::Prefix(_) | Component::RootDir | Component::ParentDir
    )
  }) {
    return None;
  }

  let mut segments: Vec<String> = Vec::new();
  let mut saw_non_literal = false;
  let mut saw_literal = false;

  for segment in glob.split('/') {
    if segment.is_empty() || segment == "." {
      continue;
    }
    if segment == ".." {
      return None;
    }
    if is_literal_segment(segment) {
      saw_literal = true;
      segments.push(segment.to_string());
    } else {
      saw_non_literal = true;
      break;
    }
  }

  if !saw_literal {
    return None;
  }

  if !saw_non_literal && segments.len() > 1 {
    segments.pop();
  }

  if segments.is_empty() {
    None
  } else {
    Some(segments)
  }
}

fn is_literal_segment(segment: &str) -> bool {
  !segment.contains('*')
    && !segment.contains('?')
    && !segment.contains('[')
    && !segment.contains(']')
    && !segment.contains('{')
    && !segment.contains('}')
}

pub fn build_overrides(
  root: &Path,
  globs: &Option<Vec<String>>,
  excludes: &Option<Vec<String>>,
) -> Result<Override, String> {
  let mut builder = OverrideBuilder::new(root);
  for glob in globs.iter().flatten() {
    builder
      .add(glob)
      .map_err(|e| format!("invalid glob: {e}"))?;
  }
  for exclude in excludes.iter().flatten() {
    let pattern = if exclude.starts_with('!') {
      exclude.clone()
    } else {
      format!("!{exclude}")
    };
    builder
      .add(&pattern)
      .map_err(|e| format!("invalid exclude glob: {e}"))?;
  }
  builder
    .build()
    .map_err(|e| format!("failed to build overrides: {e}"))
}

pub fn configure_ignore(builder: &mut WalkBuilder, all: bool) {
  if all {
    builder.hidden(false);
    builder.ignore(false);
    builder.git_ignore(false);
    builder.git_global(false);
    builder.git_exclude(false);
    builder.parents(false);
  }
}

/// Returns a POSIX-slash path relative to `base`.
#[inline]
pub fn relative_display(base: &Path, path: &Path) -> String {
  let raw = path
    .strip_prefix(base)
    .unwrap_or(path)
    .to_string_lossy();
  if cfg!(windows) && raw.contains('\\') {
    raw.replace('\\', "/")
  } else {
    raw.into_owned()
  }
}

#[cfg(test)]
mod tests {
  use super::{literal_directory_prefix, relative_display, safe_walk_root};
  use std::path::Path;

  #[test]
  fn derives_shared_literal_directory_prefix() {
    let root = Path::new("/tmp/root");
    let globs = Some(vec!["test/**/*undo*.test.ts".to_string()]);
    assert_eq!(safe_walk_root(root, &globs), root.join("test"));
    assert_eq!(
      literal_directory_prefix("test/**/*undo*.test.ts"),
      Some(vec!["test".to_string()])
    );
  }

  #[test]
  fn does_not_narrow_on_negated_or_wildcard_prefix() {
    let root = Path::new("/tmp/root");
    assert_eq!(
      safe_walk_root(root, &Some(vec!["**/*.ts".to_string()])),
      root
    );
    assert_eq!(
      safe_walk_root(root, &Some(vec!["!src/**".to_string()])),
      root
    );
  }

  #[test]
  fn normalizes_relative_display_to_posix_slashes() {
    let base = Path::new("C:\\repo");
    let target = base.join("src").join("nested").join("file.ts");
    let rel = relative_display(base, &target);
    assert_eq!(rel, "src/nested/file.ts");
  }
}
