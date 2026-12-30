pub mod cache;
pub mod common;
pub mod content;
pub mod files;
pub mod lanes;
pub mod narrow;
pub mod rules;

pub use cache::{clear_session_search_cache, search_content_cached, search_files_cached};
pub use content::{
  search_content, ContentMatch, ContentSearchOptions, ContentSearchOutcome, TypeDef,
};
pub use files::{search_files, FilesSearchOptions, FilesSearchOutcome};
pub use lanes::{classify_lane, lane_for_extension_like_query, SmartLane};
pub use narrow::{glob_is_code_only, Narrower};

pub const DEFAULT_REPOSITORY_SEARCH_EXCLUDES: &[&str] = &["!**/.git/**", "!**/.sd/**"];

pub const DEFAULT_GENERATED_SEARCH_EXCLUDES: &[&str] = &[
  "!**/node_modules/**",
  "!**/.copilot/**",
  "!**/dist/**",
  "!**/build/**",
  "!**/target/**",
  "!**/.next/**",
  "!**/coverage/**",
  "!**/.cache/**",
  "!AppData/**",
];

pub fn configure_content_search_excludes(repository_excludes: Option<&[String]>) -> Vec<String> {
  let mut out = Vec::new();
  match repository_excludes {
    Some(custom) => out.extend(custom.iter().cloned()),
    None => out.extend(
      DEFAULT_REPOSITORY_SEARCH_EXCLUDES
        .iter()
        .map(|s| (*s).to_string()),
    ),
  }
  out.extend(
    DEFAULT_GENERATED_SEARCH_EXCLUDES
      .iter()
      .map(|s| (*s).to_string()),
  );
  out
}

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchMetrics {
  pub searches: u32,
  pub child_run_ms: f64,
}
