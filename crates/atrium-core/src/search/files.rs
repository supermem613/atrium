use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use ignore::{WalkBuilder, WalkState};

use crate::search::common::{
  adaptive_walk_threads, build_overrides, configure_ignore, normalize_glob_separators,
  relative_display, safe_walk_root, SharedControl, DEADLINE_CHECK_STRIDE,
};
use crate::search::narrow::Narrower;
use crate::search::SearchMetrics;

#[derive(Debug, Clone)]
pub struct FilesSearchOptions {
  pub root: PathBuf,
  pub all: bool,
  pub globs: Option<Vec<String>>,
  pub excludes: Option<Vec<String>>,
  pub max: Option<usize>,
  pub timeout_ms: Option<u64>,
  pub perf: bool,
  pub root_is_file: bool,
  pub root_name: Option<String>,
  /// Skips generated folders. `None` searches every folder that the other options allow.
  pub narrow: Option<Arc<Narrower>>,
}

#[derive(Debug, Clone)]
pub struct FilesSearchOutcome {
  pub paths: Vec<String>,
  pub truncated: bool,
  pub timed_out: bool,
  pub metrics: Option<SearchMetrics>,
}

pub fn search_files(options: &FilesSearchOptions) -> Result<FilesSearchOutcome, String> {
  let start = Instant::now();
  let base_dir = &options.root;
  let globs = normalize_glob_separators(&options.globs);
  let excludes = normalize_glob_separators(&options.excludes);

  let overrides = build_overrides(base_dir, &globs, &excludes)?;
  let control = SharedControl::new(start, options.timeout_ms, options.max);

  if control.is_stopped() {
    return Ok(FilesSearchOutcome {
      paths: Vec::new(),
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
      Some(name) => base_dir.join(name),
      None => base_dir.clone(),
    }
  } else {
    safe_walk_root(base_dir, &globs)
  };

  let mut builder = WalkBuilder::new(&walk_root);
  builder.overrides(overrides);
  configure_ignore(&mut builder, options.all);
  if let Some(narrow) = &options.narrow {
    narrow.attach(&mut builder);
  }

  let threads = if options.root_is_file {
    1
  } else {
    adaptive_walk_threads(&walk_root)
  };

  // Single-file or tiny-subtree fast path avoids thread-pool spawn overhead.
  if threads == 1 {
    let mut paths: Vec<String> = Vec::new();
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
      paths.push(relative_display(base_dir, entry.path()));
      if control.record_produced() {
        break;
      }
    }
    if let Some(max) = options.max {
      if paths.len() > max {
        paths.truncate(max);
      }
    }
    return Ok(FilesSearchOutcome {
      metrics: if options.perf {
        Some(SearchMetrics {
          searches: paths.len() as u32,
          child_run_ms: start.elapsed().as_secs_f64() * 1000.0,
        })
      } else {
        None
      },
      paths,
      truncated: control.truncated.load(Ordering::Relaxed),
      timed_out: control.timed_out.load(Ordering::Relaxed),
    });
  }

  let collected: Mutex<Vec<Vec<String>>> = Mutex::new(Vec::new());
  builder.threads(threads);

  builder.build_parallel().run(|| {
    struct WorkerState<'a> {
      local: Vec<String>,
      ticks: usize,
      collected: &'a Mutex<Vec<Vec<String>>>,
    }

    impl Drop for WorkerState<'_> {
      fn drop(&mut self) {
        if !self.local.is_empty() {
          if let Ok(mut guard) = self.collected.lock() {
            guard.push(std::mem::take(&mut self.local));
          }
        }
      }
    }

    let mut state = WorkerState {
      local: Vec::new(),
      ticks: 0,
      collected: &collected,
    };

    let control = &control;
    Box::new(move |entry_result| {
      if control.is_stopped() {
        return WalkState::Quit;
      }
      state.ticks += 1;
      if state.ticks.is_multiple_of(DEADLINE_CHECK_STRIDE) && control.check_deadline() {
        return WalkState::Quit;
      }
      let Ok(entry) = entry_result else {
        return WalkState::Continue;
      };
      if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
        return WalkState::Continue;
      }
      state.local.push(relative_display(base_dir, entry.path()));
      if control.record_produced() {
        WalkState::Quit
      } else {
        WalkState::Continue
      }
    })
  });

  let batches = collected.into_inner().unwrap_or_default();
  let total: usize = batches.iter().map(|b| b.len()).sum();
  let cap = options.max.unwrap_or(total);
  let mut truncated = control.truncated.load(Ordering::Relaxed);
  if options.max.is_some() && total >= cap && cap > 0 {
    truncated = true;
  }

  let mut paths = Vec::with_capacity(total.min(cap));
  for batch in batches {
    if paths.len() >= cap {
      break;
    }
    let remaining = cap - paths.len();
    paths.extend(batch.into_iter().take(remaining));
  }

  let metrics = if options.perf {
    Some(SearchMetrics {
      searches: paths.len() as u32,
      child_run_ms: start.elapsed().as_secs_f64() * 1000.0,
    })
  } else {
    None
  };

  Ok(FilesSearchOutcome {
    paths,
    truncated,
    timed_out: control.timed_out.load(Ordering::Relaxed),
    metrics,
  })
}
