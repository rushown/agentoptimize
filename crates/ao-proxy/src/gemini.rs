//! Request rewriting for the Gemini format (`generateContent`). Follows the same
//! rules as `transform` and `openai`.

use crate::openai::{block, failed, find_project, needs_exact_output, str_of};
use crate::transform::{shrink_text, Ctx, Transformed};
use anyhow::{bail, Result};
use ao_core::tokens;
use serde_json::{json, Value};

/// `rest` is the request path, e.g. `/v1beta/models/NAME:streamGenerateContent`.
/// Returns the model name if the request generates content.
pub fn model_of(rest: &str) -> Option<&str> {
    let (model, action) = rest
        .split('?')
        .next()?
        .rsplit_once("/models/")?
        .1
        .split_once(':')?;
    matches!(action, "generateContent" | "streamGenerateContent").then_some(model)
}

pub fn run(ctx: &Ctx, raw: &[u8], model: &str) -> Result<Transformed> {
    let mut v: Value = serde_json::from_slice(raw)?;
    if !v.is_object() {
        bail!("request body is not a JSON object");
    }
    let (mut saved_est, mut saved_new, mut added_est) = (0, 0, 0);
    let mut project = None;
    let mut lead = vec![texts(v.get("systemInstruction"))];
    if let Some(contents) = v.get_mut("contents").and_then(Value::as_array_mut) {
        if ctx.cfg.transform.normalize_tool_results {
            (saved_est, saved_new) = shrink_responses(contents, ctx);
        }
        lead.extend(
            contents
                .iter()
                .take_while(|c| str_of(c, "role") != "model")
                .map(|c| texts(Some(c))),
        );
        project = lead.iter().find_map(|t| find_project(t));
    }
    let tools = v
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|t| !t.is_empty());
    // A cached prefix already fixes the system instruction.
    if tools && v.get("cachedContent").is_none() {
        let conversation = ao_core::sha256_hex(lead.get(1).map_or("", |s| s).as_bytes());
        if let Some(text) = block(ctx, &lead, project.as_ref(), &conversation) {
            if inject(&mut v, &text) {
                added_est = tokens::estimate(&text);
            }
        }
    }
    Ok(Transformed {
        body: serde_json::to_vec(&v)?,
        project,
        model_in: model.to_string(),
        model_out: model.to_string(),
        route: None,
        saved_est,
        saved_new,
        added_est,
        stream: false,
    })
}

fn parts(content: &Value) -> impl Iterator<Item = &Value> {
    content
        .get("parts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn texts(content: Option<&Value>) -> String {
    content
        .into_iter()
        .flat_map(parts)
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

fn inject(v: &mut Value, text: &str) -> bool {
    match v.get_mut("systemInstruction") {
        None => v["systemInstruction"] = json!({"parts":[{"text":text}]}),
        Some(s) => match s.get_mut("parts").and_then(Value::as_array_mut) {
            Some(parts) => parts.push(json!({"text":text})),
            None => return false,
        },
    }
    true
}

/// Returns estimated tokens saved: (all results, results first sent in this request).
fn shrink_responses(contents: &mut [Value], ctx: &Ctx) -> (u64, u64) {
    let is_model = |c: &Value| str_of(c, "role") == "model";
    let first_new = contents.iter().rposition(is_model).map_or(0, |i| i + 1);
    let (mut saved, mut new) = (0usize, 0usize);
    // Calls of the latest model turn: (id, name, whether the output must stay exact).
    let mut calls: Vec<(String, String, bool)> = Vec::new();
    for (i, c) in contents.iter_mut().enumerate() {
        if is_model(c) {
            calls = parts(c)
                .filter_map(|p| p.get("functionCall"))
                .map(|f| {
                    let args = f.get("args").map(Value::to_string).unwrap_or_default();
                    let exact = needs_exact_output(&args);
                    (str_of(f, "id").into(), str_of(f, "name").into(), exact)
                })
                .collect();
            continue;
        }
        let before = saved;
        for p in c
            .get_mut("parts")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            let Some(r) = p.get_mut("functionResponse") else {
                continue;
            };
            let (id, name) = (str_of(r, "id"), str_of(r, "name"));
            // Ids are optional. Without one, every call of that name must qualify.
            let mut matching = calls
                .iter()
                .filter(|(i, n, _)| n == name && (id.is_empty() || i.is_empty() || i == id))
                .peekable();
            let listed =
                name.starts_with("mcp_") || ctx.cfg.transform.tools.iter().any(|t| t == name);
            if !listed || matching.peek().is_none() || matching.any(|(_, _, exact)| *exact) {
                continue;
            }
            if let Some(Value::String(s)) = r.pointer_mut("/response/output") {
                if let Some(out) = shrink_text(ctx, s, !failed(s)) {
                    saved += s.len().saturating_sub(out.len());
                    *s = out;
                }
            }
        }
        if i >= first_new {
            new += saved - before;
        }
    }
    (tokens::estimate_bytes(saved), tokens::estimate_bytes(new))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ao_core::Config;
    use std::path::Path;

    fn go(v: &Value) -> (Transformed, Value) {
        let cfg = Config::default();
        let db = ao_core::db::open_at(Path::new(":memory:")).unwrap();
        let memory = |_: &Path, _: &str| Some("<ao-memory>\nm\n</ao-memory>".to_string());
        let ctx = Ctx {
            cfg: &cfg,
            db: &db,
            memory: &memory,
        };
        let t = run(&ctx, &serde_json::to_vec(v).unwrap(), "gemini-x").unwrap();
        let out = serde_json::from_slice(&t.body).unwrap();
        (t, out)
    }

    /// Shaped like a real Gemini CLI 0.74 request.
    fn request(command: &str, end: &str) -> Value {
        let log: String = (0..3000).map(|i| format!("line {i} of output\n")).collect();
        json!({
            "systemInstruction":{"role":"user","parts":[{"text":"You are"}]},
            "tools":[{"functionDeclarations":[{"name":"run_shell_command"}]}],
            "contents":[
                {"role":"user","parts":[{"text":"- **Workspace Directories:**\n  - /\n- x"}]},
                {"role":"model","parts":[{"functionCall":{"id":"a","name":"run_shell_command","args":{"command":command}},"thoughtSignature":"s"}]},
                {"role":"user","parts":[{"functionResponse":{"id":"a","name":"run_shell_command","response":{"output":format!("{log}{end}")}}}]}]})
    }

    const OUTPUT: &str = "/contents/2/parts/0/functionResponse/response/output";

    #[test]
    fn trims_injects_and_stays_stable() {
        let mut v = request("make", "");
        let (t, a) = go(&v);
        assert!(a
            .pointer(OUTPUT)
            .unwrap()
            .as_str()
            .unwrap()
            .contains("[ao:"));
        assert_eq!(a["contents"][1], v["contents"][1]);
        assert_eq!(t.project.as_deref(), Some(Path::new("/")));
        assert!(t.saved_new > 5000 && t.added_est > 0);
        let added = a["systemInstruction"]["parts"][1]["text"].as_str().unwrap();
        assert!(added.contains("<ao-guidelines>") && added.contains("<ao-memory>"));

        let c = v["contents"].as_array_mut().unwrap();
        c.push(json!({"role":"model","parts":[{"text":"ok"}]}));
        c.push(json!({"role":"user","parts":[{"text":"more"}]}));
        let (t, b) = go(&v);
        assert_eq!(b["systemInstruction"], a["systemInstruction"]);
        assert_eq!(b["contents"][2], a["contents"][2]);
        assert_eq!(t.saved_new, 0);
        assert_eq!(go(&b).1, b, "idempotent");
    }

    #[test]
    fn exact_text_and_failures_are_not_cut() {
        for v in [
            request("cat a.rs", ""),
            request("make", "Exit Code: 2\nProcess Group PGID: 1"),
        ] {
            assert_eq!(go(&v).1.pointer(OUTPUT), v.pointer(OUTPUT));
        }
    }

    #[test]
    fn only_generation_requests_are_recognised() {
        let m = model_of("/v1beta/models/gemini-x:streamGenerateContent?alt=sse");
        assert_eq!(m, Some("gemini-x"));
        assert_eq!(model_of("/v1beta/models/gemini-x:countTokens"), None);
        assert_eq!(model_of("/v1beta/models"), None);
    }
}
