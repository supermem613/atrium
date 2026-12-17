pub mod common;
pub mod content;
pub mod files;
pub mod lanes;

pub use content::{
  search_content, ContentMatch, ContentSearchOptions, ContentSearchOutcome, TypeDef,
};
pub use files::{search_files, FilesSearchOptions, FilesSearchOutcome};
pub use lanes::{classify_lane, lane_for_extension_like_query, SmartLane};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchMetrics {
  pub searches: u32,
  pub child_run_ms: f64,
}
