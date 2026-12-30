//! Decides which generated folders a broad search can skip.
//!
//! A folder is skipped only with proof that it holds no source: its name is never used for source,
//! or Git ignores it. The caller gets the list of skipped folders, so that it can report them and
//! search them when nothing else matched.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::{Match, WalkBuilder};

use crate::search::common::relative_display;
use crate::search::lanes::CODE_EXTS;
use crate::search::rules::{git_exclude_file, ignore_file_state};

/// Build output names that people also use for source folders, so Git must also ignore them.
const BUILD_NAMES: [&str; 6] = ["dist", "build", "target", ".next", "coverage", ".cache"];
const FIXED_NAMES: [&str; 3] = ["node_modules", ".git", ".sd"];
/// A glob that needs more expansion steps than this is not analyzed. The search stays complete.
/// The largest of 1672 globs in logged sessions needed 22 steps.
const MAX_GLOB_ALTERNATIVES: usize = 64;

type RuleState = (PathBuf, u64, u128);

#[derive(Debug, Default)]
pub struct Narrower {
  root: PathBuf,
  skipped: Mutex<Vec<PathBuf>>,
  matchers: Mutex<HashMap<PathBuf, Arc<Gitignore>>>,
  /// The state of each file that a decision used, so that a cached tree can detect a rule change.
  rules: Mutex<HashMap<PathBuf, RuleState>>,
}

impl Narrower {
  /// Returns `None` when the caller already points into a generated folder, through the root or
  /// the glob. Such a search must include everything.
  pub fn for_search(root: &Path, glob: Option<&str>) -> Option<Arc<Self>> {
    if glob.is_some_and(names_generated_folder) {
      return None;
    }
    let canonical = fs::canonicalize(root).ok()?;
    let narrower = Self {
      root: root.to_path_buf(),
      ..Self::default()
    };
    // Stop at the repository. A sidequest is a repository below a folder with the name `.sd`.
    for dir in canonical.ancestors() {
      if dir.join(".git").exists() {
        break;
      }
      if narrower.is_generated(dir) {
        return None;
      }
    }
    Some(Arc::new(narrower))
  }

  pub(crate) fn attach(self: &Arc<Self>, builder: &mut WalkBuilder) {
    let narrower = Arc::clone(self);
    builder.filter_entry(move |entry| {
      let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
      if entry.depth() == 0 || !is_dir || !narrower.is_generated(entry.path()) {
        return true;
      }
      if let Ok(mut skipped) = narrower.skipped.lock() {
        skipped.push(entry.path().to_path_buf());
      }
      false
    });
  }

  pub(crate) fn skipped_dirs(&self) -> Vec<PathBuf> {
    self.skipped.lock().map(|s| s.clone()).unwrap_or_default()
  }

  pub(crate) fn set_skipped_dirs(&self, dirs: Vec<PathBuf>) {
    if let Ok(mut skipped) = self.skipped.lock() {
      *skipped = dirs;
    }
  }

  pub(crate) fn rule_states(&self) -> Vec<RuleState> {
    let rules = self.rules.lock();
    rules
      .map(|r| r.values().cloned().collect())
      .unwrap_or_default()
  }

  /// The skipped folders, relative to the root. Build folders come first, because a wrong decision
  /// is more likely there than for `node_modules`. Leaves out each folder that `excludes`
  /// removes at any depth, because the caller already knows about those.
  pub fn skipped(&self, excludes: &[String]) -> Vec<String> {
    let canonical = fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
    let excluded: Vec<&str> = excludes.iter().filter_map(|e| excluded_name(e)).collect();
    let mut out: Vec<String> = self
      .skipped_dirs()
      .iter()
      .filter(|dir| {
        let name = dir.file_name().and_then(|n| n.to_str());
        !name.is_some_and(|name| excluded.contains(&name))
      })
      .map(|dir| {
        let base = if dir.starts_with(&canonical) {
          &canonical
        } else {
          &self.root
        };
        relative_display(base, dir)
      })
      .collect();
    out.sort_by_cached_key(|dir| (dir.ends_with("node_modules"), dir.clone()));
    out
  }

  fn is_generated(&self, dir: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
      return false;
    };
    match name {
      "node_modules" | ".git" => true,
      // Soda metadata sits next to `.git`. Another `.sd` folder can hold whole worktrees.
      ".sd" => dir.with_file_name(".git").exists(),
      _ => BUILD_NAMES.contains(&name) && self.is_gitignored(dir),
    }
  }

  fn is_gitignored(&self, dir: &Path) -> bool {
    // The root can contain `..`, and then the folders in the given path are not the real parents.
    let Ok(dir) = fs::canonicalize(dir) else {
      return false;
    };
    let dir = dir.as_path();
    let repo = dir.ancestors().skip(1).find(|parent| {
      let dot_git = parent.join(".git");
      self.record(&dot_git);
      dot_git.exists()
    });
    let Some(repo) = repo else {
      return false;
    };
    let mut chain: Vec<&Path> = dir.ancestors().take_while(|path| *path != repo).collect();
    chain.reverse();
    // Git does not look below an ignored folder, so the first ignored parent decides.
    chain.into_iter().any(|path| self.matches_rules(repo, path))
  }

  /// Applies the rule files in Git's order: the nearest `.gitignore` first, then `info/exclude`,
  /// then the global file.
  fn matches_rules(&self, repo: &Path, path: &Path) -> bool {
    let parents = path
      .ancestors()
      .skip(1)
      .take_while(|dir| dir.starts_with(repo));
    let nested = parents.map(|dir| (dir, dir.join(".gitignore")));
    let outer = std::iter::once(git_exclude_file(repo))
      .chain(ignore::gitignore::gitconfig_excludes_path())
      .map(|file| (repo, file));
    for (base, file) in nested.chain(outer) {
      match self.matcher(base, &file).matched(path, true) {
        Match::Ignore(_) => return true,
        Match::Whitelist(_) => return false,
        Match::None => {}
      }
    }
    false
  }

  fn matcher(&self, base: &Path, file: &Path) -> Arc<Gitignore> {
    // The state must be older than the content, so that an edit in between counts as a change.
    self.record(file);
    let key = base.join(file);
    if let Some(known) = self.matchers.lock().ok().and_then(|m| m.get(&key).cloned()) {
      return known;
    }
    let mut builder = GitignoreBuilder::new(base);
    if file.is_file() {
      builder.add(file);
    }
    let built = Arc::new(builder.build().unwrap_or_else(|_| Gitignore::empty()));
    if let Ok(mut matchers) = self.matchers.lock() {
      matchers.insert(key, Arc::clone(&built));
    }
    built
  }

  fn record(&self, file: &Path) {
    if let Ok(mut rules) = self.rules.lock() {
      if !rules.contains_key(file) {
        rules.insert(file.to_path_buf(), ignore_file_state(file.to_path_buf()));
      }
    }
  }
}

/// True when every file that the glob can match has a code extension.
pub fn glob_is_code_only(glob: &str) -> bool {
  let is_code = |extension: &str| {
    CODE_EXTS
      .iter()
      .any(|code| extension.eq_ignore_ascii_case(code))
  };
  !glob.starts_with('!')
    && expand_braces(glob).is_some_and(|globs| {
      globs.iter().all(|glob| {
        let name = glob.rsplit('/').next().unwrap_or_default();
        name
          .rsplit_once('.')
          .is_some_and(|(_, extension)| is_code(extension))
      })
    })
}

/// True when a part of the glob is the name of a generated folder or a pattern for one, such as
/// `dist` or `node_mod*`. A part without letters, such as `*`, names nothing.
fn names_generated_folder(glob: &str) -> bool {
  // A glob that cannot be analyzed must not limit the search.
  let Some(globs) = expand_braces(glob) else {
    return true;
  };
  let mut parts = globs.iter().flat_map(|glob| glob.split('/'));
  parts.any(|part| part.chars().any(char::is_alphanumeric) && matches_generated_name(part))
}

fn matches_generated_name(part: &str) -> bool {
  let mut builder = GitignoreBuilder::new("");
  let valid = builder.case_insensitive(true).is_ok() && builder.add_line(None, part).is_ok();
  // The search reports a bad pattern. Here it only means that nothing is known about it.
  let Ok(matcher) = builder.build() else {
    return true;
  };
  let mut names = BUILD_NAMES.iter().chain(&FIXED_NAMES);
  !valid || names.any(|name| !matcher.matched(name, true).is_none())
}

/// Lists the globs without braces that a glob stands for, with `/` as the separator. Returns `None`
/// for unbalanced braces and for more than `MAX_GLOB_ALTERNATIVES` steps.
fn expand_braces(glob: &str) -> Option<Vec<String>> {
  let mut pending = vec![glob.replace('\\', "/")];
  let mut expanded = Vec::new();
  for _ in 0..MAX_GLOB_ALTERNATIVES {
    let Some(glob) = pending.pop() else {
      return Some(expanded);
    };
    // Expand the first innermost group. Later rounds expand the others.
    let Some(close) = glob.find('}') else {
      if glob.contains('{') {
        return None;
      }
      expanded.push(glob);
      continue;
    };
    let open = glob[..close].rfind('{')?;
    for part in glob[open + 1..close].split(',') {
      pending.push(format!("{}{part}{}", &glob[..open], &glob[close + 1..]));
    }
  }
  pending.is_empty().then_some(expanded)
}

/// The folder name in an exclude pattern that removes the folder at any depth.
fn excluded_name(exclude: &str) -> Option<&str> {
  let pattern = exclude.trim_start_matches('!');
  let name = match pattern.strip_prefix("**/") {
    Some(rest) => rest.strip_suffix("/**").unwrap_or(rest),
    None => pattern,
  };
  (!name.contains(['/', '\\', '*'])).then_some(name)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn only_globs_that_are_certain_to_match_code_count_as_code() {
    for glob in [
      "**/*.rs",
      "*.{ts,tsx}",
      "src\\**\\*.test.ts",
      "{a/*.py,b/*.go}",
      "src/main.RS",
    ] {
      assert!(glob_is_code_only(glob), "{glob}");
    }
    for glob in [
      "*",
      "**/*.{ts,json}",
      "*.md",
      "!*.rs",
      "src/**",
      "*.[jt]s",
      "*.ts*",
      "Makefile",
      "*.rs}",
    ] {
      assert!(!glob_is_code_only(glob), "{glob}");
    }
  }

  #[test]
  fn a_glob_that_can_name_a_generated_folder_is_recognized() {
    for glob in [
      "dist/**",
      "**/{lib,dist}/*.js",
      "node_mod*/**",
      "**\\Target\\*",
      "a/.git/HEAD",
      "{node,bower}_modules/**",
      "dis{t,k}/*",
    ] {
      assert!(names_generated_folder(glob), "{glob}");
    }
    for glob in [
      "**/*",
      "**/*.ts",
      "src/**",
      ".github/**",
      ".gitignore",
      "**/builder/*.rs",
      "**/.*",
    ] {
      assert!(!names_generated_folder(glob), "{glob}");
    }
  }

  #[test]
  fn a_root_with_parent_segments_uses_the_real_path() {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let name = format!("atrium-narrow-dots-{}", nanos.expect("time").as_nanos());
    let repo = std::env::temp_dir().join(name);
    for dir in [".git", "pkg/dist", "pkg/src/build"] {
      fs::create_dir_all(repo.join(dir)).expect("create");
    }
    fs::write(repo.join(".gitignore"), "dist\n").expect("write");
    let narrower = Narrower::default();
    assert!(narrower.is_generated(&repo.join("pkg/dist")));
    assert!(!narrower.is_generated(&repo.join("pkg/dist/../src/build")));
    let _ = fs::remove_dir_all(&repo);
  }

  #[test]
  fn only_an_exclude_for_every_depth_hides_the_notice() {
    for exclude in ["**/dist/**", "!**/dist", "dist"] {
      assert_eq!(excluded_name(exclude), Some("dist"), "{exclude}");
    }
    for exclude in ["dist/**", "packages/dist", "**/dist/*.js"] {
      assert_eq!(excluded_name(exclude), None, "{exclude}");
    }
  }
}
