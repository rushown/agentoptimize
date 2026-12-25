//! Request rewriting for `POST /v1/messages`.
//!
//! Hard rules:
//! * **Cache-stable.** Every rewrite of an existing block is a pure function of
//!   that block and the tool call that produced it, so it yields identical
//!   bytes on every later turn. Injected blocks are fixed for a conversation.
//! * **Recoverable.** Whatever is cut from a tool result is stored first and
//!   the marker tells the agent how to fetch it.
//! * **Safe by default.** `Read`/`Edit`/`Write` results are never touched (edits
//!   need exact bytes); failures fall back to the untouched request.

use crate::route::{self, Decision};
use anyhow::{bail, Result};
use ao_core::{blobs, tokens, Config, Db};
use ao_filters::text;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub struct Ctx<'a> {
    pub cfg: &'a Config,
    pub db: &'a Db,
    /// Returns the memory block for a project root and conversation key, if any.
    /// Must return the same bytes for the same key while the conversation lives:
    /// `system` precedes the messages, so any change re-bills the whole history.
    pub memory: &'a dyn Fn(&Path, &str) -> Option<String>,
}

#[derive(Debug)]
pub struct Transformed {
    pub body: Vec<u8>,
    pub project: Option<PathBuf>,
    pub model_in: String,
    pub model_out: String,
    pub route: Option<Decision>,
    /// Tokens trimmed from this request, including blocks trimmed on earlier turns.
    pub saved_est: u64,
    /// The part of `saved_est` from blocks first sent in this request.
    pub saved_new: u64,
    pub added_est: u64,
    pub stream: bool,
}

pub fn run(ctx: &Ctx, raw: &[u8]) -> Result<Transformed> {
    let mut v: Value = serde_json::from_slice(raw)?;
    if !v.is_object() {
        bail!("request body is not a JSON object");
    }
    let model_in = v
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let stream = v.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let project = find_project(&v);
    let t = &ctx.cfg.transform;

    let (mut saved_est, mut saved_new) = (0u64, 0u64);
    if t.normalize_tool_results {
        (saved_est, saved_new) = shrink_tool_results(&mut v, ctx);
    }

    let mut injected: Vec<String> = Vec::new();
    // Requests without tools (titles, summaries) cannot act on either block.
    if has_tools(&v) {
        let existing = system_text(&v);
        let mut has_memory = existing.contains("<ao-memory>");
        if t.inject_memory && !has_memory {
            if let Some(root) = &project {
                if let Some(block) = (ctx.memory)(root, &conversation_key(&v)) {
                    injected.push(block);
                    has_memory = true;
                }
            }
        }
        if t.guidelines && !existing.contains("<ao-guidelines>") {
            injected.insert(0, guidelines(ctx.cfg, has_memory));
        }
    }
    let added_est: u64 = injected.iter().map(|s| tokens::estimate(s)).sum();
    if !injected.is_empty() {
        inject_system(&mut v, injected);
    }
    if t.cache_breakpoints && !has_cache_control(&v) {
        add_cache_breakpoints(&mut v);
    }

    let est = tokens::estimate_bytes(serde_json::to_vec(&v).map(|b| b.len()).unwrap_or(raw.len()));
    let route = route::decide(ctx.cfg, &v, est);
    let mut model_out = model_in.clone();
    if let Some(m) = route.as_ref().and_then(|d| d.model.clone()) {
        v["model"] = Value::String(m.clone());
        model_out = m;
    }
    Ok(Transformed {
        body: serde_json::to_vec(&v)?,
        project,
        model_in,
        model_out,
        route,
        saved_est,
        saved_new,
        added_est,
        stream,
    })
}

// ---------------------------------------------------------------- tool results

/// `tool_use_id` of every call whose result may be rewritten.
fn eligible_calls(v: &Value, ctx: &Ctx) -> HashSet<String> {
    let mut ids = HashSet::new();
    for m in v
        .get("messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for b in m
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                if let (Some(id), Some(name)) = (
                    b.get("id").and_then(Value::as_str),
                    b.get("name").and_then(Value::as_str),
                ) {
                    if eligible(ctx, name) && !b.get("input").is_some_and(is_retrieval) {
                        ids.insert(id.to_string());
                    }
                }
            }
        }
    }
    ids
}

fn eligible(ctx: &Ctx, name: &str) -> bool {
    name.starts_with("mcp__") || ctx.cfg.transform.tools.iter().any(|t| t == name)
}

/// Is this tool call fetching text we omitted earlier? Trimming that again would
/// make the original unreachable. Only a command that *starts* with the
/// retrieval counts, so unrelated output cannot ride along.
fn is_retrieval(input: &Value) -> bool {
    static CMD: OnceLock<Regex> = OnceLock::new();
    static URL: OnceLock<Regex> = OnceLock::new();
    let cmd = CMD.get_or_init(|| {
        Regex::new(
            r#"^\s*(?:cd\s+[^;&|\n]+&&\s*)?(?:['"]?(?:[^\s'";&|]*/)?ao['"]?\s+show\s+[0-9a-f]{16}\b|curl\s[^;&|\n]*/ao/blob/[0-9a-f]{16}\b)"#,
        )
        .unwrap()
    });
    let url = URL.get_or_init(|| Regex::new(r"^https?://[^/]+/ao/blob/[0-9a-f]{16}\b").unwrap());
    let matches = |key: &str, re: &Regex| {
        input
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|s| re.is_match(s))
    };
    matches("command", cmd) || matches("url", url)
}

/// Returns estimated tokens saved: (all blocks, blocks first sent in this request).
fn shrink_tool_results(v: &mut Value, ctx: &Ctx) -> (u64, u64) {
    let ids = eligible_calls(v, ctx);
    let (mut saved_bytes, mut new_bytes) = (0usize, 0usize);
    let Some(msgs) = v.get_mut("messages").and_then(Value::as_array_mut) else {
        return (0, 0);
    };
    // Everything after the last assistant message is being sent for the first time.
    let first_new = msgs
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
        .map_or(0, |i| i + 1);
    for (i, m) in msgs.iter_mut().enumerate() {
        let before = saved_bytes;
        let Some(blocks) = m.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for b in blocks {
            if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let ok = b
                .get("tool_use_id")
                .and_then(Value::as_str)
                .is_some_and(|id| ids.contains(id));
            if !ok {
                continue;
            }
            let is_error = b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            match b.get_mut("content") {
                Some(Value::String(s)) => {
                    if let Some(new) = shrink_text(ctx, s, !is_error) {
                        saved_bytes += s.len().saturating_sub(new.len());
                        *s = new;
                    }
                }
                Some(Value::Array(parts)) => {
                    for p in parts {
                        if p.get("type").and_then(Value::as_str) != Some("text") {
                            continue;
                        }
                        if let Some(Value::String(s)) = p.get_mut("text") {
                            if let Some(new) = shrink_text(ctx, s, !is_error) {
                                saved_bytes += s.len().saturating_sub(new.len());
                                *s = new;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if i >= first_new {
            new_bytes += saved_bytes - before;
        }
    }
    (
        tokens::estimate_bytes(saved_bytes),
        tokens::estimate_bytes(new_bytes),
    )
}

/// `range` is the omitted span of lines, when the cut was made by lines.
fn retrieve_hint(cfg: &Config, id: &str, range: Option<(usize, usize)>) -> String {
    if cfg.transform.retrieve_hint == "http" {
        let base = cfg.server.public_url.trim_end_matches('/');
        let part = range.map_or(String::new(), |(a, b)| format!("part: `?lines={a}-{b}`, "));
        format!("full text: `curl -s '{base}/ao/blob/{id}'` ({part}search: `?grep=PATTERN`)")
    } else {
        let part = range.map_or(String::new(), |(a, b)| format!("part: `--lines {a}-{b}`, "));
        format!("full text: `ao show {id}` ({part}search: `--grep PATTERN`)")
    }
}

pub(crate) fn shrink_text(ctx: &Ctx, original: &str, allow_cut: bool) -> Option<String> {
    if original.contains("[ao:") {
        return None; // already processed (e.g. by `ao run` or an upstream proxy)
    }
    let norm = text::normalize(original);
    let t = &ctx.cfg.transform;
    if allow_cut && t.ccr && tokens::estimate(&norm) >= t.ccr_min_tokens {
        let (preview, omitted) = text::head_tail(&norm, t.ccr_head_lines, t.ccr_tail_lines, 400);
        if omitted > 0 {
            if let Ok(id) = blobs::put(ctx.db, "tool_result", &norm) {
                let total = norm.split('\n').count();
                let range = (total > t.ccr_head_lines + t.ccr_tail_lines + 1)
                    .then(|| (t.ccr_head_lines + 1, total - t.ccr_tail_lines));
                let marker = format!(
                    "[ao: {omitted} lines omitted of ~{} tokens — {}]",
                    tokens::estimate(&norm),
                    retrieve_hint(ctx.cfg, &id, range)
                );
                let out = format!("{preview}\n{marker}");
                if out.len() < original.len() {
                    return Some(out);
                }
            }
        }
    }
    (norm.len() < original.len()).then_some(norm)
}

// ---------------------------------------------------------------------- system

fn has_tools(v: &Value) -> bool {
    v.get("tools")
        .and_then(Value::as_array)
        .is_some_and(|t| !t.is_empty())
}

/// Text of a message, ignoring tool results and `cache_control` markers.
fn message_text(m: &Value) -> String {
    match m.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(bs)) => bs
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Identifies a conversation by its client metadata and first message. If the
/// first message changes (new session, compaction) the provider's message cache
/// is lost anyway, so that is exactly when refreshing memory costs nothing.
fn conversation_key(v: &Value) -> String {
    let user = v
        .pointer("/metadata/user_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let first = v
        .pointer("/messages/0")
        .map(message_text)
        .unwrap_or_default();
    ao_core::sha256_hex(format!("{user}\0{first}").as_bytes())
}

/// The working directory Claude Code reports, either in `system` or (newer
/// versions) in the messages before the first assistant turn. Later messages
/// are not searched: finding a project mid-conversation would change `system`.
fn find_project(v: &Value) -> Option<PathBuf> {
    project_from_text(&system_text(v)).or_else(|| {
        v.get("messages")
            .and_then(Value::as_array)?
            .iter()
            .take_while(|m| m.get("role").and_then(Value::as_str) != Some("assistant"))
            .find_map(|m| project_from_text(&message_text(m)))
    })
}

fn project_from_text(text: &str) -> Option<PathBuf> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"Primary working directory:\s*([^\n]+)").unwrap());
    project_dir(re.captures(text)?.get(1)?.as_str())
}

/// Project root of a working directory the client reported, if it exists here.
pub(crate) fn project_dir(reported: &str) -> Option<PathBuf> {
    let path = PathBuf::from(reported.trim());
    path.is_absolute()
        .then(|| ao_core::paths::project_root(&path))
        .filter(|p| p.exists())
}

fn system_text(v: &Value) -> String {
    match v.get("system") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(bs)) => bs
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

pub(crate) fn guidelines(cfg: &Config, has_memory: bool) -> String {
    let impact = if cfg.transform.retrieve_hint == "http" {
        format!(
            "curl -s '{}/ao/impact?project=<root>&file=<path>'",
            cfg.server.public_url.trim_end_matches('/')
        )
    } else {
        "ao memory impact <file>".to_string()
    };
    let remember = if cfg.transform.retrieve_hint == "http" {
        format!(
            "curl -s -X POST {}/ao/remember -d '{{\"project\":\"<root>\",\"text\":\"<fact>\",\"file\":\"<path>\"}}'",
            cfg.server.public_url.trim_end_matches('/')
        )
    } else {
        "ao remember \"<fact>\" --file <path>".to_string()
    };
    let memory = if has_memory {
        "<ao-memory> was checked when this conversation started; re-check anything about files changed since, and treat UNVERIFIED entries as leads. "
    } else {
        ""
    };
    format!(
        "<ao-guidelines>\n\
Efficiency and grounding rules:\n\
- Lead with the result or decision. No preamble, no restating the request, no closing recap.\n\
- Do not paste tool output or file contents back; cite file:line. Show changed hunks, not whole files.\n\
- Keep code, commands, paths, identifiers and error text exact.\n\
- Never guess names, paths, APIs, versions or test results. Check with a tool, or say it is unverified.\n\
- Do not claim tests/build pass unless a command result for the current tree says so.\n\
- A tool result ending in \"[ao: … omitted …]\" is truncated; fetch the full text with the command given if the omitted part matters.\n\
- Before changing a widely used file, list what depends on it (one cheap call, instead of grepping): {impact}\n\
- {memory}Save a durable, sourced fact with: {remember}\n\
</ao-guidelines>"
    )
}

/// Append blocks to `system`, leaving every existing `cache_control` marker
/// exactly where the client put it.
///
/// The API allows at most 4 markers and Claude Code already uses up to 4, so we
/// must not add one; and moving or dropping the client's markers would forfeit
/// cache entries it shares with non-proxied sessions. Our (constant) block sits
/// after the system-level breakpoint and is still cached by the message-level
/// breakpoints that follow it.
fn inject_system(v: &mut Value, blocks: Vec<String>) {
    let mut arr: Vec<Value> = match v.get("system") {
        Some(Value::String(s)) if !s.is_empty() => vec![json!({"type":"text","text":s})],
        Some(Value::Array(a)) => a.clone(),
        _ => vec![],
    };
    for text in blocks {
        arr.push(json!({"type":"text","text":text}));
    }
    v["system"] = Value::Array(arr);
}

// ----------------------------------------------------------------------- cache

fn has_cache_control(v: &Value) -> bool {
    match v {
        Value::Object(o) => o.contains_key("cache_control") || o.values().any(has_cache_control),
        Value::Array(a) => a.iter().any(has_cache_control),
        _ => false,
    }
}

/// For clients that set no breakpoints: cache tools, system and the
/// conversation up to the last message.
fn add_cache_breakpoints(v: &mut Value) {
    let eph = json!({"type":"ephemeral"});
    if let Some(last) = v
        .get_mut("tools")
        .and_then(Value::as_array_mut)
        .and_then(|a| a.last_mut())
    {
        if let Some(o) = last.as_object_mut() {
            o.insert("cache_control".into(), eph.clone());
        }
    }
    if let Some(last) = v
        .get_mut("system")
        .and_then(Value::as_array_mut)
        .and_then(|a| a.last_mut())
    {
        if let Some(o) = last.as_object_mut() {
            o.insert("cache_control".into(), eph.clone());
        }
    }
    if let Some(last) = v
        .get_mut("messages")
        .and_then(Value::as_array_mut)
        .and_then(|a| a.last_mut())
        .and_then(|m| m.get_mut("content"))
        .and_then(Value::as_array_mut)
        .and_then(|a| a.last_mut())
    {
        let cacheable = !matches!(
            last.get("type").and_then(Value::as_str),
            Some("thinking" | "redacted_thinking") | None
        );
        if let (true, Some(o)) = (cacheable, last.as_object_mut()) {
            o.insert("cache_control".into(), eph);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_parts() -> (Config, Db) {
        (
            Config::default(),
            ao_core::db::open_at(Path::new(":memory:")).unwrap(),
        )
    }

    fn big_log() -> String {
        (0..3000)
            .map(|i| format!("\x1b[32mline {i}\x1b[0m something happened here"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn request(tool: &str, content: Value) -> Value {
        json!({
            "model": "claude-sonnet-5-5", "stream": true,
            "system": [{"type":"text","text":"You are Claude Code.\n - Primary working directory: /nonexistent/zz"}],
            "tools": [{"name": tool}],
            "messages": [
                {"role":"user","content":"run it"},
                {"role":"assistant","content":[{"type":"tool_use","id":"t1","name":tool,"input":{}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":content}]}
            ]
        })
    }

    fn run_with(cfg: &Config, db: &Db, v: &Value) -> (Transformed, Value) {
        let none = |_: &Path, _: &str| None;
        let ctx = Ctx {
            cfg,
            db,
            memory: &none,
        };
        let t = run(&ctx, &serde_json::to_vec(v).unwrap()).unwrap();
        let out: Value = serde_json::from_slice(&t.body).unwrap();
        (t, out)
    }

    #[test]
    fn large_bash_result_is_cut_and_recoverable() {
        let (cfg, db) = ctx_parts();
        let log = big_log();
        let (t, out) = run_with(&cfg, &db, &request("Bash", Value::String(log.clone())));
        let s = out["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(s.contains("line 0") && s.contains("line 2999"));
        assert!(!s.contains('\x1b'));
        assert!(s.len() < log.len() / 10);
        let id = s
            .split("ao show ")
            .nth(1)
            .unwrap()
            .split('`')
            .next()
            .unwrap();
        let stored = blobs::get(&db, id).unwrap().unwrap();
        assert!(
            stored.contains("line 1500 something"),
            "original recoverable (ansi-stripped)"
        );
        assert!(t.saved_est > 10_000);
    }

    #[test]
    fn transform_is_stable_across_turns() {
        let (cfg, db) = ctx_parts();
        let a = run_with(&cfg, &db, &request("Bash", Value::String(big_log()))).1;
        // Next turn: same history plus more; the old block must be byte-identical.
        let mut next = request("Bash", Value::String(big_log()));
        next["messages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"assistant","content":"ok"}));
        let b = run_with(&cfg, &db, &next).1;
        // The moving cache_control marker is not part of the cache key; content is.
        let strip = |mut v: Value| {
            v["content"][0]
                .as_object_mut()
                .unwrap()
                .remove("cache_control");
            v
        };
        assert_eq!(
            strip(a["messages"][2].clone()),
            strip(b["messages"][2].clone())
        );
        assert_eq!(a["system"], b["system"]);
    }

    #[test]
    fn read_and_edit_results_are_never_touched() {
        let (cfg, db) = ctx_parts();
        for tool in ["Read", "Edit", "Write", "NotebookEdit", "SomethingUnknown"] {
            let content = Value::String(big_log());
            let (_, out) = run_with(&cfg, &db, &request(tool, content.clone()));
            assert_eq!(
                out["messages"][2]["content"][0]["content"], content,
                "{tool}"
            );
        }
    }

    #[test]
    fn errors_are_normalised_but_never_cut() {
        let (cfg, db) = ctx_parts();
        let mut v = request("Bash", Value::String(big_log()));
        v["messages"][2]["content"][0]["is_error"] = json!(true);
        let (_, out) = run_with(&cfg, &db, &v);
        let s = out["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(!s.contains("[ao:") && !s.contains('\x1b') && s.contains("line 1500"));
    }

    #[test]
    fn array_content_with_images_is_handled() {
        let (cfg, db) = ctx_parts();
        let content = json!([{"type":"image","source":{"type":"base64","data":"AAAA"}},{"type":"text","text":big_log()}]);
        let (_, out) = run_with(&cfg, &db, &request("Bash", content));
        let parts = out["messages"][2]["content"][0]["content"]
            .as_array()
            .unwrap();
        assert_eq!(parts[0]["source"]["data"], "AAAA");
        assert!(parts[1]["text"].as_str().unwrap().contains("[ao:"));
    }

    #[test]
    fn guidelines_injected_once_and_client_cache_markers_untouched() {
        let (cfg, db) = ctx_parts();
        let mut v = request("Bash", Value::String("ok".into()));
        v["system"] = json!([
            {"type":"text","text":"a","cache_control":{"type":"ephemeral","ttl":"1h"}},
            {"type":"text","text":"Primary working directory: /nonexistent/zz","cache_control":{"type":"ephemeral","ttl":"1h"}}
        ]);
        let (_, out) = run_with(&cfg, &db, &v);
        let sys = out["system"].as_array().unwrap();
        assert_eq!(sys.len(), 3);
        assert_eq!(
            sys[0], v["system"][0],
            "client block + marker byte-identical"
        );
        assert_eq!(sys[1], v["system"][1]);
        assert!(sys[2]["text"].as_str().unwrap().contains("<ao-guidelines>"));
        assert!(
            sys[2].get("cache_control").is_none(),
            "we never add a 5th marker"
        );
        let (_, out2) = run_with(&cfg, &db, &out);
        assert_eq!(out2["system"].as_array().unwrap().len(), 3, "idempotent");
    }

    #[test]
    fn string_system_is_converted_and_breakpoints_added_when_absent() {
        let (cfg, db) = ctx_parts();
        let v = json!({"model":"m","system":"be nice","tools":[{"name":"a"},{"name":"b"}],
            "messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}]});
        let (_, out) = run_with(&cfg, &db, &v);
        assert_eq!(out["tools"][1]["cache_control"]["type"], "ephemeral");
        assert!(out["tools"][0].get("cache_control").is_none());
        assert_eq!(out["system"][1]["cache_control"]["type"], "ephemeral");
        assert_eq!(
            out["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
    }

    #[test]
    fn memory_block_is_injected_for_known_project() {
        let (cfg, db) = ctx_parts();
        let dir = tempfile::tempdir().unwrap();
        let mut v = request("Bash", Value::String("ok".into()));
        v["system"][0]["text"] = json!(format!(
            "x\n - Primary working directory: {}\n",
            dir.path().display()
        ));
        let mem = |_: &Path, _: &str| Some("<ao-memory>\nhello\n</ao-memory>".to_string());
        let ctx = Ctx {
            cfg: &cfg,
            db: &db,
            memory: &mem,
        };
        let t = run(&ctx, &serde_json::to_vec(&v).unwrap()).unwrap();
        let out: Value = serde_json::from_slice(&t.body).unwrap();
        let all = out["system"].to_string();
        assert!(all.contains("<ao-memory>") && t.added_est > 0);
        assert!(t.project.is_some());
    }

    #[test]
    fn retrieved_originals_are_not_trimmed_again() {
        let (cfg, db) = ctx_parts();
        let id = "0123456789abcdef";
        let run_input = |tool: &str, input: Value| {
            let mut v = request(tool, Value::String(big_log()));
            v["messages"][1]["content"][0]["input"] = input;
            let out = run_with(&cfg, &db, &v).1;
            out["messages"][2]["content"][0]["content"] == Value::String(big_log())
        };
        for cmd in [
            format!("ao show {id}"),
            format!("/opt/bin/ao show {id} --lines 61-260"),
            format!("'/opt/bin/ao' show {id} | head -500"),
            format!("cd /x && ao show {id} --grep foo"),
            format!("curl -s 'http://127.0.0.1:8787/ao/blob/{id}?lines=1-9'"),
        ] {
            assert!(run_input("Bash", json!({"command": cmd})), "{cmd}");
        }
        assert!(run_input(
            "WebFetch",
            json!({"url": format!("http://127.0.0.1:8787/ao/blob/{id}")})
        ));
        for cmd in [
            "make".to_string(),
            format!("make; ao show {id}"),
            format!("echo ao show {id}"),
            "ao show nonsense".to_string(),
        ] {
            assert!(!run_input("Bash", json!({"command": cmd})), "{cmd}");
        }
    }

    #[test]
    fn marker_names_the_omitted_line_range() {
        let (cfg, db) = ctx_parts();
        let (_, out) = run_with(&cfg, &db, &request("Bash", Value::String(big_log())));
        let s = out["messages"][2]["content"][0]["content"]
            .as_str()
            .unwrap();
        assert!(s.contains("--lines 61-2960"), "{s}");
    }

    #[test]
    fn savings_are_new_only_on_the_turn_that_first_sends_the_block() {
        let (cfg, db) = ctx_parts();
        let mut v = request("Bash", Value::String(big_log()));
        let first = run_with(&cfg, &db, &v).0;
        assert_eq!(first.saved_new, first.saved_est);
        let msgs = v["messages"].as_array_mut().unwrap();
        msgs.push(json!({"role":"assistant","content":"ok"}));
        msgs.push(json!({"role":"user","content":"next"}));
        let second = run_with(&cfg, &db, &v).0;
        assert_eq!((second.saved_est, second.saved_new), (first.saved_est, 0));
    }

    #[test]
    fn nothing_is_injected_without_tools() {
        let (cfg, db) = ctx_parts();
        for tools in [None, Some(json!([]))] {
            let mut v = request("Bash", Value::String("ok".into()));
            v.as_object_mut().unwrap().remove("tools");
            if let Some(t) = tools {
                v["tools"] = t;
            }
            let (t, out) = run_with(&cfg, &db, &v);
            assert_eq!(t.added_est, 0);
            assert!(!out["system"].to_string().contains("<ao-"));
        }
    }

    #[test]
    fn guidelines_mention_memory_only_when_it_is_present() {
        let cfg = Config::default();
        assert!(!guidelines(&cfg, false).contains("ao-memory"));
        assert!(guidelines(&cfg, true).contains("ao-memory"));
    }

    #[test]
    fn project_is_found_in_leading_messages_but_not_later_or_in_tool_output() {
        let dir = tempfile::tempdir().unwrap();
        let env = format!(
            "# Env\n - Primary working directory: {}\n",
            dir.path().display()
        );
        let want = Some(dir.path().canonicalize().unwrap());
        let lead = json!({"messages":[
            {"role":"user","content":[{"type":"text","text":"hi"}]},
            {"role":"system","content":env}]});
        assert_eq!(find_project(&lead), want);
        let late = json!({"messages":[
            {"role":"user","content":"hi"},{"role":"assistant","content":"yo"},
            {"role":"user","content":env}]});
        assert_eq!(find_project(&late), None);
        let tool = json!({"messages":[{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"t","content":env}]}]});
        assert_eq!(find_project(&tool), None);
    }

    #[test]
    fn conversation_key_ignores_later_turns_and_cache_markers() {
        let a = json!({"metadata":{"user_id":"s1"},"messages":[{"role":"user","content":"hi"}]});
        let b = json!({"metadata":{"user_id":"s1"},"messages":[
            {"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}}]},
            {"role":"assistant","content":"yo"}]});
        let mut c = a.clone();
        c["metadata"]["user_id"] = json!("s2");
        assert_eq!(conversation_key(&a), conversation_key(&b));
        assert_ne!(conversation_key(&a), conversation_key(&c));
    }

    #[test]
    fn invalid_body_is_an_error_so_caller_can_fail_open() {
        let (cfg, db) = ctx_parts();
        let none = |_: &Path, _: &str| None;
        let ctx = Ctx {
            cfg: &cfg,
            db: &db,
            memory: &none,
        };
        assert!(run(&ctx, b"not json").is_err());
        assert!(run(&ctx, b"[1,2]").is_err());
    }

    #[test]
    fn disabled_features_leave_body_semantically_equal() {
        let (mut cfg, db) = ctx_parts();
        cfg.transform.normalize_tool_results = false;
        cfg.transform.guidelines = false;
        cfg.transform.inject_memory = false;
        cfg.transform.cache_breakpoints = false;
        let v = request("Bash", Value::String(big_log()));
        let (_, out) = run_with(&cfg, &db, &v);
        assert_eq!(out, v);
    }
}
