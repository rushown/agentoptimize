//! Taps the upstream response (SSE or JSON) to read the provider-reported
//! token usage without altering a single byte that goes to the client.

use ao_core::pricing::Usage;
use serde_json::Value;

const MAX_JSON_BYTES: usize = 8 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

pub struct UsageTap {
    sse: bool,
    buf: Vec<u8>,
    body: Vec<u8>,
    usage: Usage,
}

fn usage_from(u: &Value) -> Usage {
    let g = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    Usage {
        input: g("input_tokens"),
        output: g("output_tokens"),
        cache_read: g("cache_read_input_tokens"),
        cache_write: g("cache_creation_input_tokens"),
    }
}

impl UsageTap {
    pub fn new(sse: bool) -> Self {
        Self {
            sse,
            buf: Vec::new(),
            body: Vec::new(),
            usage: Usage::default(),
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        if self.sse {
            self.buf.extend_from_slice(chunk);
            while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=pos).collect();
                self.line(&line);
            }
            if self.buf.len() > MAX_LINE_BYTES {
                self.buf.clear();
            }
        } else if self.body.len() < MAX_JSON_BYTES {
            self.body.extend_from_slice(chunk);
        }
    }

    fn line(&mut self, raw: &[u8]) {
        let s = String::from_utf8_lossy(raw);
        let Some(data) = s.trim().strip_prefix("data:") else {
            return;
        };
        let Ok(v) = serde_json::from_str::<Value>(data.trim()) else {
            return;
        };
        match v.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                if let Some(u) = v.pointer("/message/usage") {
                    self.usage.merge_max(usage_from(u));
                }
            }
            Some("message_delta") => {
                if let Some(u) = v.get("usage") {
                    self.usage.merge_max(usage_from(u));
                }
            }
            _ => {}
        }
    }

    pub fn finish(mut self) -> Usage {
        if self.sse {
            let rest = std::mem::take(&mut self.buf);
            if !rest.is_empty() {
                self.line(&rest);
            }
        } else if let Ok(v) = serde_json::from_slice::<Value>(&self.body) {
            if let Some(u) = v.get("usage") {
                self.usage.merge_max(usage_from(u));
            }
        }
        self.usage
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sse_split_across_chunks() {
        let mut t = UsageTap::new(true);
        let ev = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12,\"cache_read_input_tokens\":900,\"cache_creation_input_tokens\":5,\"output_tokens\":1}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":77}}\n\n";
        for c in ev.as_bytes().chunks(7) {
            t.feed(c);
        }
        let u = t.finish();
        assert_eq!(
            (u.input, u.output, u.cache_read, u.cache_write),
            (12, 77, 900, 5)
        );
    }

    #[test]
    fn parses_json_body() {
        let mut t = UsageTap::new(false);
        t.feed(br#"{"usage":{"input_tokens":3,"output_tokens":4}}"#);
        let u = t.finish();
        assert_eq!((u.input, u.output), (3, 4));
    }

    #[test]
    fn garbage_is_ignored() {
        let mut t = UsageTap::new(true);
        t.feed(b"data: not json\n\ndata: {\"type\":\"ping\"}\n");
        assert_eq!(t.finish().output, 0);
    }
}
