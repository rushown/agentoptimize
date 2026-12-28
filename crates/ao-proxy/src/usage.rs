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
    // OpenAI counts cached tokens inside the input total; Anthropic does not.
    for (input, output, details) in [
        ("input_tokens", "output_tokens", "input_tokens_details"),
        (
            "prompt_tokens",
            "completion_tokens",
            "prompt_tokens_details",
        ),
    ] {
        if u.get("prompt_tokens").is_some() == (input == "prompt_tokens")
            && (u.get(details).is_some() || input == "prompt_tokens")
        {
            let cached = u
                .pointer(&format!("/{details}/cached_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            return Usage {
                input: g(input).saturating_sub(cached),
                output: g(output),
                cache_read: cached,
                cache_write: 0,
            };
        }
    }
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
            // OpenAI Responses, then Chat Completions (whose chunks have no `type`).
            Some("response.completed" | "response.incomplete" | "response.failed") => {
                if let Some(u) = v.pointer("/response/usage") {
                    self.usage.merge_max(usage_from(u));
                }
            }
            None => self.untyped(&v),
            _ => {}
        }
    }

    /// JSON bodies, and stream chunks of the formats that do not name their events.
    fn untyped(&mut self, v: &Value) {
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            self.usage.merge_max(usage_from(u));
        } else if let Some(u) = v.get("usageMetadata") {
            let g = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
            let cached = g("cachedContentTokenCount");
            self.usage.merge_max(Usage {
                input: g("promptTokenCount").saturating_sub(cached),
                output: g("candidatesTokenCount") + g("thoughtsTokenCount"),
                cache_read: cached,
                cache_write: 0,
            });
        }
    }

    pub fn finish(mut self) -> Usage {
        if self.sse {
            let rest = std::mem::take(&mut self.buf);
            if !rest.is_empty() {
                self.line(&rest);
            }
        } else if let Ok(v) = serde_json::from_slice::<Value>(&self.body) {
            self.untyped(&v);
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
    fn openai_usage_separates_cached_tokens() {
        for line in [
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":1000,"input_tokens_details":{"cached_tokens":600},"output_tokens":20}}}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":1000,"prompt_tokens_details":{"cached_tokens":600},"completion_tokens":20}}"#,
        ] {
            let mut t = UsageTap::new(true);
            t.feed(b"data: {\"choices\":[],\"usage\":null}\n\n");
            t.feed(format!("data: {line}\n\ndata: [DONE]\n\n").as_bytes());
            let u = t.finish();
            assert_eq!((u.input, u.cache_read, u.output), (400, 600, 20), "{line}");
        }
    }

    #[test]
    fn gemini_usage_counts_thoughts_as_output() {
        let body = br#"{"usageMetadata":{"promptTokenCount":1000,"cachedContentTokenCount":600,"candidatesTokenCount":20,"thoughtsTokenCount":5}}"#;
        let mut json = UsageTap::new(false);
        json.feed(body);
        let mut sse = UsageTap::new(true);
        sse.feed(&[b"data: ", &body[..], b"\n\n"].concat());
        for t in [json, sse] {
            let u = t.finish();
            assert_eq!((u.input, u.cache_read, u.output), (400, 600, 25));
        }
    }

    #[test]
    fn garbage_is_ignored() {
        let mut t = UsageTap::new(true);
        t.feed(b"data: not json\n\ndata: {\"type\":\"ping\"}\n");
        assert_eq!(t.finish().output, 0);
    }
}
