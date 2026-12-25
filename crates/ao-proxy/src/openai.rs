//! Request rewriting for the OpenAI formats: Responses (`input`) and Chat
//! Completions (`messages`). Follows the same rules as `transform`: cache-stable,
//! recoverable, and exact text the agent may edit from is left alone.

use crate::transform::{guidelines, project_dir, shrink_text, Ctx, Transformed};
use anyhow::{bail, Result};
use ao_core::tokens;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

pub(crate) fn str_of<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

pub fn run(ctx: &Ctx, raw: &[u8]) -> Result<Transformed> {
    let mut v: Value = serde_json::from_slice(raw)?;
    if !v.is_object() {
        bail!("request body is not a JSON object");
    }
    let list = if v.get("messages").is_some() {
        "messages"
    } else {
        "input"
    };
    let model = str_of(&v, "model").to_string();
    let stream = v.get("stream").and_then(Value::as_bool).unwrap_or(false);
    // With server-side history only the new items are sent, so anything injected
    // here would pile up turn after turn.
    let stateful = ["previous_response_id", "conversation"]
        .iter()
        .any(|k| v.get(*k).is_some_and(|x| !x.is_null()));
    let tools = has_tools(&v);
    let conversation = conversation_key(&v, list);
    let instructions = str_of(&v, "instructions").to_string();

    let (mut saved_est, mut saved_new, mut added_est) = (0, 0, 0);
    let mut project = None;
    if let Some(items) = v.get_mut(list).and_then(Value::as_array_mut) {
        if ctx.cfg.transform.normalize_tool_results {
            (saved_est, saved_new) = shrink_outputs(items, ctx);
        }
        let lead: Vec<String> = std::iter::once(instructions)
            .chain(items.iter().take_while(|i| !by_model(i)).map(text_of))
            .collect();
        project = lead.iter().find_map(|t| find_project(t));
        if tools && !stateful {
            if let Some(block) = block(ctx, &lead, project.as_ref(), &conversation) {
                if inject(items, list == "messages", &block) {
                    added_est = tokens::estimate(&block);
                }
            }
        }
    }
    Ok(Transformed {
        body: serde_json::to_vec(&v)?,
        project,
        model_in: model.clone(),
        model_out: model,
        route: None,
        saved_est,
        saved_new,
        added_est,
        stream,
    })
}

fn has_tools(v: &Value) -> bool {
    let non_empty = |v: &Value| {
        v.get("tools")
            .and_then(Value::as_array)
            .is_some_and(|t| !t.is_empty())
    };
    // Codex sends its tools as an `additional_tools` input item.
    non_empty(v)
        || v.get("input")
            .and_then(Value::as_array)
            .is_some_and(|items| {
                items
                    .iter()
                    .any(|i| str_of(i, "type") == "additional_tools" && non_empty(i))
            })
}

/// Was this item produced by the model (as opposed to the client)?
fn by_model(item: &Value) -> bool {
    let kind = str_of(item, "type");
    str_of(item, "role") == "assistant" || kind == "reasoning" || kind.ends_with("_call")
}

fn text_of(item: &Value) -> String {
    match item.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

pub(crate) fn find_project(text: &str) -> Option<PathBuf> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"<cwd>([^<\n]+)</cwd>|(?i:working directory):\s*([^\n]+)|Workspace Directories:\**\s*- ([^\n]+)",
        )
        .unwrap()
    });
    let c = re.captures(text)?;
    project_dir(c.iter().skip(1).flatten().next()?.as_str())
}

/// The client's own cache key when it sends one, else the first user message.
fn conversation_key(v: &Value, list: &str) -> String {
    let key = match str_of(v, "prompt_cache_key") {
        "" => v
            .get(list)
            .and_then(Value::as_array)
            .and_then(|a| a.iter().find(|i| str_of(i, "role") == "user"))
            .map(text_of)
            .unwrap_or_default(),
        k => k.to_string(),
    };
    ao_core::sha256_hex(key.as_bytes())
}

// ---------------------------------------------------------------- tool results

/// Arguments of every call whose output may be rewritten, by call id.
fn eligible_calls(items: &[Value], ctx: &Ctx) -> HashMap<String, String> {
    let mut calls = HashMap::new();
    let mut add = |id: &str, name: &str, namespace: &str, args: String| {
        let listed = ctx.cfg.transform.tools.iter().any(|t| t == name);
        let mcp = name.starts_with("mcp__") || namespace.starts_with("mcp__");
        if !id.is_empty() && (listed || mcp) && !needs_exact_output(&args) {
            calls.insert(id.to_string(), args);
        }
    };
    for i in items {
        if matches!(str_of(i, "type"), "function_call" | "custom_tool_call") {
            let args = format!("{}{}", str_of(i, "arguments"), str_of(i, "input"));
            add(
                str_of(i, "call_id"),
                str_of(i, "name"),
                str_of(i, "namespace"),
                args,
            );
        }
        for c in i
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(f) = c.get("function") {
                let args = str_of(f, "arguments").to_string();
                add(str_of(c, "id"), str_of(f, "name"), "", args);
            }
        }
    }
    calls
}

/// These agents read files through the shell and then edit from what they saw, so
/// a call that prints a file is treated like Claude Code's `Read`. So is one that
/// fetches text we omitted earlier.
pub(crate) fn needs_exact_output(args: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(?:^|[\s"'`;&|(/])(?:cat|bat|nl|head|tail|less|more|sed|awk)\s|\bao['"\\]*\s+show\b|/ao/blob/"#,
        )
        .unwrap()
    })
    .is_match(args)
}

/// These formats have no error flag; agents state the exit code at the top or the end.
pub(crate) fn failed(output: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)\bexit(?:ed with)?[ _]code:? ?-?[1-9]").unwrap());
    let end = output.char_indices().rev().nth(400).map_or(0, |(i, _)| i);
    let head = output
        .char_indices()
        .nth(400)
        .map_or(output.len(), |(i, _)| i);
    re.is_match(&output[..head]) || re.is_match(&output[end..])
}

/// Returns estimated tokens saved: (all outputs, outputs first sent in this request).
fn shrink_outputs(items: &mut [Value], ctx: &Ctx) -> (u64, u64) {
    let calls = eligible_calls(items, ctx);
    let first_new = items.iter().rposition(by_model).map_or(0, |i| i + 1);
    let (mut saved, mut new) = (0usize, 0usize);
    for (i, item) in items.iter_mut().enumerate() {
        let (id, field) = if str_of(item, "role") == "tool" {
            ("tool_call_id", "content")
        } else if matches!(
            str_of(item, "type"),
            "function_call_output" | "custom_tool_call_output"
        ) {
            ("call_id", "output")
        } else {
            continue;
        };
        if !calls.contains_key(str_of(item, id)) {
            continue;
        }
        let is_error = match item.get(field) {
            Some(Value::String(s)) => failed(s),
            Some(Value::Array(parts)) => parts.iter().any(|p| failed(str_of(p, "text"))),
            _ => continue,
        };
        let before = saved;
        let mut shrink = |s: &mut String| {
            if let Some(out) = shrink_text(ctx, s, !is_error) {
                saved += s.len().saturating_sub(out.len());
                *s = out;
            }
        };
        match item.get_mut(field) {
            Some(Value::String(s)) => shrink(s),
            Some(Value::Array(parts)) => {
                for p in parts {
                    if let Some(Value::String(s)) = p.get_mut("text") {
                        shrink(s);
                    }
                }
            }
            _ => {}
        }
        if i >= first_new {
            new += saved - before;
        }
    }
    (tokens::estimate_bytes(saved), tokens::estimate_bytes(new))
}

// ------------------------------------------------------------------- injection

pub(crate) fn block(
    ctx: &Ctx,
    lead: &[String],
    project: Option<&PathBuf>,
    conv: &str,
) -> Option<String> {
    let t = &ctx.cfg.transform;
    let has = |tag: &str| lead.iter().any(|s| s.contains(tag));
    let memory = project
        .filter(|_| t.inject_memory && !has("<ao-memory>"))
        .and_then(|root| (ctx.memory)(root, conv));
    let mut out = Vec::new();
    if t.guidelines && !has("<ao-guidelines>") {
        out.push(guidelines(ctx.cfg, memory.is_some() || has("<ao-memory>")));
    }
    out.extend(memory);
    (!out.is_empty()).then(|| out.join("\n\n"))
}

/// Put `block` in front of the conversation, at a place that stays the same on
/// every later turn. Returns false if there is no such place.
fn inject(items: &mut Vec<Value>, chat: bool, block: &str) -> bool {
    if !chat {
        let Some(at) = items.iter().position(|i| str_of(i, "role") == "user") else {
            return false;
        };
        items.insert(
            at,
            json!({"type":"message","role":"developer","content":[{"type":"input_text","text":block}]}),
        );
        return true;
    }
    // Extend the client's own system message: some compatible servers accept only one.
    let system = items
        .first_mut()
        .filter(|m| matches!(str_of(m, "role"), "system" | "developer"));
    match system.map(|m| m.get_mut("content")) {
        Some(Some(Value::String(s))) => {
            s.push_str("\n\n");
            s.push_str(block);
        }
        Some(Some(Value::Array(parts))) => parts.push(json!({"type":"text","text":block})),
        Some(_) => return false,
        None => items.insert(0, json!({"role":"system","content":block})),
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use ao_core::{Config, Db};
    use std::path::Path;

    fn big() -> String {
        (0..3000).map(|i| format!("line {i} of output\n")).collect()
    }

    fn go(v: &Value) -> (Transformed, Value) {
        let cfg = Config::default();
        let db: Db = ao_core::db::open_at(Path::new(":memory:")).unwrap();
        let memory = |_: &Path, _: &str| Some("<ao-memory>\nm\n</ao-memory>".to_string());
        let ctx = Ctx {
            cfg: &cfg,
            db: &db,
            memory: &memory,
        };
        let t = run(&ctx, &serde_json::to_vec(v).unwrap()).unwrap();
        let out = serde_json::from_slice(&t.body).unwrap();
        (t, out)
    }

    /// Shaped like a real Codex 0.154 request.
    fn responses(name: &str, args: &str, output: Value) -> Value {
        let (call, result, field) = if name == "exec" {
            ("custom_tool_call", "custom_tool_call_output", "input")
        } else {
            ("function_call", "function_call_output", "arguments")
        };
        json!({"model":"gpt-x","stream":true,"prompt_cache_key":"k","input":[
            {"type":"additional_tools","role":"developer","tools":[{"type":"custom","name":"exec"}]},
            {"type":"message","role":"developer","content":[{"type":"input_text","text":"You are Codex"}]},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>\n  <cwd>/</cwd>\n</environment_context>"}]},
            {"type":call,"call_id":"c1","name":name, field: args},
            {"type":result,"call_id":"c1","output":output}]})
    }

    fn chat(system: Value) -> Value {
        json!({"model":"m","tools":[{"type":"function"}],"messages":[
            {"role":"system","content":system},{"role":"user","content":"go"},
            {"role":"assistant","tool_calls":[{"id":"c1","type":"function",
                "function":{"name":"bash","arguments":"{\"command\":\"make\"}"}}]},
            {"role":"tool","tool_call_id":"c1","content":big()}]})
    }

    #[test]
    fn trims_both_codex_tool_shapes_and_records_the_project() {
        let plain = responses("exec_command", r#"{"cmd":"make"}"#, json!(big()));
        let (t, out) = go(&plain);
        assert!(out["input"][5]["output"]
            .as_str()
            .unwrap()
            .contains("ao show "));
        assert!(t.saved_new > 5000 && t.saved_new == t.saved_est);
        assert_eq!(t.project.as_deref(), Some(Path::new("/")));

        let parts = json!([{"type":"input_text","text":"Script completed"},{"type":"input_text","text":big()}]);
        let js = r#"const r = await tools.exec_command({"cmd":"make"}); text(r.output)"#;
        let out = go(&responses("exec", js, parts)).1;
        assert_eq!(out["input"][5]["output"][0]["text"], "Script completed");
        assert!(out["input"][5]["output"][1]["text"]
            .as_str()
            .unwrap()
            .contains("[ao:"));
    }

    #[test]
    fn exact_text_and_failures_are_not_cut() {
        for (name, args, output) in [
            ("exec_command", r#"{"cmd":"sed -n '1,900p' a.rs"}"#, big()),
            ("exec", r#"tools.exec_command({cmd:"cat a.rs"})"#, big()),
            (
                "exec_command",
                r#"{"cmd":"ao show 0123456789abcdef"}"#,
                big(),
            ),
            ("apply_patch", "x", big()),
            (
                "exec_command",
                r#"{"cmd":"make"}"#,
                format!("Process exited with code 2\n{}", big()),
            ),
        ] {
            let out = go(&responses(name, args, json!(output))).1;
            assert_eq!(out["input"][5]["output"], output, "{name} {args}");
        }
    }

    #[test]
    fn injected_item_and_history_are_stable_across_turns() {
        let mut v = responses("exec_command", r#"{"cmd":"make"}"#, json!(big()));
        let a = go(&v).1;
        assert_eq!(a["input"][2]["role"], "developer");
        let text = a["input"][2].to_string();
        assert!(text.contains("<ao-guidelines>") && text.contains("<ao-memory>"));
        let items = v["input"].as_array_mut().unwrap();
        items.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}));
        items.push(
            json!({"type":"message","role":"user","content":[{"type":"input_text","text":"more"}]}),
        );
        let (t, b) = go(&v);
        let n = a["input"].as_array().unwrap().len();
        assert_eq!(
            a["input"].as_array().unwrap()[..],
            b["input"].as_array().unwrap()[..n]
        );
        assert_eq!(t.saved_new, 0);
        assert_eq!(go(&b).1, b, "idempotent");
    }

    #[test]
    fn chat_completions_extend_the_single_system_message() {
        let (t, out) = go(&chat(json!("be nice")));
        assert_eq!(out["messages"].as_array().unwrap().len(), 4);
        let sys = out["messages"][0]["content"].as_str().unwrap();
        assert!(sys.starts_with("be nice\n\n<ao-guidelines>"));
        assert!(out["messages"][3]["content"]
            .as_str()
            .unwrap()
            .contains("[ao:"));
        assert!(t.saved_est > 5000);
        let out = go(&chat(json!([{"type":"text","text":"a"}]))).1;
        assert_eq!(out["messages"][0]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn nothing_is_injected_without_tools_or_with_server_side_history() {
        let plain = json!({"model":"m","input":[{"role":"user","content":"hi"}]});
        assert_eq!(go(&plain).1, plain);
        let text = json!({"model":"m","input":"hi","tools":[{"type":"function"}]});
        assert_eq!(go(&text).1, text);
        let mut v = responses("exec_command", "{}", json!("ok"));
        v["previous_response_id"] = json!("r1");
        let (t, out) = go(&v);
        assert_eq!((t.added_est, &out), (0, &v));
    }
}
