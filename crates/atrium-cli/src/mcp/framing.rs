use std::io::{self, BufRead};

use serde_json::{json, Value};

/// Mirrors `@modelcontextprotocol/sdk` `STDIO_DEFAULT_MAX_BUFFER_SIZE` (4 MiB).
pub const DEFAULT_FRAME_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
pub enum FrameEvent {
  Message(Value),
  Oversized {
    request_id: Option<Value>,
    bytes: usize,
  },
  Malformed {
    diagnostic: String,
  },
  Eof,
}

pub fn frame_too_large_response(id: Value) -> Value {
  json!({
    "jsonrpc": "2.0",
    "id": id,
    "error": {
      "code": -32600,
      "message": "Invalid request",
      "data": { "code": "FrameTooLarge" }
    }
  })
}

/// Reads one newline-delimited (or `Content-Length:` framed) JSON-RPC message from `reader`
/// without allocating unbounded memory on oversized frames.
pub fn read_next_frame<R: BufRead>(
  reader: &mut R,
  max_frame_bytes: usize,
) -> io::Result<FrameEvent> {
  loop {
    let mut buf: Vec<u8> = Vec::with_capacity(256);
    let mut total_bytes: usize = 0;
    let mut oversized = false;
    let mut head_sample: Vec<u8> = Vec::new();
    let mut eof = false;

    loop {
      let available = reader.fill_buf()?;
      if available.is_empty() {
        eof = true;
        break;
      }

      if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
        let chunk = &available[..=nl_pos];
        total_bytes += chunk.len();
        if !oversized {
          if total_bytes > max_frame_bytes {
            oversized = true;
            head_sample = buf.iter().copied().take(4096).collect();
            if head_sample.len() < 4096 {
              let rem = 4096 - head_sample.len();
              head_sample.extend_from_slice(&chunk[..chunk.len().min(rem)]);
            }
            buf.clear();
            buf.shrink_to_fit();
          } else {
            buf.extend_from_slice(chunk);
          }
        }
        let consume_len = chunk.len();
        reader.consume(consume_len);
        break;
      } else {
        let chunk_len = available.len();
        total_bytes += chunk_len;
        if !oversized {
          if total_bytes > max_frame_bytes {
            oversized = true;
            head_sample = buf.iter().copied().take(4096).collect();
            if head_sample.len() < 4096 {
              let rem = 4096 - head_sample.len();
              head_sample.extend_from_slice(&available[..chunk_len.min(rem)]);
            }
            buf.clear();
            buf.shrink_to_fit();
          } else {
            buf.extend_from_slice(available);
          }
        }
        reader.consume(chunk_len);
      }
    }

    if eof && total_bytes == 0 {
      return Ok(FrameEvent::Eof);
    }

    if oversized {
      let request_id = extract_request_id_prefix(&head_sample);
      return Ok(FrameEvent::Oversized {
        request_id,
        bytes: total_bytes,
      });
    }

    while matches!(buf.last(), Some(b'\n' | b'\r')) {
      buf.pop();
    }

    if buf.iter().all(|b| b.is_ascii_whitespace()) {
      if eof {
        return Ok(FrameEvent::Eof);
      }
      continue;
    }

    if let Some(content_len) = parse_content_length_header(&buf) {
      loop {
        let mut hdr = Vec::new();
        let n = reader.read_until(b'\n', &mut hdr)?;
        if n == 0 {
          return Ok(FrameEvent::Eof);
        }
        while matches!(hdr.last(), Some(b'\n' | b'\r')) {
          hdr.pop();
        }
        if hdr.is_empty() {
          break;
        }
      }
      if content_len > max_frame_bytes {
        let mut sample = vec![0u8; content_len.min(4096)];
        reader.read_exact(&mut sample)?;
        let mut remaining = content_len.saturating_sub(sample.len());
        let mut discard = [0u8; 8192];
        while remaining > 0 {
          let take = remaining.min(discard.len());
          let read = reader.read(&mut discard[..take])?;
          if read == 0 {
            break;
          }
          remaining -= read;
        }
        return Ok(FrameEvent::Oversized {
          request_id: extract_request_id_prefix(&sample),
          bytes: content_len,
        });
      }
      let mut body = vec![0u8; content_len];
      reader.read_exact(&mut body)?;
      return match serde_json::from_slice::<Value>(&body) {
        Ok(val) => Ok(FrameEvent::Message(val)),
        Err(err) => Ok(FrameEvent::Malformed {
          diagnostic: format!("invalid JSON-RPC body: {err}"),
        }),
      };
    }

    return match serde_json::from_slice::<Value>(&buf) {
      Ok(val) => Ok(FrameEvent::Message(val)),
      Err(err) => Ok(FrameEvent::Malformed {
        diagnostic: format!("invalid JSON-RPC frame: {err}"),
      }),
    };
  }
}

fn parse_content_length_header(line: &[u8]) -> Option<usize> {
  let text = std::str::from_utf8(line).ok()?;
  let (name, value) = text.split_once(':')?;
  if name.trim().eq_ignore_ascii_case("content-length") {
    value.trim().parse::<usize>().ok()
  } else {
    None
  }
}

fn extract_request_id_prefix(prefix: &[u8]) -> Option<Value> {
  let text = std::str::from_utf8(prefix).ok()?;
  let idx = text.find("\"id\"")?;
  let rest = &text[idx + 4..];
  let colon = rest.find(':')?;
  let after = rest[colon + 1..].trim_start();
  if let Some(stripped) = after.strip_prefix('"') {
    let mut escaped = false;
    let mut end = None;
    for (i, ch) in stripped.char_indices() {
      if escaped {
        escaped = false;
        continue;
      }
      if ch == '\\' {
        escaped = true;
      } else if ch == '"' {
        end = Some(i + 2);
        break;
      }
    }
    let slice = &after[..end?];
    serde_json::from_str::<Value>(slice).ok()
  } else {
    let end = after
      .find(|c: char| !c.is_ascii_digit() && c != '-')
      .unwrap_or(after.len());
    if end == 0 {
      return None;
    }
    serde_json::from_str::<Value>(&after[..end]).ok()
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::io::Cursor;

  #[test]
  fn reads_newline_and_recovers_from_oversized_and_malformed_frames() {
    let stream = concat!(
      "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n",
      "{not-json}\n",
      "{\"jsonrpc\":\"2.0\",\"id\":2,\"payload\":\"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"}\n",
      "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n"
    );
    let mut reader = io::BufReader::new(Cursor::new(stream.as_bytes()));

    match read_next_frame(&mut reader, 64).unwrap() {
      FrameEvent::Message(v) => assert_eq!(v["id"], 1),
      other => panic!("expected message 1, got {other:?}"),
    }
    match read_next_frame(&mut reader, 64).unwrap() {
      FrameEvent::Malformed { .. } => {}
      other => panic!("expected malformed, got {other:?}"),
    }
    match read_next_frame(&mut reader, 64).unwrap() {
      FrameEvent::Oversized { request_id, .. } => assert_eq!(request_id, Some(json!(2))),
      other => panic!("expected oversized with id 2, got {other:?}"),
    }
    match read_next_frame(&mut reader, 64).unwrap() {
      FrameEvent::Message(v) => assert_eq!(v["id"], 3),
      other => panic!("expected message 3, got {other:?}"),
    }
    match read_next_frame(&mut reader, 64).unwrap() {
      FrameEvent::Eof => {}
      other => panic!("expected eof, got {other:?}"),
    }
  }
}
