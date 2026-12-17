use std::path::PathBuf;

pub fn atrium_temp_dir(segments: &[&str]) -> PathBuf {
  let mut path = std::env::temp_dir();
  path.push("atrium");
  for segment in segments {
    path.push(segment);
  }
  path
}
