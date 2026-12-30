use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use grep_regex::RegexMatcherBuilder;
use grep_searcher::sinks::UTF8;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder};
use ignore::types::TypesBuilder;
use ignore::{WalkBuilder, WalkState};
use serde::{Deserialize, Serialize};

use crate::search::common::{
  adaptive_walk_threads, build_overrides, configure_ignore, normalize_glob_separators,
  relative_display, safe_walk_root, SharedControl, DEADLINE_CHECK_STRIDE,
};
use crate::search::lanes::classify_lane;
use crate::search::narrow::Narrower;
use crate::search::SearchMetrics;

const MAX_FILESIZE: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeDef {
  pub name: String,
  pub glob: String,
}

#[derive(Debug, Clone)]
pub struct ContentSearchOptions {
  pub root: PathBuf,
  pub query: String,
  pub regex: bool,
  pub all: bool,
  pub globs: Option<Vec<String>>,
  pub excludes: Option<Vec<String>>,
  pub type_defs: Option<Vec<TypeDef>>,
  pub type_select: Option<Vec<String>>,
  pub type_negate: Option<Vec<String>>,
  pub max: Option<usize>,
  pub timeout_ms: Option<u64>,
  pub perf: bool,
  pub root_is_file: bool,
  pub root_name: Option<String>,
  /// When true, perform one parallel walk and order matches by lane priority:
  /// markdown (0) -> code (1) -> everything else (2).
  pub priority_lanes: bool,
  /// Skips generated folders. `None` searches every folder that the other options allow.
  pub narrow: Option<Arc<Narrower>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContentMatch {
  pub path: String,
  pub line: u32,
  pub text: String,
}

#[derive(Debug, Clone)]
pub struct ContentSearchOutcome {
  pub matches: Vec<ContentMatch>,
  pub truncated: bool,
  pub timed_out: bool,
  pub metrics: Option<SearchMetrics>,
}

pub fn search_content(options: &ContentSearchOptions) -> Result<ContentSearchOutcome, String> {
  let start = Instant::now();
  let root = options.root.as_path();
  let globs = normalize_glob_separators(&options.globs);
  let excludes = normalize_glob_separators(&options.excludes);

  let matcher = RegexMatcherBuilder::new()
    .fixed_strings(!options.regex)
    .line_terminator(Some(b'\n'))
    .build(&options.query)
    .map_err(|e| format!("invalid pattern: {e}"))?;

  let overrides = build_overrides(root, &globs, &excludes)?;
  let control = SharedControl::new(start, options.timeout_ms, options.max);

  if control.is_stopped() {
    return Ok(ContentSearchOutcome {
      matches: Vec::new(),
      truncated: control.truncated.load(Ordering::Relaxed),
      timed_out: control.timed_out.load(Ordering::Relaxed),
      metrics: if options.perf {
        Some(SearchMetrics {
          searches: 0,
          child_run_ms: start.elapsed().as_secs_f64() * 1000.0,
        })
      } else {
        None
      },
    });
  }

  let walk_root: PathBuf = if options.root_is_file {
    match &options.root_name {
      Some(name) => root.join(name),
      None => root.to_path_buf(),
    }
  } else {
    safe_walk_root(root, &globs)
  };

  let mut builder = WalkBuilder::new(&walk_root);
  builder.overrides(overrides);
  builder.max_filesize(Some(MAX_FILESIZE));
  configure_ignore(&mut builder, options.all);
  if let Some(narrow) = &options.narrow {
    narrow.attach(&mut builder);
  }
  configure_types(&mut builder, options)?;

  let searches_counter = AtomicU32::new(0);
  let threads = if options.root_is_file {
    1
  } else {
    adaptive_walk_threads(&walk_root)
  };

  // Single-file or tiny-subtree fast path avoids thread-pool creation overhead.
  if threads == 1 && !options.priority_lanes {
    let mut searcher = build_searcher();
    let mut matches: Vec<ContentMatch> = Vec::new();
    let mut searches: u32 = 0;

    for result in builder.build() {
      if control.check_deadline() {
        break;
      }
      let Ok(entry) = result else {
        continue;
      };
      if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
        continue;
      }
      searches += 1;
      let mut display_path: Option<String> = None;
      let mut stop = false;
      let mut match_ticks: usize = 0;
      let sink = UTF8(|line_number, line| {
        match_ticks += 1;
        if match_ticks.is_multiple_of(DEADLINE_CHECK_STRIDE) && control.check_deadline() {
          stop = true;
          return Ok(false);
        }
        let path_str = display_path
          .get_or_insert_with(|| relative_display(root, entry.path()))
          .clone();
        matches.push(ContentMatch {
          path: path_str,
          line: line_number as u32,
          text: line.to_string(),
        });
        if control.record_produced() {
          stop = true;
          return Ok(false);
        }
        Ok(true)
      });
      let _ = searcher.search_path(&matcher, entry.path(), sink);
      if stop {
        break;
      }
    }

    if let Some(max) = options.max {
      if matches.len() > max {
        matches.truncate(max);
      }
    }

    return Ok(ContentSearchOutcome {
      matches,
      truncated: control.truncated.load(Ordering::Relaxed),
      timed_out: control.timed_out.load(Ordering::Relaxed),
      metrics: if options.perf {
        Some(SearchMetrics {
          searches,
          child_run_ms: start.elapsed().as_secs_f64() * 1000.0,
        })
      } else {
        None
      },
    });
  }

  let priority_lanes = options.priority_lanes;
  let max_opt = options.max;
  let bucket0_count = AtomicUsize::new(0);
  let bucket1_count = AtomicUsize::new(0);
  let bucket2_count = AtomicUsize::new(0);

  // Collect per-thread buffers in a mutex only once when each worker drops.
  let collected: Mutex<Vec<Vec<(u8, ContentMatch)>>> = Mutex::new(Vec::new());

  builder.threads(threads);

  builder.build_parallel().run(|| {
    struct WorkerState<'a> {
      searcher: Searcher,
      local: Vec<(u8, ContentMatch)>,
      local_searches: u32,
      file_ticks: usize,
      collected: &'a Mutex<Vec<Vec<(u8, ContentMatch)>>>,
      searches_counter: &'a AtomicU32,
    }

    impl Drop for WorkerState<'_> {
      fn drop(&mut self) {
        if self.local_searches > 0 {
          self
            .searches_counter
            .fetch_add(self.local_searches, Ordering::Relaxed);
        }
        if !self.local.is_empty() {
          if let Ok(mut guard) = self.collected.lock() {
            guard.push(std::mem::take(&mut self.local));
          }
        }
      }
    }

    let mut state = WorkerState {
      searcher: build_searcher(),
      local: Vec::new(),
      local_searches: 0,
      file_ticks: 0,
      collected: &collected,
      searches_counter: &searches_counter,
    };

    let matcher = &matcher;
    let control = &control;
    let bucket0_count = &bucket0_count;
    let bucket1_count = &bucket1_count;
    let bucket2_count = &bucket2_count;

    Box::new(move |entry_result| {
      if control.is_stopped() {
        return WalkState::Quit;
      }
      state.file_ticks += 1;
      if state.file_ticks.is_multiple_of(DEADLINE_CHECK_STRIDE) && control.check_deadline() {
        return WalkState::Quit;
      }

      let Ok(entry) = entry_result else {
        return WalkState::Continue;
      };
      if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
        return WalkState::Continue;
      }

      let entry_path = entry.path();
      let bucket = if priority_lanes {
        let b = classify_lane(entry_path);
        // Skip lower-priority files once higher-priority buckets already cover `max`.
        if let Some(max) = max_opt {
          let b0 = bucket0_count.load(Ordering::Relaxed);
          if b0 >= max {
            control.truncated.store(true, Ordering::Relaxed);
            control.stopped.store(true, Ordering::Relaxed);
            return WalkState::Quit;
          }
          if b == 2 && b0 + bucket1_count.load(Ordering::Relaxed) >= max {
            return WalkState::Continue;
          }
          if b == 2 && bucket2_count.load(Ordering::Relaxed) >= max {
            return WalkState::Continue;
          }
          if b == 1 && bucket1_count.load(Ordering::Relaxed) >= max {
            return WalkState::Continue;
          }
        }
        b
      } else {
        0
      };

      state.local_searches += 1;
      let mut display_path: Option<String> = None;
      let mut stop_walk = false;
      let mut match_ticks: usize = 0;

      let sink = UTF8(|line_number, line| {
        match_ticks += 1;
        if match_ticks.is_multiple_of(DEADLINE_CHECK_STRIDE) && control.check_deadline() {
          stop_walk = true;
          return Ok(false);
        }
        let path_str = display_path
          .get_or_insert_with(|| relative_display(root, entry_path))
          .clone();
        state.local.push((
          bucket,
          ContentMatch {
            path: path_str,
            line: line_number as u32,
            text: line.to_string(),
          },
        ));

        if priority_lanes {
          if let Some(max) = max_opt {
            match bucket {
              0 => {
                if bucket0_count.fetch_add(1, Ordering::Relaxed) + 1 >= max {
                  control.truncated.store(true, Ordering::Relaxed);
                  control.stopped.store(true, Ordering::Relaxed);
                  stop_walk = true;
                  return Ok(false);
                }
              }
              1 => {
                if bucket1_count.fetch_add(1, Ordering::Relaxed) + 1 >= max {
                  return Ok(false);
                }
              }
              _ => {
                if bucket2_count.fetch_add(1, Ordering::Relaxed) + 1 >= max {
                  return Ok(false);
                }
              }
            }
          }
        } else if control.record_produced() {
          stop_walk = true;
          return Ok(false);
        }

        Ok(true)
      });

      let _ = state.searcher.search_path(matcher, entry_path, sink);
      if stop_walk || control.is_stopped() {
        WalkState::Quit
      } else {
        WalkState::Continue
      }
    })
  });

  let batches = collected.into_inner().unwrap_or_default();
  let mut truncated = control.truncated.load(Ordering::Relaxed);
  let timed_out = control.timed_out.load(Ordering::Relaxed);

  let matches = if priority_lanes {
    let mut b0: Vec<ContentMatch> = Vec::new();
    let mut b1: Vec<ContentMatch> = Vec::new();
    let mut b2: Vec<ContentMatch> = Vec::new();
    for batch in batches {
      for (bucket, item) in batch {
        match bucket {
          0 => b0.push(item),
          1 => b1.push(item),
          _ => b2.push(item),
        }
      }
    }
    let total = b0.len() + b1.len() + b2.len();
    let cap = max_opt.unwrap_or(total);
    if max_opt.is_some() && total >= cap && cap > 0 {
      truncated = true;
    }
    let mut out = Vec::with_capacity(total.min(cap));
    for bucket_vec in [b0, b1, b2] {
      if out.len() >= cap {
        break;
      }
      let remaining = cap - out.len();
      out.extend(bucket_vec.into_iter().take(remaining));
    }
    out
  } else {
    let total: usize = batches.iter().map(|b| b.len()).sum();
    let cap = max_opt.unwrap_or(total);
    if max_opt.is_some() && total >= cap && cap > 0 {
      truncated = true;
    }
    let mut out = Vec::with_capacity(total.min(cap));
    for batch in batches {
      if out.len() >= cap {
        break;
      }
      let remaining = cap - out.len();
      out.extend(batch.into_iter().take(remaining).map(|(_, m)| m));
    }
    out
  };

  let metrics = if options.perf {
    Some(SearchMetrics {
      searches: searches_counter.load(Ordering::Relaxed),
      child_run_ms: start.elapsed().as_secs_f64() * 1000.0,
    })
  } else {
    None
  };

  Ok(ContentSearchOutcome {
    matches,
    truncated,
    timed_out,
    metrics,
  })
}

#[inline]
fn build_searcher() -> Searcher {
  SearcherBuilder::new()
    .line_number(true)
    .binary_detection(BinaryDetection::quit(0))
    .build()
}

fn configure_types(
  builder: &mut WalkBuilder,
  options: &ContentSearchOptions,
) -> Result<(), String> {
  let has_select = options.type_select.as_ref().is_some_and(|v| !v.is_empty());
  let has_negate = options.type_negate.as_ref().is_some_and(|v| !v.is_empty());
  if !has_select && !has_negate {
    return Ok(());
  }

  let mut types = TypesBuilder::new();
  for def in options.type_defs.iter().flatten() {
    types
      .add(&def.name, &def.glob)
      .map_err(|e| format!("invalid type definition: {e}"))?;
  }
  for name in options.type_select.iter().flatten() {
    types.select(name);
  }
  for name in options.type_negate.iter().flatten() {
    types.negate(name);
  }
  let matcher = types
    .build()
    .map_err(|e| format!("failed to build types: {e}"))?;
  builder.types(matcher);
  Ok(())
}

pub fn matches_root_file(root: &Path, root_name: Option<&str>) -> PathBuf {
  match root_name {
    Some(name) => root.join(name),
    None => root.to_path_buf(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::fs;
  use uuid::Uuid;

  fn temp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("atrium-core-content-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
  }

  #[test]
  fn priority_lanes_orders_markdown_then_code_then_other() {
    let root = temp_dir();
    fs::write(root.join("readme.md"), "needle in md\n").unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src").join("app.ts"), "needle in ts\n").unwrap();
    fs::write(root.join("data.json"), "{\"k\":\"needle\"}\n").unwrap();

    let outcome = search_content(&ContentSearchOptions {
      root: root.clone(),
      query: "needle".to_string(),
      regex: false,
      all: true,
      globs: None,
      excludes: None,
      type_defs: None,
      type_select: None,
      type_negate: None,
      max: None,
      timeout_ms: None,
      perf: true,
      root_is_file: false,
      root_name: None,
      priority_lanes: true,
      narrow: None,
    })
    .unwrap();

    let paths: Vec<&str> = outcome.matches.iter().map(|m| m.path.as_str()).collect();
    assert_eq!(paths, vec!["readme.md", "src/app.ts", "data.json"]);
    assert!(!outcome.truncated);
    assert!(!outcome.timed_out);
    assert!(outcome.metrics.is_some());

    let _ = fs::remove_dir_all(root);
  }

  #[test]
  fn timeout_zero_aborts_immediately() {
    let root = temp_dir();
    fs::write(root.join("a.txt"), "needle\n").unwrap();
    let outcome = search_content(&ContentSearchOptions {
      root: root.clone(),
      query: "needle".to_string(),
      regex: false,
      all: true,
      globs: None,
      excludes: None,
      type_defs: None,
      type_select: None,
      type_negate: None,
      max: None,
      timeout_ms: Some(0),
      perf: false,
      root_is_file: false,
      root_name: None,
      priority_lanes: false,
      narrow: None,
    })
    .unwrap();
    assert!(outcome.timed_out);
    assert!(outcome.matches.is_empty());
    let _ = fs::remove_dir_all(root);
  }
}
