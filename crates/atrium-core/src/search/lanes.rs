use std::path::Path;

pub const MARKDOWN_EXTS: &[&str] = &["md", "mdx", "rst", "adoc", "txt"];

pub const CODE_EXTS: &[&str] = &[
  "ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts", "py", "go", "rs", "java", "cs", "c", "cc",
  "cpp", "h", "hpp", "rb", "php", "swift", "kt", "kts", "scala", "sh", "ps1", "sql",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmartLane {
  Markdown,
  Code,
}

/// Returns lane priority bucket for single-pass literal search:
/// 0 = markdown, 1 = code, 2 = everything else.
#[inline]
pub fn classify_lane(path: &Path) -> u8 {
  let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
    return 2;
  };
  if MARKDOWN_EXTS.iter().any(|&m| ext.eq_ignore_ascii_case(m)) {
    return 0;
  }
  if CODE_EXTS.iter().any(|&c| ext.eq_ignore_ascii_case(c)) {
    return 1;
  }
  2
}

/// Mirrors `laneForExtensionLikeQuery` from `src/core/search/smartPlan.ts`.
pub fn lane_for_extension_like_query(query: &str) -> Option<SmartLane> {
  let bytes = query.as_bytes();
  let mut i = 0;
  while i < bytes.len() {
    if bytes[i] == b'.' && i + 1 < bytes.len() {
      let start = i + 1;
      let mut end = start;
      while end < bytes.len() && (bytes[end].is_ascii_lowercase() || bytes[end].is_ascii_digit()) {
        end += 1;
      }
      if end > start {
        let is_boundary =
          end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if is_boundary {
          let ext = &query[start..end];
          if MARKDOWN_EXTS.contains(&ext) {
            return Some(SmartLane::Markdown);
          }
          if CODE_EXTS.contains(&ext) {
            return Some(SmartLane::Code);
          }
        }
      }
    }
    i += 1;
  }
  None
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn classifies_markdown_code_and_other_paths() {
    assert_eq!(classify_lane(Path::new("README.md")), 0);
    assert_eq!(classify_lane(Path::new("notes.TXT")), 0);
    assert_eq!(classify_lane(Path::new("src/main.rs")), 1);
    assert_eq!(classify_lane(Path::new("src/app.tsx")), 1);
    assert_eq!(classify_lane(Path::new("package.json")), 2);
    assert_eq!(classify_lane(Path::new("Makefile")), 2);
  }

  #[test]
  fn detects_extension_like_query_lanes() {
    assert_eq!(
      lane_for_extension_like_query("README.md"),
      Some(SmartLane::Markdown)
    );
    assert_eq!(
      lane_for_extension_like_query("search.ts"),
      Some(SmartLane::Code)
    );
    assert_eq!(lane_for_extension_like_query("needle"), None);
    assert_eq!(lane_for_extension_like_query("config.yaml"), None);
  }
}
