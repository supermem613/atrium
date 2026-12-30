use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use grep_regex::RegexMatcherBuilder;
use grep_searcher::sinks::UTF8;
use grep_searcher::SearcherBuilder;
use ignore::gitignore::gitconfig_excludes_path;
use ignore::overrides::OverrideBuilder;
use memchr::memmem;

use crate::search::common::{
  adaptive_walk_threads, build_overrides, normalize_glob_separators, relative_display,
  safe_walk_root,
};
use crate::search::content::{
  search_content, ContentMatch, ContentSearchOptions, ContentSearchOutcome,
};
use crate::search::files::{search_files, FilesSearchOptions, FilesSearchOutcome};
use crate::search::lanes::classify_lane;
use crate::search::narrow::Narrower;
use crate::search::rules::{git_exclude_file, ignore_file_state, mtime_nanos};
use crate::search::SearchMetrics;

const MAX_CACHED_ROOTS: usize = 8;
const MAX_CACHED_FILES_PER_ROOT: usize = 25_000;
const MAX_CACHED_FILE_BYTES: u64 = 2 * 1024 * 1024;
#[cfg(not(test))]
const MAX_TOTAL_CACHE_BYTES: usize = 128 * 1024 * 1024;
/// Small in tests, so that the test of the limit does not write 128 MB.
#[cfg(test)]
const MAX_TOTAL_CACHE_BYTES: usize = 4 * 1024 * 1024;
/// Files up to this size, which includes most source files, are still read in one call.
const BINARY_PROBE_BYTES: u64 = 64 * 1024;
/// How long a root that cannot be cached goes straight to the uncached search. A failed build
/// costs as much as a search (19 ms on a 150 MB root), so one retry in this interval is cheap, and
/// a root that shrinks below the limits becomes cacheable again.
const UNCACHEABLE_RETRY_AFTER: Duration = Duration::from_secs(300);

#[derive(Clone)]
struct CachedFileEntry {
  rel_path: String,
  abs_path: PathBuf,
  lane: u8,
  size: u64,
  mtime_nanos: u128,
  content: Option<Arc<Vec<u8>>>,
}

#[derive(Clone, Copy)]
enum KnownChild {
  Dir,
  File(usize),
  IgnoredDir,
  IgnoredFile,
  /// An entry from `RULE_NAMES` that was there when the tree was built.
  Rules,
}

/// Entries that can carry ignore rules. A new one in a known directory changes what is ignored.
const RULE_NAMES: [&str; 3] = [".gitignore", ".ignore", ".git"];

/// The known children of each entry in `CachedTree::dirs`, by name and in the same order.
type ChildIndex = Vec<HashMap<OsString, KnownChild>>;

#[derive(Clone)]
struct CachedTree {
  root: PathBuf,
  all: bool,
  base_excludes: Vec<String>,
  files: Vec<CachedFileEntry>,
  dirs: Vec<PathBuf>,
  ignore_files: Vec<(PathBuf, u64, u128)>,
  total_bytes: usize,
  contents_loaded: bool,
  /// Built on the first revalidation and shared by later copies of the tree. The set of paths and
  /// their positions only change in a rebuild, which starts with an empty cell.
  children: Arc<OnceLock<ChildIndex>>,
  /// Entries on disk that the ignore rules keep out of the tree. Without them, each revalidation
  /// would take an ignored file for a new one and rebuild the tree. In a narrowed tree these are the
  /// skipped folders.
  ignored: Vec<IgnoredEntry>,
  rule_entries: Vec<PathBuf>,
  /// The global excludes file that the Git config selected when the tree was built.
  global_excludes: Option<PathBuf>,
}

#[derive(Clone, PartialEq, Eq)]
struct IgnoredEntry {
  path: PathBuf,
  is_dir: bool,
}

impl CachedTree {
  fn children(&self) -> &ChildIndex {
    self.children.get_or_init(|| {
      let positions: HashMap<&Path, usize> = self
        .dirs
        .iter()
        .enumerate()
        .map(|(i, dir)| (dir.as_path(), i))
        .collect();
      let mut index: ChildIndex = self.dirs.iter().map(|_| HashMap::new()).collect();
      let dirs = self.dirs.iter().map(|dir| (dir, KnownChild::Dir));
      let files = self
        .files
        .iter()
        .enumerate()
        .map(|(i, file)| (&file.abs_path, KnownChild::File(i)));
      let ignored = self.ignored.iter().map(|entry| {
        let child = if entry.is_dir {
          KnownChild::IgnoredDir
        } else {
          KnownChild::IgnoredFile
        };
        (&entry.path, child)
      });
      let rules = self
        .rule_entries
        .iter()
        .map(|path| (path, KnownChild::Rules));
      for (path, child) in dirs.chain(files).chain(ignored).chain(rules) {
        let parent = path.parent().and_then(|parent| positions.get(parent));
        if let (Some(&parent), Some(name)) = (parent, path.file_name()) {
          index[parent].insert(name.to_os_string(), child);
        }
      }
      index
    })
  }
}

#[derive(Hash, PartialEq, Eq, Clone)]
struct TreeCacheKey {
  root: PathBuf,
  all: bool,
  narrow: bool,
  base_excludes: Vec<String>,
}

struct SessionSearchCache {
  trees: HashMap<TreeCacheKey, Arc<CachedTree>>,
  order: VecDeque<TreeCacheKey>,
  total_bytes: usize,
  /// Roots over the cache limits, keyed with whether the failed build loaded file contents.
  /// A root can be too large to cache with contents and still be cacheable without them.
  uncacheable: HashMap<(TreeCacheKey, bool), Instant>,
}

impl SessionSearchCache {
  fn new() -> Self {
    Self {
      trees: HashMap::with_capacity(MAX_CACHED_ROOTS),
      order: VecDeque::with_capacity(MAX_CACHED_ROOTS),
      total_bytes: 0,
      uncacheable: HashMap::new(),
    }
  }

  fn get(&self, key: &TreeCacheKey) -> Option<Arc<CachedTree>> {
    self.trees.get(key).cloned()
  }

  fn is_uncacheable(&self, key: &TreeCacheKey, load_content: bool) -> bool {
    self
      .uncacheable
      .get(&(key.clone(), load_content))
      .is_some_and(|marked| marked.elapsed() < UNCACHEABLE_RETRY_AFTER)
  }

  fn mark_uncacheable(&mut self, key: TreeCacheKey, load_content: bool) {
    self
      .uncacheable
      .retain(|_, marked| marked.elapsed() < UNCACHEABLE_RETRY_AFTER);
    self.uncacheable.insert((key, load_content), Instant::now());
  }

  fn put(&mut self, key: TreeCacheKey, tree: Arc<CachedTree>) {
    if let Some(old) = self.trees.remove(&key) {
      self.total_bytes = self.total_bytes.saturating_sub(old.total_bytes);
      self.order.retain(|k| k != &key);
    }
    while self.trees.len() >= MAX_CACHED_ROOTS
      || (self.total_bytes + tree.total_bytes > MAX_TOTAL_CACHE_BYTES && !self.order.is_empty())
    {
      if let Some(oldest) = self.order.pop_front() {
        if let Some(removed) = self.trees.remove(&oldest) {
          self.total_bytes = self.total_bytes.saturating_sub(removed.total_bytes);
        }
      } else {
        break;
      }
    }
    self.total_bytes += tree.total_bytes;
    self.order.push_back(key.clone());
    self.trees.insert(key, tree);
  }
}

fn global_search_cache() -> &'static Mutex<SessionSearchCache> {
  static CACHE: OnceLock<Mutex<SessionSearchCache>> = OnceLock::new();
  CACHE.get_or_init(|| Mutex::new(SessionSearchCache::new()))
}

pub fn clear_session_search_cache() {
  if let Ok(mut cache) = global_search_cache().lock() {
    cache.trees.clear();
    cache.order.clear();
    cache.total_bytes = 0;
    cache.uncacheable.clear();
  }
}

/// High-speed freshness-exact cached content search.
///
/// Revalidates every directory via parallel `fs::read_dir` (on Windows, `WIN32_FIND_DATAW`
/// returns `(size, mtime)` with zero per-file `OpenFile` syscalls or AV re-scans), re-reads
/// any modified files immediately, rebuilds on structural/ignore changes, and scans cached
/// buffers across threads with SIMD `memchr::memmem` / `grep_regex`.
pub fn search_content_cached(
  options: &ContentSearchOptions,
  base_excludes: &[String],
) -> Result<ContentSearchOutcome, String> {
  if options.root_is_file
    || options.timeout_ms == Some(0)
    || options.type_defs.is_some()
    || options.type_select.is_some()
    || options.type_negate.is_some()
  {
    return search_content(options);
  }

  let meta = match fs::metadata(&options.root) {
    Ok(m) => m,
    Err(_) => return search_content(options),
  };
  if !meta.is_dir() {
    return search_content(options);
  }

  let canonical_root = fs::canonicalize(&options.root).unwrap_or_else(|_| options.root.clone());
  let globs = normalize_glob_separators(&options.globs);
  if safe_walk_root(&canonical_root, &globs) != canonical_root {
    return search_content(options);
  }

  let key = TreeCacheKey {
    root: canonical_root,
    all: options.all,
    narrow: options.narrow.is_some(),
    base_excludes: base_excludes.to_vec(),
  };

  let start = Instant::now();
  let tree = match obtain_fresh_tree(key, true) {
    Some(tree) => tree,
    None => return search_content(options),
  };
  report_skipped(&tree, &options.narrow);

  scan_cached_tree_content(&tree, options, start)
}

/// High-speed freshness-exact cached file discovery.
pub fn search_files_cached(
  options: &FilesSearchOptions,
  base_excludes: &[String],
) -> Result<FilesSearchOutcome, String> {
  if options.root_is_file || options.timeout_ms == Some(0) {
    return search_files(options);
  }

  let meta = match fs::metadata(&options.root) {
    Ok(m) => m,
    Err(_) => return search_files(options),
  };
  if !meta.is_dir() {
    return search_files(options);
  }

  let canonical_root = fs::canonicalize(&options.root).unwrap_or_else(|_| options.root.clone());
  let globs = normalize_glob_separators(&options.globs);
  if safe_walk_root(&canonical_root, &globs) != canonical_root {
    return search_files(options);
  }

  let key = TreeCacheKey {
    root: canonical_root,
    all: options.all,
    narrow: options.narrow.is_some(),
    base_excludes: base_excludes.to_vec(),
  };

  let start = Instant::now();
  let tree = match obtain_fresh_tree(key, false) {
    Some(tree) => tree,
    None => return search_files(options),
  };
  report_skipped(&tree, &options.narrow);

  scan_cached_tree_files(&tree, options, start)
}

fn report_skipped(tree: &CachedTree, narrow: &Option<Arc<Narrower>>) {
  if let Some(narrow) = narrow {
    narrow.set_skipped_dirs(
      tree
        .ignored
        .iter()
        .map(|entry| entry.path.clone())
        .collect(),
    );
  }
}

/// Returns `None` when the root cannot be cached and the caller must search it directly.
fn obtain_fresh_tree(key: TreeCacheKey, load_content: bool) -> Option<Arc<CachedTree>> {
  let existing = {
    let cache = global_search_cache().lock().ok()?;
    if cache.is_uncacheable(&key, load_content) {
      return None;
    }
    cache.get(&key)
  };
  let tree = refresh_or_build_tree(existing, key.clone(), load_content);
  if tree.is_none() {
    if let Ok(mut cache) = global_search_cache().lock() {
      cache.mark_uncacheable(key, load_content);
    }
  }
  tree
}

fn refresh_or_build_tree(
  existing: Option<Arc<CachedTree>>,
  key: TreeCacheKey,
  load_content: bool,
) -> Option<Arc<CachedTree>> {
  let build = || build_cached_tree_parallel(&key, load_content);
  let (tree, should_store) = match existing {
    Some(cached) => match revalidate_cached_tree(&cached) {
      RevalidateOutcome::Fresh(same) => (same, false),
      RevalidateOutcome::Updated(updated) => (updated, true),
      // An `all` tree has no ignore rules. The new walk itself reports the folders it skipped.
      RevalidateOutcome::NeedsRebuild { .. } if key.all => (build()?, true),
      RevalidateOutcome::NeedsRebuild { maybe_ignored } => {
        let mut rebuilt = build()?;
        let mut ignored = confirm_ignored(&rebuilt, maybe_ignored);
        // One walk can miss a file that an editor replaces at that moment. A second walk must also
        // leave out each new entry before the tree remembers it as ignored.
        if ignored.iter().any(|entry| !cached.ignored.contains(entry)) {
          rebuilt = build()?;
          ignored = confirm_ignored(&rebuilt, ignored);
        }
        if let Some(tree) = Arc::get_mut(&mut rebuilt) {
          tree.ignored = ignored;
        }
        (rebuilt, true)
      }
    },
    None => (build()?, true),
  };

  if should_store {
    if let Ok(mut cache) = global_search_cache().lock() {
      cache.put(key.clone(), Arc::clone(&tree));
    }
  }

  if load_content && !tree.contents_loaded {
    let hydrated = hydrate_tree_contents(&tree)?;
    if let Ok(mut cache) = global_search_cache().lock() {
      cache.put(key, Arc::clone(&hydrated));
    }
    Some(hydrated)
  } else {
    Some(tree)
  }
}

enum RevalidateOutcome {
  Fresh(Arc<CachedTree>),
  Updated(Arc<CachedTree>),
  /// `maybe_ignored` holds entries that were on disk but not in the old tree.
  NeedsRebuild {
    maybe_ignored: Vec<IgnoredEntry>,
  },
}

/// Keeps the candidates that a new walk left out. Each one was on disk before the walk, so if it is
/// still there with the same type, the ignore rules excluded it. A path that is gone now is not
/// kept, because a later file with that name must count as new.
fn confirm_ignored(tree: &CachedTree, candidates: Vec<IgnoredEntry>) -> Vec<IgnoredEntry> {
  if candidates.is_empty() {
    return candidates;
  }
  let dirs = tree.dirs.iter().map(PathBuf::as_path);
  let files = tree.files.iter().map(|file| file.abs_path.as_path());
  let included: HashSet<&Path> = dirs.chain(files).collect();
  candidates
    .into_iter()
    .filter(|entry| {
      !included.contains(entry.path.as_path())
        && fs::symlink_metadata(&entry.path).is_ok_and(|m| m.is_dir() == entry.is_dir)
    })
    .collect()
}

fn build_cached_tree_parallel(key: &TreeCacheKey, load_content: bool) -> Option<Arc<CachedTree>> {
  let TreeCacheKey {
    root,
    all,
    narrow,
    base_excludes,
  } = key;
  let (canonical_root, all) = (root.as_path(), *all);
  // Read before the walk, so that a later change counts as a change.
  let global_excludes = gitconfig_excludes_path();
  let narrower = narrow.then(|| Arc::new(Narrower::default()));
  let mut overrides = OverrideBuilder::new(canonical_root);
  for exclude in base_excludes {
    let normalized = if exclude.starts_with('!') {
      exclude.clone()
    } else {
      format!("!{exclude}")
    };
    overrides.add(&normalized).ok()?;
  }
  let built_overrides = overrides.build().ok()?;

  let mut builder = ignore::WalkBuilder::new(canonical_root);
  builder
    .hidden(!all)
    .ignore(!all)
    .git_ignore(!all)
    .git_global(!all)
    .git_exclude(!all)
    .parents(!all)
    .require_git(false)
    .overrides(built_overrides)
    .threads(adaptive_walk_threads(canonical_root));
  if let Some(narrower) = &narrower {
    narrower.attach(&mut builder);
  }

  let shared_files = Arc::new(Mutex::new(Vec::<CachedFileEntry>::new()));
  let shared_dirs = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
  let shared_ignores = Arc::new(Mutex::new(Vec::<(PathBuf, u64, u128)>::new()));
  let shared_rules = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
  let shared_bytes = Arc::new(AtomicUsize::new(0));
  let shared_count = Arc::new(AtomicUsize::new(0));
  let overflowed = Arc::new(AtomicBool::new(false));

  builder.build_parallel().run(|| {
    let shared_files = Arc::clone(&shared_files);
    let shared_dirs = Arc::clone(&shared_dirs);
    let shared_ignores = Arc::clone(&shared_ignores);
    let shared_rules = Arc::clone(&shared_rules);
    let shared_bytes = Arc::clone(&shared_bytes);
    let shared_count = Arc::clone(&shared_count);
    let overflowed = Arc::clone(&overflowed);
    let walk_root = canonical_root.to_path_buf();

    struct ThreadFlusher {
      files: Vec<CachedFileEntry>,
      dirs: Vec<PathBuf>,
      ignores: Vec<(PathBuf, u64, u128)>,
      shared_files: Arc<Mutex<Vec<CachedFileEntry>>>,
      shared_dirs: Arc<Mutex<Vec<PathBuf>>>,
      shared_ignores: Arc<Mutex<Vec<(PathBuf, u64, u128)>>>,
    }

    impl Drop for ThreadFlusher {
      fn drop(&mut self) {
        if !self.files.is_empty() {
          if let Ok(mut guard) = self.shared_files.lock() {
            guard.append(&mut self.files);
          }
        }
        if !self.dirs.is_empty() {
          if let Ok(mut guard) = self.shared_dirs.lock() {
            guard.append(&mut self.dirs);
          }
        }
        if !self.ignores.is_empty() {
          if let Ok(mut guard) = self.shared_ignores.lock() {
            guard.append(&mut self.ignores);
          }
        }
      }
    }

    let mut flusher = ThreadFlusher {
      files: Vec::new(),
      dirs: Vec::new(),
      ignores: Vec::new(),
      shared_files,
      shared_dirs,
      shared_ignores,
    };

    Box::new(move |entry_res| {
      if overflowed.load(Ordering::Relaxed) {
        return ignore::WalkState::Quit;
      }
      let Ok(entry) = entry_res else {
        return ignore::WalkState::Continue;
      };
      let Some(ft) = entry.file_type() else {
        return ignore::WalkState::Continue;
      };
      let path = entry.path().to_path_buf();
      if ft.is_dir() {
        if !all {
          for name in RULE_NAMES {
            let entry = path.join(name);
            if fs::symlink_metadata(&entry).is_err() {
              continue;
            }
            let rules = if name == ".git" {
              git_exclude_file(&path)
            } else {
              entry.clone()
            };
            flusher.ignores.push(ignore_file_state(rules));
            if let Ok(mut guard) = shared_rules.lock() {
              guard.push(entry);
            }
          }
        }
        flusher.dirs.push(path);
        return ignore::WalkState::Continue;
      }
      if !ft.is_file() {
        return ignore::WalkState::Continue;
      }

      let count = shared_count.fetch_add(1, Ordering::Relaxed) + 1;
      if count > MAX_CACHED_FILES_PER_ROOT {
        overflowed.store(true, Ordering::Relaxed);
        return ignore::WalkState::Quit;
      }

      let Ok(meta) = entry.metadata() else {
        return ignore::WalkState::Continue;
      };
      let size = meta.len();
      let mtime = mtime_nanos(&meta);
      let rel_path = relative_display(&walk_root, &path);
      let lane = classify_lane(&path);

      let content = if load_content && size <= MAX_CACHED_FILE_BYTES {
        match read_text(&path, size) {
          Ok(Some(raw)) => {
            let new_total = shared_bytes.fetch_add(raw.len(), Ordering::Relaxed) + raw.len();
            if new_total > MAX_TOTAL_CACHE_BYTES {
              overflowed.store(true, Ordering::Relaxed);
              return ignore::WalkState::Quit;
            }
            Some(Arc::new(raw))
          }
          _ => None,
        }
      } else {
        None
      };

      flusher.files.push(CachedFileEntry {
        rel_path,
        abs_path: path,
        lane,
        size,
        mtime_nanos: mtime,
        content,
      });

      ignore::WalkState::Continue
    })
  });

  if overflowed.load(Ordering::Acquire) {
    return None;
  }

  let mut files = Arc::try_unwrap(shared_files).ok()?.into_inner().ok()?;
  files.sort_unstable_by(|a, b| a.rel_path.cmp(&b.rel_path));
  let dirs = Arc::try_unwrap(shared_dirs).ok()?.into_inner().ok()?;
  let mut ignore_files = Arc::try_unwrap(shared_ignores).ok()?.into_inner().ok()?;
  if !all {
    ignore_files.extend(outer_ignore_files(canonical_root));
  }
  let mut ignored = Vec::new();
  if let Some(narrower) = &narrower {
    ignore_files.extend(narrower.rule_states());
    let skipped = narrower.skipped_dirs().into_iter();
    ignored.extend(skipped.map(|path| IgnoredEntry { path, is_dir: true }));
  }
  let rule_entries = Arc::try_unwrap(shared_rules).ok()?.into_inner().ok()?;
  let total_bytes = shared_bytes.load(Ordering::Acquire);

  Some(Arc::new(CachedTree {
    root: canonical_root.to_path_buf(),
    all,
    base_excludes: base_excludes.to_vec(),
    files,
    dirs,
    ignore_files,
    total_bytes,
    contents_loaded: load_content,
    children: Arc::new(OnceLock::new()),
    ignored,
    rule_entries,
    global_excludes,
  }))
}

/// Ignore files that apply to the root but are not in a walked directory. An edit to one of them can
/// bring back an entry that the tree remembers as ignored.
fn outer_ignore_files(root: &Path) -> Vec<(PathBuf, u64, u128)> {
  let parents = root.ancestors().skip(1);
  parents
    .flat_map(|dir| {
      [
        dir.join(".gitignore"),
        dir.join(".ignore"),
        git_exclude_file(dir),
      ]
    })
    .chain(gitconfig_excludes_path())
    .map(ignore_file_state)
    .collect()
}

fn hydrate_tree_contents(tree: &CachedTree) -> Option<Arc<CachedTree>> {
  type HydratedChunk = Result<Vec<(usize, Option<Arc<Vec<u8>>>)>, ()>;

  let worker_count = if tree.files.len() < 256 {
    1
  } else {
    thread::available_parallelism()
      .map(|n| n.get())
      .unwrap_or(4)
      .clamp(1, 8)
      .min(tree.files.len())
  };
  let chunk_size = tree.files.len().div_ceil(worker_count);

  let per_worker: Vec<HydratedChunk> = thread::scope(|scope| {
    let mut handles = Vec::with_capacity(worker_count);
    for (chunk_idx, chunk) in tree.files.chunks(chunk_size.max(1)).enumerate() {
      let offset = chunk_idx * chunk_size.max(1);
      handles.push(scope.spawn(move || {
        let mut out = Vec::with_capacity(chunk.len());
        let mut local_total = 0usize;
        for (local_idx, file) in chunk.iter().enumerate() {
          let content = if file.size <= MAX_CACHED_FILE_BYTES {
            match read_text(&file.abs_path, file.size) {
              Ok(Some(raw)) => match local_total.checked_add(raw.len()) {
                Some(updated) if updated <= MAX_TOTAL_CACHE_BYTES => {
                  local_total = updated;
                  Some(Arc::new(raw))
                }
                _ => return Err(()),
              },
              _ => None,
            }
          } else {
            None
          };
          out.push((offset + local_idx, content));
        }
        Ok(out)
      }));
    }
    handles
      .into_iter()
      .map(|handle| match handle.join() {
        Ok(result) => result,
        Err(_) => Err(()),
      })
      .collect()
  });

  let mut hydrated_files = tree.files.clone();
  let mut total_bytes = 0usize;
  for worker in per_worker {
    let entries = worker.ok()?;
    for (idx, content) in entries {
      if let Some(raw) = &content {
        total_bytes = total_bytes.checked_add(raw.len())?;
        if total_bytes > MAX_TOTAL_CACHE_BYTES {
          return None;
        }
      }
      hydrated_files[idx].content = content;
    }
  }

  Some(Arc::new(CachedTree {
    root: tree.root.clone(),
    all: tree.all,
    base_excludes: tree.base_excludes.clone(),
    files: hydrated_files,
    dirs: tree.dirs.clone(),
    ignore_files: tree.ignore_files.clone(),
    total_bytes,
    contents_loaded: true,
    children: Arc::clone(&tree.children),
    ignored: tree.ignored.clone(),
    rule_entries: tree.rule_entries.clone(),
    global_excludes: tree.global_excludes.clone(),
  }))
}

#[derive(Default)]
struct DirChanges {
  seen: usize,
  skipped: usize,
  modified: Vec<(usize, u64, u128)>,
  unknown: Vec<IgnoredEntry>,
}

type DirRevalidateChunk = Result<DirChanges, ()>;

fn revalidate_cached_tree(tree: &Arc<CachedTree>) -> RevalidateOutcome {
  // If the rules changed, nothing that is known about ignored entries still holds.
  let rules_changed = tree
    .ignore_files
    .iter()
    .any(|known| ignore_file_state(known.0.clone()) != *known)
    || (!tree.ignore_files.is_empty() && gitconfig_excludes_path() != tree.global_excludes);
  if rules_changed {
    return RevalidateOutcome::NeedsRebuild {
      maybe_ignored: Vec::new(),
    };
  }

  let children = tree.children();
  let num_dirs = tree.dirs.len();
  let worker_count = thread::available_parallelism()
    .map(|n| n.get())
    .unwrap_or(4)
    .clamp(1, 8)
    .min(num_dirs.max(1));

  let chunk_size = num_dirs.div_ceil(worker_count);
  let mut needs_rebuild = false;
  let mut modified_indices: Vec<(usize, u64, u128)> = Vec::new();
  let mut seen_count = 0usize;
  let mut skipped_count = 0usize;
  let mut unknown: Vec<IgnoredEntry> = Vec::new();

  let results: Vec<DirRevalidateChunk> = thread::scope(|scope| {
    let mut handles = Vec::with_capacity(worker_count);
    let chunks = tree
      .dirs
      .chunks(chunk_size.max(1))
      .zip(children.chunks(chunk_size.max(1)));
    for (dir_chunk, child_chunk) in chunks {
      let all = tree.all;
      let files_ref = &tree.files;

      handles.push(scope.spawn(move || -> DirRevalidateChunk {
        let mut local = DirChanges::default();

        for (dir, known) in dir_chunk.iter().zip(child_chunk) {
          let read_dir = fs::read_dir(dir).map_err(|_| ())?;
          for entry_res in read_dir {
            let entry = entry_res.map_err(|_| ())?;
            let name = entry.file_name();
            if !all
              && RULE_NAMES.iter().any(|rule| name == *rule)
              && !matches!(known.get(&name), Some(KnownChild::Rules))
            {
              return Err(());
            }
            let ft = entry.file_type().map_err(|_| ())?;

            if ft.is_dir() {
              if matches!(known.get(&name), Some(KnownChild::IgnoredDir)) {
                local.skipped += 1;
              }
              if !matches!(
                known.get(&name),
                Some(KnownChild::Dir | KnownChild::IgnoredDir)
              ) {
                if all {
                  return Err(());
                }
                let name_str = name.to_string_lossy();
                if !matches!(
                  name_str.as_ref(),
                  ".git"
                    | ".sd"
                    | "node_modules"
                    | ".copilot"
                    | "dist"
                    | "build"
                    | ".next"
                    | "coverage"
                    | ".cache"
                    | "target"
                ) && !name_str.starts_with('.')
                {
                  local.unknown.push(IgnoredEntry {
                    path: entry.path(),
                    is_dir: true,
                  });
                }
              }
              continue;
            }

            if !ft.is_file() {
              continue;
            }

            if let Some(&KnownChild::File(idx)) = known.get(&name) {
              local.seen += 1;
              let meta = entry.metadata().map_err(|_| ())?;
              let sz = meta.len();
              let mt = mtime_nanos(&meta);
              let prev = &files_ref[idx];
              if prev.size != sz || prev.mtime_nanos != mt {
                local.modified.push((idx, sz, mt));
              }
            } else {
              let name_str = name.to_string_lossy();
              if all {
                return Err(());
              }
              if !name_str.starts_with('.')
                && !matches!(known.get(&name), Some(KnownChild::IgnoredFile))
              {
                local.unknown.push(IgnoredEntry {
                  path: entry.path(),
                  is_dir: false,
                });
              }
            }
          }
        }

        Ok(local)
      }));
    }

    handles
      .into_iter()
      .map(|h| h.join().unwrap_or(Err(())))
      .collect()
  });

  for res in results {
    match res {
      Ok(changes) => {
        seen_count += changes.seen;
        skipped_count += changes.skipped;
        modified_indices.extend(changes.modified);
        unknown.extend(changes.unknown);
      }
      Err(()) => {
        needs_rebuild = true;
        break;
      }
    }
  }

  // A narrowed search reports its skipped folders, so a deleted one must not stay in the list.
  needs_rebuild |= tree.all && skipped_count != tree.ignored.len();
  if needs_rebuild || seen_count != tree.files.len() || !unknown.is_empty() {
    unknown.extend(tree.ignored.iter().cloned());
    return RevalidateOutcome::NeedsRebuild {
      maybe_ignored: unknown,
    };
  }

  if modified_indices.is_empty() {
    return RevalidateOutcome::Fresh(Arc::clone(tree));
  }

  let mut updated_files = tree.files.clone();
  let mut total_bytes = tree.total_bytes;
  for (idx, sz, mt) in modified_indices {
    let entry = &mut updated_files[idx];
    entry.size = sz;
    entry.mtime_nanos = mt;
    if tree.contents_loaded {
      if let Some(old) = &entry.content {
        total_bytes = total_bytes.saturating_sub(old.len());
      }
      entry.content = if sz <= MAX_CACHED_FILE_BYTES {
        match read_text(&entry.abs_path, sz) {
          Ok(Some(raw)) => {
            total_bytes += raw.len();
            Some(Arc::new(raw))
          }
          _ => None,
        }
      } else {
        None
      };
    } else {
      entry.content = None;
      total_bytes = 0;
    }
  }

  RevalidateOutcome::Updated(Arc::new(CachedTree {
    root: tree.root.clone(),
    all: tree.all,
    base_excludes: tree.base_excludes.clone(),
    files: updated_files,
    dirs: tree.dirs.clone(),
    ignore_files: tree.ignore_files.clone(),
    total_bytes,
    contents_loaded: tree.contents_loaded,
    children: Arc::clone(&tree.children),
    ignored: tree.ignored.clone(),
    rule_entries: tree.rule_entries.clone(),
    global_excludes: tree.global_excludes.clone(),
  }))
}

fn scan_cached_tree_files(
  tree: &CachedTree,
  options: &FilesSearchOptions,
  start: Instant,
) -> Result<FilesSearchOutcome, String> {
  let globs = normalize_glob_separators(&options.globs);
  let excludes = normalize_glob_separators(&options.excludes);
  let has_globs = globs.as_ref().is_some_and(|g| !g.is_empty());
  let overrides = if has_globs || excludes.as_ref().is_some_and(|e| !e.is_empty()) {
    Some(build_overrides(&tree.root, &globs, &excludes)?)
  } else {
    None
  };

  let max = options.max.unwrap_or(usize::MAX);
  let mut paths = Vec::new();
  let mut truncated = false;

  for file in &tree.files {
    if let Some(ov) = &overrides {
      let m = ov.matched(&file.rel_path, false);
      if m.is_ignore() || (has_globs && !m.is_whitelist()) {
        continue;
      }
    }
    if paths.len() >= max {
      truncated = true;
      break;
    }
    paths.push(file.rel_path.clone());
  }

  Ok(FilesSearchOutcome {
    paths,
    truncated,
    timed_out: false,
    metrics: if options.perf {
      Some(SearchMetrics {
        searches: 1,
        child_run_ms: start.elapsed().as_secs_f64() * 1000.0,
      })
    } else {
      None
    },
  })
}

fn scan_cached_tree_content(
  tree: &CachedTree,
  options: &ContentSearchOptions,
  start: Instant,
) -> Result<ContentSearchOutcome, String> {
  let globs = normalize_glob_separators(&options.globs);
  let excludes = normalize_glob_separators(&options.excludes);
  let has_globs = globs.as_ref().is_some_and(|g| !g.is_empty());
  let overrides = if has_globs || excludes.as_ref().is_some_and(|e| !e.is_empty()) {
    Some(build_overrides(&tree.root, &globs, &excludes)?)
  } else {
    None
  };

  let max = options.max.unwrap_or(usize::MAX);
  let deadline = options
    .timeout_ms
    .map(|ms| start + std::time::Duration::from_millis(ms));

  let mut candidates: Vec<usize> = Vec::with_capacity(tree.files.len());
  for (idx, file) in tree.files.iter().enumerate() {
    if file.content.is_none() {
      continue;
    }
    if let Some(ov) = &overrides {
      let m = ov.matched(&file.rel_path, false);
      if m.is_ignore() || (has_globs && !m.is_whitelist()) {
        continue;
      }
    }
    candidates.push(idx);
  }

  let regex_matcher = if options.regex {
    let mut mb = RegexMatcherBuilder::new();
    mb.line_terminator(Some(b'\n'));
    Some(
      mb.build(&options.query)
        .map_err(|e| format!("invalid regex: {e}"))?,
    )
  } else {
    None
  };

  if candidates.is_empty() {
    return Ok(ContentSearchOutcome {
      matches: Vec::new(),
      truncated: false,
      timed_out: false,
      metrics: if options.perf {
        Some(SearchMetrics {
          searches: 1,
          child_run_ms: start.elapsed().as_secs_f64() * 1000.0,
        })
      } else {
        None
      },
    });
  }

  let needle_bytes = options.query.as_bytes();
  let use_literal_simd =
    !options.regex && !needle_bytes.is_empty() && !needle_bytes.contains(&b'\n');

  let worker_count = if candidates.len() < 256 {
    1
  } else {
    thread::available_parallelism()
      .map(|n| n.get())
      .unwrap_or(4)
      .clamp(1, 8)
  };
  let chunk_size = candidates.len().div_ceil(worker_count);

  let stop_flag = AtomicBool::new(false);
  let timed_out_flag = AtomicBool::new(false);
  let truncated_flag = AtomicBool::new(false);
  let hit_counter = AtomicUsize::new(0);
  let priority_lanes = options.priority_lanes;

  let per_worker: Vec<Vec<(u8, ContentMatch)>> = thread::scope(|scope| {
    let mut handles = Vec::with_capacity(worker_count);
    for chunk in candidates.chunks(chunk_size.max(1)) {
      let files_ref = &tree.files;
      let regex_ref = regex_matcher.as_ref();
      let stop_ref = &stop_flag;
      let timed_out_ref = &timed_out_flag;
      let truncated_ref = &truncated_flag;
      let counter_ref = &hit_counter;

      handles.push(scope.spawn(move || {
        let mut out = Vec::new();
        let finder = if use_literal_simd {
          Some(memmem::Finder::new(needle_bytes))
        } else {
          None
        };
        let mut searcher = if regex_ref.is_some() || !use_literal_simd {
          Some(
            SearcherBuilder::new()
              .binary_detection(grep_searcher::BinaryDetection::quit(b'\x00'))
              .line_number(true)
              .build(),
          )
        } else {
          None
        };
        let fallback_literal_matcher = if !options.regex && !use_literal_simd {
          let mut mb = RegexMatcherBuilder::new();
          mb.fixed_strings(true);
          mb.line_terminator(Some(b'\n'));
          mb.build(&options.query).ok()
        } else {
          None
        };

        for (tick, &file_idx) in chunk.iter().enumerate() {
          if stop_ref.load(Ordering::Relaxed) {
            break;
          }
          if tick.is_multiple_of(64) {
            if let Some(dl) = deadline {
              if Instant::now() >= dl {
                timed_out_ref.store(true, Ordering::Relaxed);
                stop_ref.store(true, Ordering::Relaxed);
                break;
              }
            }
          }

          let entry = &files_ref[file_idx];
          let Some(buf) = &entry.content else {
            continue;
          };

          if let Some(f) = &finder {
            if f.find(buf).is_none() {
              continue;
            }
            let bytes = buf.as_slice();
            let mut line_num: u32 = 1;
            let mut line_start: usize = 0;
            let mut search_pos: usize = 0;

            while let Some(rel_hit) = f.find(&bytes[search_pos..]) {
              let abs_hit = search_pos + rel_hit;
              let skipped = &bytes[line_start..abs_hit];
              let newlines = memchr::memchr_iter(b'\n', skipped).count();
              if newlines > 0 {
                line_num = line_num.saturating_add(newlines as u32);
                if let Some(last_nl) = memchr::memrchr(b'\n', skipped) {
                  line_start += last_nl + 1;
                }
              }
              let line_end = match memchr::memchr(b'\n', &bytes[abs_hit..]) {
                Some(offset) => abs_hit + offset,
                None => bytes.len(),
              };
              let mut slice = &bytes[line_start..line_end];
              if slice.last() == Some(&b'\r') {
                slice = &slice[..slice.len() - 1];
              }
              let text = String::from_utf8_lossy(slice).into_owned();

              if !priority_lanes {
                let prev = counter_ref.fetch_add(1, Ordering::Relaxed);
                if prev >= max {
                  truncated_ref.store(true, Ordering::Relaxed);
                  stop_ref.store(true, Ordering::Relaxed);
                  break;
                }
              }
              out.push((
                entry.lane,
                ContentMatch {
                  path: entry.rel_path.clone(),
                  line: line_num,
                  text,
                },
              ));

              if line_end < bytes.len() {
                line_start = line_end + 1;
                line_num = line_num.saturating_add(1);
                search_pos = line_start;
              } else {
                break;
              }
            }
          } else if let Some(s) = &mut searcher {
            let matcher = regex_ref.or(fallback_literal_matcher.as_ref());
            if let Some(m) = matcher {
              let _ = s.search_slice(
                m,
                buf.as_slice(),
                UTF8(|line_num, line_text| {
                  if !priority_lanes {
                    let prev = counter_ref.fetch_add(1, Ordering::Relaxed);
                    if prev >= max {
                      truncated_ref.store(true, Ordering::Relaxed);
                      stop_ref.store(true, Ordering::Relaxed);
                      return Ok(false);
                    }
                  }
                  let trimmed = line_text.trim_end_matches(['\r', '\n']).to_string();
                  out.push((
                    entry.lane,
                    ContentMatch {
                      path: entry.rel_path.clone(),
                      line: line_num as u32,
                      text: trimmed,
                    },
                  ));
                  Ok(true)
                }),
              );
            }
          }
        }
        out
      }));
    }

    handles
      .into_iter()
      .map(|h| h.join().unwrap_or_default())
      .collect()
  });

  let timed_out = timed_out_flag.load(Ordering::Acquire);
  let mut truncated = truncated_flag.load(Ordering::Acquire);

  let matches = if priority_lanes {
    let mut md = Vec::new();
    let mut code = Vec::new();
    let mut other = Vec::new();
    for worker_vec in per_worker {
      for (lane, m) in worker_vec {
        match lane {
          0 => md.push(m),
          1 => code.push(m),
          _ => other.push(m),
        }
      }
    }
    let total = md.len() + code.len() + other.len();
    if total > max {
      truncated = true;
    }
    let mut combined = Vec::with_capacity(total.min(max));
    for m in md.into_iter().chain(code).chain(other) {
      if combined.len() >= max {
        truncated = true;
        break;
      }
      combined.push(m);
    }
    combined
  } else {
    let mut combined = Vec::new();
    for worker_vec in per_worker {
      for (_, m) in worker_vec {
        if combined.len() >= max {
          truncated = true;
          break;
        }
        combined.push(m);
      }
    }
    combined
  };

  Ok(ContentSearchOutcome {
    matches,
    truncated,
    timed_out,
    metrics: if options.perf {
      Some(SearchMetrics {
        searches: 1,
        child_run_ms: start.elapsed().as_secs_f64() * 1000.0,
      })
    } else {
      None
    },
  })
}

/// Reads a file for the content cache. Returns `None` for a binary file, which is one that has a
/// NUL byte anywhere. Most binary files have one in the first block, so the rest is not read.
fn read_text(path: &Path, size: u64) -> io::Result<Option<Vec<u8>>> {
  let mut file = fs::File::open(path)?;
  let mut raw = Vec::with_capacity(size as usize + 1);
  if size > BINARY_PROBE_BYTES {
    file
      .by_ref()
      .take(BINARY_PROBE_BYTES)
      .read_to_end(&mut raw)?;
    if memchr::memchr(0, &raw).is_some() {
      return Ok(None);
    }
  }
  let probed = raw.len();
  file.read_to_end(&mut raw)?;
  Ok(memchr::memchr(0, &raw[probed..]).is_none().then_some(raw))
}

#[cfg(test)]
mod tests {
  use super::*;
  use uuid::Uuid;

  /// The cache is global to the process, and tests clear it, so cache tests run one at a time.
  fn exclusive_cache() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_session_search_cache();
    guard
  }

  fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("atrium-search-cache-{name}-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).expect("create dir");
    dir
  }

  #[test]
  fn cached_search_detects_edits_and_new_files_immediately() {
    let _cache = exclusive_cache();
    let dir = temp_dir("fresh");
    let f1 = dir.join("alpha.rs");
    fs::write(&f1, "fn hello() {}\n").expect("write");

    let req = ContentSearchOptions {
      root: dir.clone(),
      query: "NEEDLE_V2".to_string(),
      regex: false,
      all: true,
      globs: None,
      excludes: None,
      type_defs: None,
      type_select: None,
      type_negate: None,
      max: Some(50),
      timeout_ms: Some(10_000),
      perf: false,
      root_is_file: false,
      root_name: None,
      priority_lanes: true,
      narrow: None,
    };

    let first = search_content_cached(&req, &[]).expect("first");
    assert_eq!(first.matches.len(), 0);

    fs::write(&f1, "fn hello() { /* NEEDLE_V2 */ }\n").expect("edit");
    let second = search_content_cached(&req, &[]).expect("second");
    assert_eq!(second.matches.len(), 1);
    assert_eq!(second.matches[0].path, "alpha.rs");
    assert_eq!(second.matches[0].line, 1);

    let f2 = dir.join("beta.md");
    fs::write(&f2, "# Docs\nNEEDLE_V2 here\n").expect("write f2");
    let third = search_content_cached(&req, &[]).expect("third");
    assert_eq!(third.matches.len(), 2);
    assert_eq!(third.matches[0].path, "beta.md");
    assert_eq!(third.matches[1].path, "alpha.rs");

    let _ = fs::remove_dir_all(&dir);
  }

  #[test]
  fn root_over_the_byte_limit_is_marked_once_and_edits_stay_visible() {
    let _cache = exclusive_cache();
    let dir = temp_dir("oversize");
    let body = "x".repeat(MAX_CACHED_FILE_BYTES as usize);
    for i in 0..=(MAX_TOTAL_CACHE_BYTES / body.len()) {
      fs::write(dir.join(format!("part{i}.txt")), &body).expect("write part");
    }
    let key = TreeCacheKey {
      root: fs::canonicalize(&dir).expect("canonical root"),
      all: true,
      narrow: false,
      base_excludes: Vec::new(),
    };
    assert!(obtain_fresh_tree(key.clone(), true).is_none());
    let marked = |load_content| {
      global_search_cache()
        .lock()
        .expect("cache")
        .is_uncacheable(&key, load_content)
    };
    assert!(marked(true));
    assert!(!marked(false), "a metadata-only tree must stay cacheable");
    assert!(obtain_fresh_tree(key.clone(), false).is_some());

    let request = ContentSearchOptions {
      root: dir.clone(),
      query: "NEW_NEEDLE".to_string(),
      regex: false,
      all: true,
      globs: None,
      excludes: None,
      type_defs: None,
      type_select: None,
      type_negate: None,
      max: Some(5),
      timeout_ms: Some(10_000),
      perf: false,
      root_is_file: false,
      root_name: None,
      priority_lanes: true,
      narrow: None,
    };
    assert!(search_content_cached(&request, &[])
      .expect("search")
      .matches
      .is_empty());
    fs::write(dir.join("added.txt"), "NEW_NEEDLE\n").expect("write");
    let found = search_content_cached(&request, &[])
      .expect("search")
      .matches;
    assert_eq!(found.len(), 1);
    let _ = fs::remove_dir_all(&dir);
  }

  #[test]
  fn read_text_keeps_whole_text_and_rejects_a_nul_at_any_position() {
    let dir = temp_dir("read-text");
    let path = dir.join("sample");
    let probe = BINARY_PROBE_BYTES as usize;
    for len in [0, 1, probe, probe + 1, 3 * probe] {
      let text = vec![b'a'; len];
      fs::write(&path, &text).expect("write text");
      let read = read_text(&path, len as u64).expect("read text");
      assert_eq!(read.as_deref(), Some(text.as_slice()), "length {len}");
      for nul_at in [0, probe - 1, probe, len.saturating_sub(1)] {
        if nul_at < len {
          let mut binary = text.clone();
          binary[nul_at] = 0;
          fs::write(&path, &binary).expect("write binary");
          let read = read_text(&path, len as u64).expect("read binary");
          assert_eq!(read, None, "length {len}, NUL at {nul_at}");
        }
      }
    }
    let _ = fs::remove_dir_all(&dir);
  }

  #[test]
  fn gitignored_entries_do_not_force_a_rebuild_and_stay_exact() {
    let _cache = exclusive_cache();
    let dir = temp_dir("ignored");
    fs::write(dir.join(".gitignore"), "*.log\nout/\n").expect("write");
    fs::write(dir.join("a.rs"), "NEEDLE\n").expect("write");
    fs::write(dir.join("b.log"), "NEEDLE\n").expect("write");
    fs::create_dir_all(dir.join("out")).expect("create out");
    fs::write(dir.join("out/c.rs"), "NEEDLE\n").expect("write");
    let key = TreeCacheKey {
      root: fs::canonicalize(&dir).expect("canonical root"),
      all: false,
      narrow: false,
      base_excludes: Vec::new(),
    };
    let refresh = || obtain_fresh_tree(key.clone(), true).expect("tree");
    let names = |tree: &CachedTree| -> Vec<String> {
      tree.files.iter().map(|f| f.rel_path.clone()).collect()
    };

    refresh();
    let learned = refresh();
    let reused = refresh();
    assert!(
      Arc::ptr_eq(&learned, &reused),
      "an unchanged tree must be reused"
    );
    assert_eq!(names(&reused), ["a.rs"]);

    // A file that is not ignored must appear at once, also when an ignored one arrives with it.
    fs::write(dir.join("d.rs"), "NEEDLE\n").expect("write");
    fs::write(dir.join("e.log"), "NEEDLE\n").expect("write");
    assert_eq!(names(&refresh()), ["a.rs", "d.rs"]);

    // "out/" only matches a directory, so a file with that name is not ignored.
    fs::remove_dir_all(dir.join("out")).expect("remove out");
    fs::write(dir.join("out"), "NEEDLE\n").expect("write");
    assert_eq!(names(&refresh()), ["a.rs", "d.rs", "out"]);

    // New ignore rules must bring back files that the old rules hid.
    fs::write(dir.join(".gitignore"), "out\n").expect("write");
    assert_eq!(names(&refresh()), ["a.rs", "b.log", "d.rs", "e.log"]);
    let _ = fs::remove_dir_all(&dir);
  }

  #[test]
  fn an_edit_to_a_parent_ignore_file_brings_back_hidden_files() {
    let _cache = exclusive_cache();
    let dir = temp_dir("parent-ignore");
    let root = dir.join("root");
    fs::create_dir_all(&root).expect("create root");
    fs::write(dir.join(".gitignore"), "*.log\n").expect("write");
    fs::write(root.join("a.rs"), "NEEDLE\n").expect("write");
    fs::write(root.join("b.log"), "NEEDLE\n").expect("write");
    let key = TreeCacheKey {
      root: fs::canonicalize(&root).expect("canonical root"),
      all: false,
      narrow: false,
      base_excludes: Vec::new(),
    };
    let count = || {
      obtain_fresh_tree(key.clone(), true)
        .expect("tree")
        .files
        .len()
    };
    assert_eq!([count(), count(), count()], [1, 1, 1]);
    fs::write(dir.join(".gitignore"), "\n").expect("edit");
    assert_eq!(count(), 2);
    let _ = fs::remove_dir_all(&dir);
  }

  fn ignore_aware_names(root: &Path) -> Vec<String> {
    let key = TreeCacheKey {
      root: fs::canonicalize(root).expect("canonical root"),
      all: false,
      narrow: false,
      base_excludes: Vec::new(),
    };
    let tree = obtain_fresh_tree(key, true).expect("tree");
    tree.files.iter().map(|f| f.rel_path.clone()).collect()
  }

  #[test]
  fn a_new_nested_ignore_file_takes_effect_at_once() {
    let _cache = exclusive_cache();
    let dir = temp_dir("new-rules");
    fs::create_dir_all(dir.join("sub")).expect("create sub");
    fs::write(dir.join(".gitignore"), "*.log\n").expect("write");
    for name in ["x.log", "sub/b.log", "sub/secret.txt"] {
      fs::write(dir.join(name), "NEEDLE\n").expect("write");
    }
    for _ in 0..3 {
      assert_eq!(ignore_aware_names(&dir), ["sub/secret.txt"]);
    }
    fs::write(dir.join("sub/.gitignore"), "!*.log\nsecret.txt\n").expect("write");
    assert_eq!(ignore_aware_names(&dir), ["sub/b.log"]);
    let _ = fs::remove_dir_all(&dir);
  }

  #[test]
  fn an_edit_to_a_git_exclude_file_takes_effect_at_once() {
    let _cache = exclusive_cache();
    let dir = temp_dir("exclude");
    // "nested" is a normal repo. "linked" is a worktree whose rules live in a common directory.
    let nested_rules = dir.join("root/nested/.git/info/exclude");
    let common_rules = dir.join("main/.git/info/exclude");
    let link = dir.join("main/.git/worktrees/linked");
    for path in [&nested_rules, &common_rules] {
      fs::create_dir_all(path.parent().expect("parent")).expect("create info");
      fs::write(path, "*.log\n").expect("write rules");
    }
    fs::create_dir_all(&link).expect("create link");
    fs::write(link.join("commondir"), "../..\n").expect("write commondir");
    fs::create_dir_all(dir.join("root/linked")).expect("create linked");
    fs::write(
      dir.join("root/linked/.git"),
      format!("gitdir: {}\n", link.display()),
    )
    .expect("write");
    for name in ["nested/a.log", "linked/b.log"] {
      fs::write(dir.join("root").join(name), "NEEDLE\n").expect("write");
    }
    let root = dir.join("root");
    for _ in 0..3 {
      assert!(ignore_aware_names(&root).is_empty());
    }
    fs::write(&nested_rules, "\n").expect("edit");
    assert_eq!(ignore_aware_names(&root), ["nested/a.log"]);
    fs::write(&common_rules, "\n").expect("edit");
    assert_eq!(ignore_aware_names(&root), ["linked/b.log", "nested/a.log"]);
    let _ = fs::remove_dir_all(&dir);
  }

  #[test]
  fn find_files_populates_metadata_without_loading_contents_and_grep_hydrates_lazily() {
    let _cache = exclusive_cache();
    let dir = temp_dir("lazy");
    let file = dir.join("alpha.rs");
    fs::write(&file, "before\n").expect("write");

    let files_req = FilesSearchOptions {
      root: dir.clone(),
      all: true,
      globs: None,
      excludes: None,
      max: Some(50),
      timeout_ms: Some(10_000),
      perf: false,
      root_is_file: false,
      root_name: None,
      narrow: None,
    };

    let found = search_files_cached(&files_req, &[]).expect("find files");
    assert_eq!(found.paths, vec!["alpha.rs"]);

    let canonical_root = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
    let key = TreeCacheKey {
      root: canonical_root.clone(),
      all: true,
      narrow: false,
      base_excludes: Vec::new(),
    };
    let cached = global_search_cache()
      .lock()
      .ok()
      .and_then(|cache| cache.get(&key))
      .expect("cached tree");
    assert!(!cached.contents_loaded);
    assert_eq!(cached.total_bytes, 0);
    assert!(cached.files.iter().all(|entry| entry.content.is_none()));

    fs::write(&file, "NEEDLE_EDITED\n").expect("edit");
    let found = search_files_cached(&files_req, &[]).expect("find files after edit");
    assert_eq!(found.paths, vec!["alpha.rs"]);

    let cached = global_search_cache()
      .lock()
      .ok()
      .and_then(|cache| cache.get(&key))
      .expect("revalidated cached tree");
    assert!(!cached.contents_loaded);
    assert_eq!(cached.total_bytes, 0);
    assert!(cached.files.iter().all(|entry| entry.content.is_none()));

    let content_req = ContentSearchOptions {
      root: dir.clone(),
      query: "NEEDLE_EDITED".to_string(),
      regex: false,
      all: true,
      globs: None,
      excludes: None,
      type_defs: None,
      type_select: None,
      type_negate: None,
      max: Some(50),
      timeout_ms: Some(10_000),
      perf: false,
      root_is_file: false,
      root_name: None,
      priority_lanes: true,
      narrow: None,
    };

    let searched = search_content_cached(&content_req, &[]).expect("grep after hydration");
    assert_eq!(searched.matches.len(), 1);
    assert_eq!(searched.matches[0].path, "alpha.rs");

    let hydrated = global_search_cache()
      .lock()
      .ok()
      .and_then(|cache| cache.get(&key))
      .expect("hydrated cached tree");
    assert!(hydrated.contents_loaded);
    assert!(hydrated.total_bytes > 0);

    let _ = fs::remove_dir_all(&dir);
  }
}
