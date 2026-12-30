use std::collections::{HashMap, VecDeque};
use std::fs::{self, Metadata};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::artifacts::{materialize_output_value, OutputValue, DEFAULT_INLINE_OUTPUT_LIMIT_BYTES};
use crate::temp_paths::atrium_temp_dir;

pub const DEFAULT_LINE_COUNT: usize = 120;
const MAX_CACHE_ENTRIES: usize = 64;
const MAX_CACHED_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_TOTAL_CACHED_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadTextFileSliceInput {
  pub path: String,
  pub start_line: Option<i64>,
  pub end_line: Option<i64>,
  pub count: Option<i64>,
  pub start_byte: Option<i64>,
  pub count_bytes: Option<i64>,
  pub snapshot: Option<String>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ReadTextFileSliceOptions {
  pub perf: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReadCacheMeta {
  pub hit: bool,
  pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReadNextContinuation {
  pub path: String,
  pub start_byte: usize,
  pub count_bytes: usize,
  pub snapshot: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReadMeta {
  pub total_lines: usize,
  pub bytes: usize,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub total_bytes: Option<usize>,
  pub cache: ReadCacheMeta,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ReadTextFileSlicePerf {
  pub total_ms: f64,
  pub stat_ms: f64,
  pub read_ms: f64,
  pub slice_ms: f64,
  pub materialize_ms: f64,
  pub content_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ReadTextFileSliceSuccess {
  pub ok: bool,
  pub path: String,
  pub range: [usize; 2],
  pub timing_ms: f64,
  pub meta: ReadMeta,
  pub content: OutputValue,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub byte_range: Option<[usize; 2]>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub snapshot: Option<String>,
  pub next_read: Option<ReadNextContinuation>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub perf: Option<ReadTextFileSlicePerf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReadTextFileSliceFailure {
  pub ok: bool,
  pub status: String,
  pub path: String,
  pub hint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ReadTextFileSliceResult {
  Success(Box<ReadTextFileSliceSuccess>),
  Failure(ReadTextFileSliceFailure),
}

type CachedSliceLookup = (Arc<Vec<u8>>, Option<Arc<Vec<usize>>>);

struct CachedFileEntry {
  bytes: Arc<Vec<u8>>,
  line_ends: Option<Arc<Vec<usize>>>,
}

struct ReadCache {
  entries: HashMap<String, CachedFileEntry>,
  order: VecDeque<String>,
  total_bytes: usize,
}

impl ReadCache {
  fn new() -> Self {
    Self {
      entries: HashMap::with_capacity(MAX_CACHE_ENTRIES),
      order: VecDeque::with_capacity(MAX_CACHE_ENTRIES),
      total_bytes: 0,
    }
  }

  fn get_bytes(&self, key: &str) -> Option<CachedSliceLookup> {
    self.entries.get(key).map(|entry| {
      (
        Arc::clone(&entry.bytes),
        entry.line_ends.as_ref().map(Arc::clone),
      )
    })
  }

  fn insert(&mut self, key: String, bytes: Arc<Vec<u8>>, line_ends: Option<Arc<Vec<usize>>>) {
    let size = bytes.len();
    if let Some(existing) = self.entries.get_mut(&key) {
      if existing.line_ends.is_none() && line_ends.is_some() {
        existing.line_ends = line_ends;
      }
      return;
    }

    while self.entries.len() >= MAX_CACHE_ENTRIES
      || (self.total_bytes + size > MAX_TOTAL_CACHED_BYTES && !self.order.is_empty())
    {
      if let Some(oldest) = self.order.pop_front() {
        if let Some(removed) = self.entries.remove(&oldest) {
          self.total_bytes = self.total_bytes.saturating_sub(removed.bytes.len());
        }
      } else {
        break;
      }
    }

    self.total_bytes += size;
    self.order.push_back(key.clone());
    self
      .entries
      .insert(key, CachedFileEntry { bytes, line_ends });
  }
}

fn global_cache() -> &'static Mutex<ReadCache> {
  static CACHE: OnceLock<Mutex<ReadCache>> = OnceLock::new();
  CACHE.get_or_init(|| Mutex::new(ReadCache::new()))
}

pub fn clear_read_cache() {
  if let Ok(mut cache) = global_cache().lock() {
    cache.entries.clear();
    cache.order.clear();
    cache.total_bytes = 0;
  }
}

pub fn read_text_file_slice(
  input: &ReadTextFileSliceInput,
  options: ReadTextFileSliceOptions,
) -> std::io::Result<ReadTextFileSliceResult> {
  let use_byte_mode = input.start_byte.is_some() || input.count_bytes.is_some();
  if use_byte_mode {
    if input.start_line.is_some() || input.end_line.is_some() || input.count.is_some() {
      return Ok(invalid_args(
        &input.path,
        "provide either line input or byte input, not both",
      ));
    }
    if let Some(sb) = input.start_byte {
      if sb < 0 {
        return Ok(invalid_args(&input.path, "startByte must be at least 0"));
      }
    }
    if let Some(cb) = input.count_bytes {
      if cb < 1 {
        return Ok(invalid_args(&input.path, "countBytes must be at least 1"));
      }
    }
  }

  let start_line_raw = input.start_line.unwrap_or(1);
  if start_line_raw < 1 {
    return Ok(invalid_args(&input.path, "startLine must be at least 1"));
  }
  if let Some(c) = input.count {
    if c < 1 {
      return Ok(invalid_args(&input.path, "count must be at least 1"));
    }
  }
  if let Some(el) = input.end_line {
    if el < start_line_raw {
      return Ok(invalid_args(
        &input.path,
        "endLine must be greater than or equal to startLine",
      ));
    }
  }
  if input.end_line.is_some() && input.count.is_some() {
    return Ok(invalid_args(
      &input.path,
      "provide endLine or count, not both",
    ));
  }

  let total_start = Instant::now();
  let stat_start = Instant::now();
  let metadata = match fs::metadata(&input.path) {
    Ok(meta) => meta,
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
      return Ok(ReadTextFileSliceResult::Failure(ReadTextFileSliceFailure {
        ok: false,
        status: "not-found".to_string(),
        path: input.path.clone(),
        hint: format!(
          "nearest existing ancestor: {}",
          nearest_existing_ancestor(Path::new(&input.path))
        ),
      }));
    }
    Err(err) => return Err(err),
  };
  let stat_ms = round_timing_ms(stat_start.elapsed().as_secs_f64() * 1000.0);

  if metadata.is_dir() {
    return Ok(ReadTextFileSliceResult::Failure(ReadTextFileSliceFailure {
      ok: false,
      status: "unsupported".to_string(),
      path: input.path.clone(),
      hint: "path is a directory".to_string(),
    }));
  }

  let snapshot = create_cache_key(&input.path, &metadata);
  let cacheable = metadata.len() <= MAX_CACHED_FILE_BYTES;

  if use_byte_mode {
    if let Some(expected_snapshot) = input.snapshot.as_deref() {
      if expected_snapshot != snapshot {
        return Ok(ReadTextFileSliceResult::Failure(ReadTextFileSliceFailure {
          ok: false,
          status: "mutation_rejected".to_string(),
          path: input.path.clone(),
          hint: "snapshot token does not match current file state".to_string(),
        }));
      }
    }

    let bytes_arc = match load_text_bytes(&input.path, &snapshot, cacheable)? {
      LoadedBytes::Binary => {
        return Ok(ReadTextFileSliceResult::Failure(ReadTextFileSliceFailure {
          ok: false,
          status: "unsupported".to_string(),
          path: input.path.clone(),
          hint: "binary content is not supported".to_string(),
        }));
      }
      LoadedBytes::Text { bytes, .. } => bytes,
    };

    let bytes = bytes_arc.as_slice();
    let total_bytes = bytes.len();
    let start_byte = input.start_byte.unwrap_or(0) as usize;
    let safe_start = start_byte.min(total_bytes);
    let requested_count = (input
      .count_bytes
      .unwrap_or(DEFAULT_INLINE_OUTPUT_LIMIT_BYTES as i64) as usize)
      .min(DEFAULT_INLINE_OUTPUT_LIMIT_BYTES);

    if safe_start < total_bytes && is_continuation_byte(bytes[safe_start]) {
      return Ok(invalid_args(
        &input.path,
        "startByte points into the middle of a UTF-8 codepoint",
      ));
    }

    let served_end = compute_utf8_byte_window_end(bytes, safe_start, requested_count);
    let content_text = String::from_utf8_lossy(&bytes[safe_start..served_end]).into_owned();
    let total_ms = round_timing_ms(total_start.elapsed().as_secs_f64() * 1000.0);

    let next_read = if served_end < total_bytes {
      Some(ReadNextContinuation {
        path: input.path.clone(),
        start_byte: served_end,
        count_bytes: requested_count,
        snapshot: snapshot.clone(),
      })
    } else {
      None
    };

    return Ok(ReadTextFileSliceResult::Success(Box::new(
      ReadTextFileSliceSuccess {
        ok: true,
        path: input.path.clone(),
        timing_ms: total_ms,
        range: [safe_start, served_end],
        meta: ReadMeta {
          total_lines: 0,
          bytes: total_bytes,
          total_bytes: Some(total_bytes),
          cache: ReadCacheMeta {
            hit: false,
            reason: "miss".to_string(),
          },
        },
        content: OutputValue::Inline(content_text),
        byte_range: Some([safe_start, served_end]),
        snapshot: Some(snapshot),
        next_read,
        perf: None,
      },
    )));
  }

  let (bytes_arc, line_ends_arc, read_ms, cache_meta) =
    match load_text_with_lines(&input.path, &snapshot, cacheable)? {
      LoadedLines::Binary => {
        return Ok(ReadTextFileSliceResult::Failure(ReadTextFileSliceFailure {
          ok: false,
          status: "unsupported".to_string(),
          path: input.path.clone(),
          hint: "binary content is not supported".to_string(),
        }));
      }
      LoadedLines::Text {
        bytes,
        line_ends,
        read_ms,
        cache_hit,
      } => (
        bytes,
        line_ends,
        read_ms,
        if cache_hit {
          ReadCacheMeta {
            hit: true,
            reason: "same-file".to_string(),
          }
        } else {
          ReadCacheMeta {
            hit: false,
            reason: "miss".to_string(),
          }
        },
      ),
    };

  let slice_start = Instant::now();
  let start_line = start_line_raw as usize;
  let requested_count = match (input.count, input.end_line) {
    (Some(c), _) => c as usize,
    (None, None) => DEFAULT_LINE_COUNT,
    (None, Some(el)) => (el as usize).saturating_sub(start_line) + 1,
  };

  let total_lines = line_ends_arc.len();
  let [served_start, served_end] = clamp_range(start_line, requested_count, total_lines);
  let slice_bytes = slice_line_bytes(&bytes_arc, &line_ends_arc, served_start, served_end);
  let content_utf8 = match std::str::from_utf8(slice_bytes) {
    Ok(s) => s.as_bytes().to_vec(),
    Err(_) => String::from_utf8_lossy(slice_bytes)
      .into_owned()
      .into_bytes(),
  };
  let content_len = content_utf8.len();
  let slice_ms = round_timing_ms(slice_start.elapsed().as_secs_f64() * 1000.0);

  let materialize_start = Instant::now();
  let spill_dir = atrium_temp_dir(&["reads", &Uuid::new_v4().to_string()]);
  let content = materialize_output_value(
    &content_utf8,
    DEFAULT_INLINE_OUTPUT_LIMIT_BYTES,
    &spill_dir,
    "content.txt",
  )?;
  let materialize_ms = round_timing_ms(materialize_start.elapsed().as_secs_f64() * 1000.0);

  let next_read = match &content {
    OutputValue::Inline(_) => None,
    OutputValue::File(file_ref) => {
      let spill_meta = fs::metadata(&file_ref.file)?;
      Some(ReadNextContinuation {
        path: file_ref.file.clone(),
        start_byte: 0,
        count_bytes: DEFAULT_INLINE_OUTPUT_LIMIT_BYTES,
        snapshot: create_cache_key(&file_ref.file, &spill_meta),
      })
    }
  };

  let total_ms = round_timing_ms(total_start.elapsed().as_secs_f64() * 1000.0);
  let perf = if options.perf {
    Some(ReadTextFileSlicePerf {
      total_ms,
      stat_ms,
      read_ms,
      slice_ms,
      materialize_ms,
      content_bytes: content_len,
    })
  } else {
    None
  };

  Ok(ReadTextFileSliceResult::Success(Box::new(
    ReadTextFileSliceSuccess {
      ok: true,
      path: input.path.clone(),
      timing_ms: total_ms,
      range: [served_start, served_end],
      meta: ReadMeta {
        total_lines,
        bytes: bytes_arc.len(),
        total_bytes: None,
        cache: cache_meta,
      },
      content,
      byte_range: None,
      snapshot: None,
      next_read,
      perf,
    },
  )))
}

enum LoadedBytes {
  Binary,
  Text {
    bytes: Arc<Vec<u8>>,
    #[allow(dead_code)]
    read_ms: f64,
  },
}

fn load_text_bytes(path: &str, snapshot: &str, cacheable: bool) -> std::io::Result<LoadedBytes> {
  if cacheable {
    if let Ok(cache) = global_cache().lock() {
      if let Some((bytes, _)) = cache.get_bytes(snapshot) {
        return Ok(LoadedBytes::Text {
          bytes,
          read_ms: 0.0,
        });
      }
    }
  }

  let read_start = Instant::now();
  let raw = fs::read(path)?;
  let read_ms = round_timing_ms(read_start.elapsed().as_secs_f64() * 1000.0);
  if memchr::memchr(0, &raw).is_some() {
    return Ok(LoadedBytes::Binary);
  }
  let bytes = Arc::new(raw);
  if cacheable {
    if let Ok(mut cache) = global_cache().lock() {
      cache.insert(snapshot.to_string(), Arc::clone(&bytes), None);
    }
  }
  Ok(LoadedBytes::Text { bytes, read_ms })
}

enum LoadedLines {
  Binary,
  Text {
    bytes: Arc<Vec<u8>>,
    line_ends: Arc<Vec<usize>>,
    read_ms: f64,
    cache_hit: bool,
  },
}

fn load_text_with_lines(
  path: &str,
  snapshot: &str,
  cacheable: bool,
) -> std::io::Result<LoadedLines> {
  if cacheable {
    if let Ok(cache) = global_cache().lock() {
      if let Some((bytes, Some(line_ends))) = cache.get_bytes(snapshot) {
        return Ok(LoadedLines::Text {
          bytes,
          line_ends,
          read_ms: 0.0,
          cache_hit: true,
        });
      }
    }
  }

  let read_start = Instant::now();
  let raw = fs::read(path)?;
  let read_ms = round_timing_ms(read_start.elapsed().as_secs_f64() * 1000.0);
  if memchr::memchr(0, &raw).is_some() {
    return Ok(LoadedLines::Binary);
  }
  let line_ends = Arc::new(compute_line_ends(&raw));
  let bytes = Arc::new(raw);
  if cacheable {
    if let Ok(mut cache) = global_cache().lock() {
      cache.insert(
        snapshot.to_string(),
        Arc::clone(&bytes),
        Some(Arc::clone(&line_ends)),
      );
    }
  }
  Ok(LoadedLines::Text {
    bytes,
    line_ends,
    read_ms,
    cache_hit: false,
  })
}

fn compute_line_ends(bytes: &[u8]) -> Vec<usize> {
  if bytes.is_empty() {
    return Vec::new();
  }
  let mut ends = Vec::with_capacity((bytes.len() / 40).max(16));
  for pos in memchr::memchr_iter(b'\n', bytes) {
    ends.push(pos + 1);
  }
  let last_end = ends.last().copied().unwrap_or(0);
  if last_end < bytes.len() {
    ends.push(bytes.len());
  }
  ends
}

fn clamp_range(start_line: usize, count: usize, total_lines: usize) -> [usize; 2] {
  if total_lines == 0 {
    return [0, 0];
  }
  if start_line > total_lines {
    let clamped_start = total_lines.saturating_sub(count).saturating_add(1).max(1);
    return [clamped_start, total_lines];
  }
  let clamped_end = start_line
    .saturating_add(count)
    .saturating_sub(1)
    .min(total_lines);
  [start_line, clamped_end]
}

fn slice_line_bytes<'a>(
  bytes: &'a [u8],
  line_ends: &[usize],
  start_line: usize,
  end_line: usize,
) -> &'a [u8] {
  if line_ends.is_empty() || start_line == 0 || end_line == 0 || start_line > end_line {
    return &[];
  }
  let start_offset = if start_line == 1 {
    0
  } else {
    line_ends[start_line - 2]
  };
  let end_offset = line_ends[end_line - 1];
  &bytes[start_offset..end_offset]
}

fn is_continuation_byte(byte: u8) -> bool {
  (byte & 0xC0) == 0x80
}

fn measure_utf8_codepoint_len(bytes: &[u8], start: usize) -> usize {
  let Some(&first) = bytes.get(start) else {
    return 0;
  };
  if first <= 0x7F {
    1
  } else if (first & 0xE0) == 0xC0 {
    2
  } else if (first & 0xF0) == 0xE0 {
    3
  } else if (first & 0xF8) == 0xF0 {
    4
  } else {
    0
  }
}

fn compute_utf8_byte_window_end(bytes: &[u8], safe_start: usize, requested_count: usize) -> usize {
  let total_bytes = bytes.len();
  if safe_start >= total_bytes {
    return safe_start;
  }

  let initial_end = safe_start.saturating_add(requested_count).min(total_bytes);

  let mut served_end = initial_end;
  if served_end > safe_start {
    match std::str::from_utf8(&bytes[safe_start..served_end]) {
      Ok(_) => {}
      Err(err) if err.error_len().is_none() => {
        let valid_end = safe_start + err.valid_up_to();
        if valid_end > safe_start {
          served_end = valid_end;
        } else {
          let cp_len = measure_utf8_codepoint_len(bytes, safe_start);
          served_end = if cp_len > 0 && safe_start + cp_len <= total_bytes {
            safe_start + cp_len
          } else {
            total_bytes
          };
        }
      }
      Err(_) => {
        let mut shrink_end = served_end;
        while shrink_end > safe_start + 1
          && std::str::from_utf8(&bytes[safe_start..shrink_end]).is_err()
        {
          shrink_end -= 1;
        }
        if std::str::from_utf8(&bytes[safe_start..shrink_end]).is_ok() {
          served_end = shrink_end;
        } else {
          let cp_len = measure_utf8_codepoint_len(bytes, safe_start);
          served_end = if cp_len > 0 && safe_start + cp_len <= total_bytes {
            safe_start + cp_len
          } else {
            total_bytes
          };
        }
      }
    }
  }

  if served_end <= safe_start {
    let cp_len = measure_utf8_codepoint_len(bytes, safe_start);
    served_end = if cp_len > 0 && safe_start + cp_len <= total_bytes {
      safe_start + cp_len
    } else {
      total_bytes
    };
  }

  served_end
}

pub fn create_cache_key(path: &str, metadata: &Metadata) -> String {
  let resolved = resolve_lexical(Path::new(path));
  let mtime_nanos = metadata
    .modified()
    .ok()
    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
    .map(|d| d.as_nanos())
    .unwrap_or(0);
  format!(
    "{}:{}:{}",
    resolved.to_string_lossy(),
    metadata.len(),
    mtime_nanos
  )
}

fn resolve_lexical(path: &Path) -> PathBuf {
  let joined = if path.is_absolute() {
    path.to_path_buf()
  } else if let Ok(cwd) = std::env::current_dir() {
    cwd.join(path)
  } else {
    path.to_path_buf()
  };

  let mut normalized = PathBuf::new();
  for component in joined.components() {
    match component {
      Component::CurDir => {}
      Component::ParentDir => {
        normalized.pop();
      }
      other => normalized.push(other.as_os_str()),
    }
  }
  normalized
}

fn nearest_existing_ancestor(path: &Path) -> String {
  let mut candidate = path.parent().unwrap_or(path);
  loop {
    if candidate.exists() {
      return candidate.to_string_lossy().into_owned();
    }
    match candidate.parent() {
      Some(parent) if parent != candidate => candidate = parent,
      _ => return candidate.to_string_lossy().into_owned(),
    }
  }
}

fn invalid_args(path: &str, hint: &str) -> ReadTextFileSliceResult {
  ReadTextFileSliceResult::Failure(ReadTextFileSliceFailure {
    ok: false,
    status: "invalid-args".to_string(),
    path: path.to_string(),
    hint: hint.to_string(),
  })
}

fn round_timing_ms(value: f64) -> f64 {
  (value * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::time::SystemTime;

  fn temp_test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("atrium-core-read-{name}-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
  }

  #[test]
  fn line_slice_clamps_and_caches_same_file() {
    let dir = temp_test_dir("lines");
    let file = dir.join("sample.txt");
    fs::write(&file, "one\ntwo\nthree\nfour\nfive").expect("write");

    let first = read_text_file_slice(
      &ReadTextFileSliceInput {
        path: file.to_string_lossy().into_owned(),
        start_line: Some(2),
        end_line: Some(3),
        ..Default::default()
      },
      ReadTextFileSliceOptions { perf: true },
    )
    .expect("read");

    let ReadTextFileSliceResult::Success(first) = first else {
      panic!("expected success");
    };
    assert_eq!(first.range, [2, 3]);
    assert_eq!(first.meta.total_lines, 5);
    assert_eq!(
      first.content,
      OutputValue::Inline("two\nthree\n".to_string())
    );
    assert!(!first.meta.cache.hit);
    assert!(first.perf.is_some());

    let second = read_text_file_slice(
      &ReadTextFileSliceInput {
        path: file.to_string_lossy().into_owned(),
        start_line: Some(99),
        count: Some(2),
        ..Default::default()
      },
      ReadTextFileSliceOptions::default(),
    )
    .expect("read second");

    let ReadTextFileSliceResult::Success(second) = second else {
      panic!("expected success");
    };
    assert_eq!(second.range, [4, 5]);
    assert_eq!(
      second.content,
      OutputValue::Inline("four\nfive".to_string())
    );
    assert!(second.meta.cache.hit);
    assert_eq!(second.meta.cache.reason, "same-file");

    let _ = fs::remove_dir_all(&dir);
  }

  #[test]
  fn byte_paging_respects_utf8_boundaries_and_rejects_stale_snapshot() {
    let dir = temp_test_dir("utf8");
    let file = dir.join("emoji.txt");
    fs::write(&file, "😀A").expect("write");

    let first = read_text_file_slice(
      &ReadTextFileSliceInput {
        path: file.to_string_lossy().into_owned(),
        start_byte: Some(0),
        count_bytes: Some(3),
        ..Default::default()
      },
      ReadTextFileSliceOptions::default(),
    )
    .expect("read emoji");

    let ReadTextFileSliceResult::Success(first) = first else {
      panic!("expected success");
    };
    assert_eq!(first.content, OutputValue::Inline("😀".to_string()));
    assert_eq!(first.byte_range, Some([0, 4]));
    let snapshot = first.snapshot.clone().expect("snapshot");
    let next = first.next_read.expect("nextRead");
    assert_eq!(next.start_byte, 4);

    let second = read_text_file_slice(
      &ReadTextFileSliceInput {
        path: file.to_string_lossy().into_owned(),
        start_byte: Some(4),
        count_bytes: Some(3),
        snapshot: Some(snapshot.clone()),
        ..Default::default()
      },
      ReadTextFileSliceOptions::default(),
    )
    .expect("read second");
    let ReadTextFileSliceResult::Success(second) = second else {
      panic!("expected success");
    };
    assert_eq!(second.content, OutputValue::Inline("A".to_string()));
    assert_eq!(second.next_read, None);

    // Mutate file size/contents and verify stale snapshot fails closed
    fs::write(&file, "😀ABCD").expect("mutate");
    let _ = SystemTime::now();
    let stale = read_text_file_slice(
      &ReadTextFileSliceInput {
        path: file.to_string_lossy().into_owned(),
        start_byte: Some(4),
        count_bytes: Some(3),
        snapshot: Some(snapshot),
        ..Default::default()
      },
      ReadTextFileSliceOptions::default(),
    )
    .expect("read stale");
    let ReadTextFileSliceResult::Failure(stale) = stale else {
      panic!("expected mutation_rejected");
    };
    assert_eq!(stale.status, "mutation_rejected");

    // Reject continuation byte startByte
    let mid = read_text_file_slice(
      &ReadTextFileSliceInput {
        path: file.to_string_lossy().into_owned(),
        start_byte: Some(1),
        count_bytes: Some(4),
        ..Default::default()
      },
      ReadTextFileSliceOptions::default(),
    )
    .expect("read mid");
    let ReadTextFileSliceResult::Failure(mid) = mid else {
      panic!("expected invalid-args");
    };
    assert_eq!(mid.status, "invalid-args");

    let _ = fs::remove_dir_all(&dir);
  }

  #[test]
  fn oversized_line_read_spills_with_byte_continuation() {
    let dir = temp_test_dir("spill");
    let file = dir.join("big.txt");
    let payload = "x".repeat(20_000);
    fs::write(&file, &payload).expect("write");

    let res = read_text_file_slice(
      &ReadTextFileSliceInput {
        path: file.to_string_lossy().into_owned(),
        start_line: Some(1),
        count: Some(10),
        ..Default::default()
      },
      ReadTextFileSliceOptions::default(),
    )
    .expect("read");
    let ReadTextFileSliceResult::Success(res) = res else {
      panic!("expected success");
    };
    let OutputValue::File(file_ref) = res.content else {
      panic!("expected spilled FileRef");
    };
    assert_eq!(file_ref.bytes, 20_000);
    let next = res.next_read.expect("byte-mode nextRead");
    assert_eq!(next.path, file_ref.file);
    assert_eq!(next.start_byte, 0);
    assert_eq!(next.count_bytes, DEFAULT_INLINE_OUTPUT_LIMIT_BYTES);

    // Page through the spilled artifact and reconstruct exact payload
    let mut combined = String::new();
    let mut cursor = Some(next);
    while let Some(c) = cursor {
      let page = read_text_file_slice(
        &ReadTextFileSliceInput {
          path: c.path,
          start_byte: Some(c.start_byte as i64),
          count_bytes: Some(c.count_bytes as i64),
          snapshot: Some(c.snapshot),
          ..Default::default()
        },
        ReadTextFileSliceOptions::default(),
      )
      .expect("page");
      let ReadTextFileSliceResult::Success(page) = page else {
        panic!("expected page success");
      };
      let OutputValue::Inline(chunk) = page.content else {
        panic!("expected inline chunk");
      };
      combined.push_str(&chunk);
      cursor = page.next_read;
    }
    assert_eq!(combined, payload);

    let _ = fs::remove_dir_all(&dir);
  }

  #[test]
  fn rejects_binary_directory_and_missing_file() {
    let dir = temp_test_dir("errors");
    let bin = dir.join("bin.dat");
    fs::write(&bin, [0x61, 0x00, 0x62]).expect("write");

    let bin_res = read_text_file_slice(
      &ReadTextFileSliceInput {
        path: bin.to_string_lossy().into_owned(),
        ..Default::default()
      },
      ReadTextFileSliceOptions::default(),
    )
    .expect("read bin");
    assert!(matches!(
      bin_res,
      ReadTextFileSliceResult::Failure(ReadTextFileSliceFailure { ref status, .. })
        if status == "unsupported"
    ));

    let dir_res = read_text_file_slice(
      &ReadTextFileSliceInput {
        path: dir.to_string_lossy().into_owned(),
        ..Default::default()
      },
      ReadTextFileSliceOptions::default(),
    )
    .expect("read dir");
    assert!(matches!(
      dir_res,
      ReadTextFileSliceResult::Failure(ReadTextFileSliceFailure { ref status, .. })
        if status == "unsupported"
    ));

    let missing = dir.join("does-not-exist").join("leaf.txt");
    let miss_res = read_text_file_slice(
      &ReadTextFileSliceInput {
        path: missing.to_string_lossy().into_owned(),
        ..Default::default()
      },
      ReadTextFileSliceOptions::default(),
    )
    .expect("read missing");
    let ReadTextFileSliceResult::Failure(miss_res) = miss_res else {
      panic!("expected not-found");
    };
    assert_eq!(miss_res.status, "not-found");
    assert!(miss_res.hint.contains(&dir.to_string_lossy().to_string()));

    let _ = fs::remove_dir_all(&dir);
  }
}
