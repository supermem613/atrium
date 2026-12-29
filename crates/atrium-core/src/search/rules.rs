//! Helpers for the files that hold ignore rules.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// The size and modification time of an ignore file. A missing file has its own state, so that
/// creating it later counts as a change. For a directory only its presence counts, because the
/// modification time of `.git` changes with each commit.
pub fn ignore_file_state(path: PathBuf) -> (PathBuf, u64, u128) {
  match fs::metadata(&path) {
    Ok(meta) if meta.is_dir() => (path, u64::MAX - 1, 0),
    Ok(meta) => (path, meta.len(), mtime_nanos(&meta)),
    Err(_) => (path, u64::MAX, 0),
  }
}

/// Finds `info/exclude` for a directory. In a linked worktree, `.git` is a file that names the
/// worktree's git directory, and `commondir` in there names the directory that holds the rules.
pub fn git_exclude_file(dir: &Path) -> PathBuf {
  let dot_git = dir.join(".git");
  let linked = fs::read_to_string(&dot_git).ok().and_then(|text| {
    let git_dir = dir.join(text.strip_prefix("gitdir:")?.trim());
    let common = fs::read_to_string(git_dir.join("commondir")).ok();
    Some(match common {
      Some(common) => git_dir.join(common.trim()),
      None => git_dir,
    })
  });
  linked.unwrap_or(dot_git).join("info").join("exclude")
}

pub fn mtime_nanos(meta: &fs::Metadata) -> u128 {
  meta
    .modified()
    .ok()
    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
    .map(|d| d.as_nanos())
    .unwrap_or(0)
}
