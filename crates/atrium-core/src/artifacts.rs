use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::temp_paths::atrium_temp_dir;

pub const DEFAULT_INLINE_OUTPUT_LIMIT_BYTES: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRef {
  pub file: String,
  pub bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OutputValue {
  Inline(String),
  File(FileRef),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOutput {
  #[serde(skip_serializing_if = "Option::is_none")]
  pub stdout: Option<OutputValue>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub stderr: Option<OutputValue>,
}

pub fn materialize_output_value(
  bytes: &[u8],
  inline_limit_bytes: usize,
  directory: &Path,
  file_name: &str,
) -> io::Result<OutputValue> {
  if bytes.len() <= inline_limit_bytes {
    return Ok(OutputValue::Inline(
      String::from_utf8_lossy(bytes).into_owned(),
    ));
  }

  fs::create_dir_all(directory)?;
  let file_path = directory.join(file_name);
  fs::write(&file_path, bytes)?;
  Ok(OutputValue::File(FileRef {
    file: file_path.to_string_lossy().into_owned(),
    bytes: bytes.len(),
  }))
}

pub fn materialize_run_output(
  stdout: &[u8],
  stderr: &[u8],
  inline_limit_bytes: usize,
) -> io::Result<RunOutput> {
  let mut output = RunOutput::default();
  if stdout.is_empty() && stderr.is_empty() {
    return Ok(output);
  }

  // Only generate a UUID temp directory when at least one stream spills.
  let needs_dir = stdout.len() > inline_limit_bytes || stderr.len() > inline_limit_bytes;
  let dir = if needs_dir {
    Some(atrium_temp_dir(&["runs", &Uuid::new_v4().to_string()]))
  } else {
    None
  };
  let empty_dir = Path::new("");
  let target_dir = dir.as_deref().unwrap_or(empty_dir);

  if !stdout.is_empty() {
    output.stdout = Some(materialize_output_value(
      stdout,
      inline_limit_bytes,
      target_dir,
      "stdout.txt",
    )?);
  }

  if !stderr.is_empty() {
    output.stderr = Some(materialize_output_value(
      stderr,
      inline_limit_bytes,
      target_dir,
      "stderr.txt",
    )?);
  }

  Ok(output)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn inline_output_creates_no_temp_files() {
    let out = materialize_run_output(b"hello", b"", DEFAULT_INLINE_OUTPUT_LIMIT_BYTES).unwrap();
    assert_eq!(out.stdout, Some(OutputValue::Inline("hello".to_string())));
    assert_eq!(out.stderr, None);
  }

  #[test]
  fn oversized_output_spills_to_disk() {
    let big = vec![b'x'; 100];
    let out = materialize_run_output(&big, b"", 32).unwrap();
    match out.stdout {
      Some(OutputValue::File(f)) => {
        assert_eq!(f.bytes, 100);
        let read_back = fs::read(&f.file).unwrap();
        assert_eq!(read_back.len(), 100);
        let _ = fs::remove_dir_all(Path::new(&f.file).parent().unwrap());
      }
      other => panic!("expected file spill, got {other:?}"),
    }
  }
}
