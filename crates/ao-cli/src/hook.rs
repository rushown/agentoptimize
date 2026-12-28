//! `ao hook`: one entry point for agents that describe events as JSON on stdin.
//! It acts on `hook_event_name`, so an agent can send it any event.
//!
//! Output is filtered after the command has run. The command itself is never
//! changed, so the agent's own permission rules and prompts are not involved.
//! Any failure results in "do nothing": a hook must never break the session.

use ao_filters::{runner, FilterSet};
use serde_json::{json, Value};
use std::io::Read;
use std::path::Path;

pub fn run() {
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        return;
    }
    let Ok(v) = serde_json::from_str::<Value>(&input) else {
        return;
    };
    match v.get("hook_event_name").and_then(Value::as_str) {
        Some("SessionStart") => session_start(&v),
        Some("PostToolUse") if std::env::var_os("AO_DISABLE").is_none() => {
            if let Some(cwd) = v.get("cwd").and_then(Value::as_str) {
                let _ = std::env::set_current_dir(cwd); // savings are recorded per project
            }
            let filter = |command: &str, raw: &str, exit_code: Option<i32>| {
                runner::filter(command, raw, exit_code, Default::default())
            };
            if let Some(out) = post_tool_use(&v, &FilterSet::load(), &filter) {
                println!("{out}");
            }
        }
        _ => {}
    }
}

type Filter<'a> = &'a dyn Fn(&str, &str, Option<i32>) -> String;

/// Returns the hook response JSON, or `None` to leave the output alone.
fn post_tool_use(v: &Value, set: &FilterSet, filter: Filter) -> Option<Value> {
    if v.get("tool_name")?.as_str()? != "Bash" {
        return None;
    }
    let command = v.pointer("/tool_input/command")?.as_str()?;
    if !set.should_filter(command) {
        return None;
    }
    let response = v.get("tool_response")?;
    if let Some(raw) = response.get("stdout").and_then(Value::as_str) {
        // Structured result, sent only for successful commands.
        let set = |k: &str| {
            response
                .get(k)
                .is_some_and(|x| !matches!(x, Value::Null | Value::Bool(false)))
        };
        if set("interrupted")
            || set("isImage")
            || set("backgroundTaskId")
            || set("persistedOutputPath")
        {
            return None;
        }
        // After `;`, `||` or a new line, success says nothing about the earlier parts.
        let sure = !command.trim().contains([';', '\n']) && !command.contains("||");
        let text = filter(command, raw, sure.then_some(0));
        let mut updated = response.clone();
        updated["stdout"] = json!(text);
        return (text.len() < raw.len()).then(|| {
            json!({"hookSpecificOutput":
                {"hookEventName": "PostToolUse", "updatedToolOutput": updated}})
        });
    }
    // Plain text, as Codex sends it. There, `continue: false` replaces the output and
    // the turn goes on; elsewhere it stops the agent, so insist on Codex's `turn_id`.
    // The exit code is not given, so nothing may be summarised as a success.
    v.get("turn_id")?;
    let raw = response.as_str()?;
    let text = filter(command, raw, None);
    (text.len() < raw.len()).then(|| json!({"continue": false, "stopReason": text}))
}

fn session_start(v: &Value) {
    let Some(cwd) = v.get("cwd").and_then(Value::as_str) else {
        return;
    };
    let Ok(cfg) = ao_core::Config::load_default() else {
        return;
    };
    let Ok(db) = ao_core::db::open() else { return };
    let root = ao_core::paths::project_root(Path::new(cwd));
    // Prints nothing: SessionStart stdout would be added to the model's context.
    let _ = ao_memory::index_project(&db, &root, cfg.memory.max_files, cfg.memory.max_file_kb);
    let _ = ao_core::maintain(&db, &cfg);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn go(command: &str, response: Value, extra: Value) -> Option<Value> {
        let mut v = json!({"hook_event_name":"PostToolUse","tool_name":"Bash",
            "tool_input":{"command":command},"tool_response":response});
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        let filter = |_: &str, _: &str, code: Option<i32>| format!("{code:?}");
        post_tool_use(&v, &FilterSet::builtin_only(), &filter)
    }

    #[test]
    fn structured_output_keeps_its_shape() {
        let r = json!({"stdout":"a long output","stderr":"e","interrupted":false,"isImage":false});
        let out = go("cargo test", r, json!({})).unwrap();
        assert_eq!(
            out["hookSpecificOutput"]["updatedToolOutput"],
            json!({"stdout":"Some(0)","stderr":"e","interrupted":false,"isImage":false})
        );
    }

    #[test]
    fn success_is_only_assumed_when_every_part_succeeded() {
        let code = |command| {
            let r = json!({"stdout":"a long output"});
            let out = go(command, r, json!({})).unwrap();
            out["hookSpecificOutput"]["updatedToolOutput"]["stdout"].clone()
        };
        assert_eq!(code("cd a && cargo test"), "Some(0)");
        assert_eq!(code("cargo test; cd a"), "None");
        assert_eq!(code("cargo test || true"), "None");
        assert_eq!(code("cargo test\ncd a"), "None");
    }

    #[test]
    fn plain_output_is_replaced_only_where_that_does_not_stop_the_agent() {
        let out = go("cargo test", json!("a long output"), json!({"turn_id":"t"}));
        assert_eq!(out.unwrap(), json!({"continue":false,"stopReason":"None"}));
        assert!(go("cargo test", json!("a long output"), json!({})).is_none());
    }

    #[test]
    fn everything_else_is_left_alone() {
        let r = || json!({"stdout":"a long output"});
        assert!(go("cat a.rs", r(), json!({})).is_none());
        assert!(go("cargo test && cat a.rs | head", r(), json!({})).is_none());
        assert!(go("cargo test", r(), json!({"tool_name":"Read"})).is_none());
        assert!(go("cargo test", json!({"stdout":"short"}), json!({})).is_none());
        for k in [
            "interrupted",
            "isImage",
            "backgroundTaskId",
            "persistedOutputPath",
        ] {
            let mut r = r();
            r[k] = json!(true);
            assert!(go("cargo test", r, json!({})).is_none(), "{k}");
        }
    }
}
