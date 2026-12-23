//! Rule-based model/provider routing. First matching rule wins.

use ao_core::config::{Config, RouteCfg};
use regex::Regex;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub rule: String,
    pub provider: String,
    pub model: Option<String>,
}

/// `*`-only, case-insensitive glob.
pub fn glob(pattern: &str, text: &str) -> bool {
    let p = pattern.to_lowercase();
    let t = text.to_lowercase();
    let parts: Vec<&str> = p.split('*').collect();
    if parts.len() == 1 {
        return p == t;
    }
    let mut pos = 0usize;
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if i == 0 {
            if !t.starts_with(part) {
                return false;
            }
            pos = part.len();
        } else if i == parts.len() - 1 {
            return t.len() >= pos + part.len() && t.ends_with(part);
        } else if let Some(f) = t[pos..].find(part) {
            pos += f + part.len();
        } else {
            return false;
        }
    }
    true
}

fn last_user_text(body: &Value) -> String {
    let Some(msgs) = body.get("messages").and_then(Value::as_array) else {
        return String::new();
    };
    let Some(m) = msgs
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
    else {
        return String::new();
    };
    match m.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Thinking blocks carry model-bound signatures; replaying them to a
/// different model is rejected, so such conversations are never rerouted.
fn has_thinking_history(body: &Value) -> bool {
    body.get("messages")
        .and_then(Value::as_array)
        .is_some_and(|ms| {
            ms.iter().any(|m| {
                m.get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|bs| {
                        bs.iter().any(|b| {
                            matches!(
                                b.get("type").and_then(Value::as_str),
                                Some("thinking" | "redacted_thinking")
                            )
                        })
                    })
            })
        })
}

fn matches(rule: &RouteCfg, body: &Value, model: &str, est_tokens: u64) -> bool {
    let w = &rule.when;
    if let Some(g) = &w.model {
        if !glob(g, model) {
            return false;
        }
    }
    if let Some(max) = w.max_input_tokens {
        if est_tokens > max {
            return false;
        }
    }
    if let Some(want) = w.has_tools {
        let has = body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|t| !t.is_empty());
        if has != want {
            return false;
        }
    }
    if let Some(re) = &w.last_user_regex {
        let text = last_user_text(body);
        if text.is_empty() || !Regex::new(re).is_ok_and(|r| r.is_match(&text)) {
            return false;
        }
    }
    true
}

/// Fail at startup on a bad pattern rather than silently never matching.
pub fn validate(cfg: &Config) -> anyhow::Result<()> {
    for r in &cfg.routes {
        if let Some(re) = &r.when.last_user_regex {
            Regex::new(re)
                .map_err(|e| anyhow::anyhow!("route '{}' last_user_regex: {e}", r.name))?;
        }
    }
    Ok(())
}

pub fn decide(cfg: &Config, body: &Value, est_tokens: u64) -> Option<Decision> {
    if cfg.routes.is_empty() || has_thinking_history(body) {
        return None;
    }
    let model = body.get("model").and_then(Value::as_str).unwrap_or("");
    cfg.routes
        .iter()
        .find(|r| matches(r, body, model, est_tokens))
        .map(|r| Decision {
            rule: r.name.clone(),
            provider: r.provider.clone(),
            model: r.model.clone(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg(toml_src: &str) -> Config {
        toml::from_str::<Config>(toml_src).unwrap()
    }

    #[test]
    fn glob_cases() {
        assert!(glob("claude-haiku*", "claude-haiku-5-5"));
        assert!(glob("*haiku*", "x-HAIKU-y"));
        assert!(glob("a*c", "abc") && !glob("a*c", "abd"));
        assert!(glob("exact", "EXACT") && !glob("exact", "exact2"));
    }

    #[test]
    fn routes_small_toolless_haiku_calls() {
        let c = cfg(r#"
[providers.deepseek]
base_url = "https://api.deepseek.com/anthropic"
api_key_env = "DEEPSEEK_API_KEY"
[[routes]]
name = "cheap"
provider = "deepseek"
model = "deepseek-v4-flash"
[routes.when]
model = "claude-haiku*"
has_tools = false
max_input_tokens = 8000
"#);
        let body = json!({"model":"claude-haiku-5-5","messages":[{"role":"user","content":"hi"}]});
        let d = decide(&c, &body, 100).unwrap();
        assert_eq!(
            (d.provider.as_str(), d.model.as_deref()),
            ("deepseek", Some("deepseek-v4-flash"))
        );
        assert!(decide(&c, &body, 9000).is_none(), "too large");
        let with_tools = json!({"model":"claude-haiku-5-5","tools":[{"name":"x"}],"messages":[]});
        assert!(decide(&c, &with_tools, 10).is_none());
        let sonnet = json!({"model":"claude-sonnet-5-5","messages":[]});
        assert!(decide(&c, &sonnet, 10).is_none());
    }

    #[test]
    fn never_reroutes_conversations_with_thinking_blocks() {
        let c = cfg("[[routes]]\nname='all'\nprovider='anthropic'\nmodel='claude-haiku-5-5'\n");
        let plain = json!({"model":"m","messages":[{"role":"user","content":"x"}]});
        assert!(decide(&c, &plain, 1).is_some());
        let thinking = json!({"model":"m","messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"..","signature":"s"}]}]});
        assert!(decide(&c, &thinking, 1).is_none());
    }

    #[test]
    fn last_user_regex_ignores_tool_result_turns() {
        let c = cfg("[[routes]]\nname='t'\nprovider='anthropic'\n[routes.when]\nlast_user_regex='(?i)summarize'\n");
        let yes =
            json!({"model":"m","messages":[{"role":"user","content":"Please summarize this"}]});
        let no = json!({"model":"m","messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"1","content":"summarize"}]}]});
        assert!(decide(&c, &yes, 1).is_some());
        assert!(decide(&c, &no, 1).is_none());
    }

    #[test]
    fn invalid_route_regex_is_reported() {
        let c =
            cfg("[[routes]]\nname='t'\nprovider='anthropic'\n[routes.when]\nlast_user_regex='('\n");
        assert!(validate(&c).unwrap_err().to_string().contains("route 't'"));
    }
}
