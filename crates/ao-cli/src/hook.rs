//! Claude Code hook handlers. These run on every tool call, so they must be
//! fast and — above all — must never break the session: any failure results
//! in "do nothing".

use crate::perms::{Rules, Verdict};
use ao_filters::FilterSet;
use clap::ValueEnum;
use serde_json::{json, Value};
use std::io::Read;

#[derive(Clone, Copy, ValueEnum)]
pub enum Kind {
    PreToolUse,
    SessionStart,
}

pub fn run(kind: Kind) {
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        return;
    }
    let Ok(v) = serde_json::from_str::<Value>(&input) else {
        return;
    };
    match kind {
        Kind::PreToolUse => {
            if std::env::var_os("AO_DISABLE").is_some() {
                return;
            }
            let exe = std::env::current_exe()
                .ok()
                .map(|p| p.to_string_lossy().into_owned());
            if let Some(exe) = exe {
                let cwd = v.get("cwd").and_then(Value::as_str).unwrap_or(".");
                let rules = Rules::load(std::path::Path::new(cwd));
                if let Some(out) = pre_tool_use(&v, &exe, &FilterSet::load(), &rules) {
                    println!("{out}");
                }
            }
        }
        Kind::SessionStart => session_start(&v),
    }
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Returns the hook response JSON, or `None` to leave the command alone.
///
/// `permissionDecision` is only ever `allow`, and only when the user's own
/// rules already allow every part of the original command (see `perms`).
pub fn pre_tool_use(v: &Value, exe: &str, set: &FilterSet, rules: &Rules) -> Option<Value> {
    if v.get("tool_name")?.as_str()? != "Bash" {
        return None;
    }
    let input = v.get("tool_input")?;
    let command = input.get("command")?.as_str()?;
    if input
        .get("run_in_background")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return None;
    }
    if !set.should_wrap(command) {
        return None;
    }
    let verdict = rules.verdict(command);
    if verdict == Verdict::Blocked {
        return None;
    }
    let mut updated = input.clone();
    updated["command"] = Value::String(format!(
        "{} run -c {}",
        shell_quote(exe),
        shell_quote(command)
    ));
    let mut out = json!({"hookEventName": "PreToolUse", "updatedInput": updated});
    if verdict == Verdict::Allow {
        out["permissionDecision"] = json!("allow");
        out["permissionDecisionReason"] =
            json!("ao: original command already allowed by your permission rules");
    }
    Some(json!({ "hookSpecificOutput": out }))
}

fn session_start(v: &Value) {
    let Some(cwd) = v.get("cwd").and_then(Value::as_str) else {
        return;
    };
    let Ok(cfg) = ao_core::Config::load_default() else {
        return;
    };
    let Ok(db) = ao_core::db::open() else { return };
    let root = ao_core::paths::project_root(std::path::Path::new(cwd));
    // Prints nothing: SessionStart stdout would be added to the model's context.
    let _ = ao_memory::index_project(&db, &root, cfg.memory.max_files, cfg.memory.max_file_kb);
    let _ = ao_core::maintain(&db, &cfg);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(cmd: &str) -> Value {
        json!({"tool_name":"Bash","tool_input":{"command":cmd,"description":"d","timeout":5000}})
    }

    #[test]
    fn rewrites_known_commands_and_preserves_other_fields() {
        let set = FilterSet::builtin_only();
        let out = pre_tool_use(
            &input("cargo test --all"),
            "/opt/ao",
            &set,
            &Rules::default(),
        )
        .unwrap();
        let u = &out["hookSpecificOutput"]["updatedInput"];
        assert_eq!(u["command"], "'/opt/ao' run -c 'cargo test --all'");
        assert_eq!(u["description"], "d");
        assert_eq!(u["timeout"], 5000);
        assert!(out["hookSpecificOutput"]
            .get("permissionDecision")
            .is_none());
    }

    #[test]
    fn quotes_embedded_single_quotes() {
        let set = FilterSet::builtin_only();
        let out = pre_tool_use(
            &input("git log --grep='fix bug'"),
            "/ao",
            &set,
            &Rules::default(),
        )
        .unwrap();
        assert_eq!(
            out["hookSpecificOutput"]["updatedInput"]["command"],
            r#"'/ao' run -c 'git log --grep='\''fix bug'\'''"#
        );
    }

    #[test]
    fn leaves_everything_else_alone() {
        let set = FilterSet::builtin_only();
        let r = Rules::default();
        assert!(pre_tool_use(&input("echo hi"), "/ao", &set, &r).is_none());
        assert!(pre_tool_use(&input("cargo test | head"), "/ao", &set, &r).is_none());
        assert!(pre_tool_use(&input("cd x && cargo build"), "/ao", &set, &r).is_none());
        assert!(pre_tool_use(
            &json!({"tool_name":"Read","tool_input":{"file_path":"x"}}),
            "/ao",
            &set,
            &r
        )
        .is_none());
        let mut bg = input("cargo run");
        bg["tool_input"]["run_in_background"] = json!(true);
        assert!(pre_tool_use(&bg, "/ao", &set, &r).is_none());
        assert!(pre_tool_use(&json!({}), "/ao", &set, &r).is_none());
    }

    #[test]
    fn respects_user_permission_rules() {
        let set = FilterSet::builtin_only();
        let rules = Rules::from_settings(&[json!({"permissions":{
            "allow":["Bash(cargo test:*)"],"deny":["Bash(git push:*)"]}})]);
        let allowed = pre_tool_use(&input("cargo test"), "/ao", &set, &rules).unwrap();
        assert_eq!(allowed["hookSpecificOutput"]["permissionDecision"], "allow");
        let neutral = pre_tool_use(&input("cargo build"), "/ao", &set, &rules).unwrap();
        assert!(neutral["hookSpecificOutput"]
            .get("permissionDecision")
            .is_none());
        assert!(pre_tool_use(&input("git push origin x"), "/ao", &set, &rules).is_none());
    }
}
