use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;

fn is_ours(entry: &Value) -> bool {
    entry["hooks"].as_array().is_some_and(|hs| {
        hs.iter().any(|h| {
            h["command"].as_str().is_some_and(|c| {
                (c.ends_with(" hook pre-tool-use") || c.ends_with(" hook session-start"))
                    && c.contains("ao")
            })
        })
    })
}

fn q(exe: &str) -> String {
    format!("'{}'", exe.replace('\'', r"'\''"))
}

/// Remove our entries (if any) and, unless uninstalling, add them back.
pub fn apply(mut settings: Value, exe: &str, install: bool) -> Value {
    if !settings.is_object() {
        settings = json!({});
    }
    let hooks = settings
        .as_object_mut()
        .unwrap()
        .entry("hooks")
        .or_insert_with(|| json!({}));
    if !hooks.is_object() {
        *hooks = json!({});
    }
    for event in ["PreToolUse", "SessionStart"] {
        let arr = hooks
            .as_object_mut()
            .unwrap()
            .entry(event)
            .or_insert_with(|| json!([]));
        if let Some(a) = arr.as_array_mut() {
            a.retain(|e| !is_ours(e));
        }
    }
    if install {
        let pre = json!({"matcher":"Bash","hooks":[{"type":"command","command":format!("{} hook pre-tool-use", q(exe))}]});
        let start = json!({"hooks":[{"type":"command","command":format!("{} hook session-start", q(exe))}]});
        hooks["PreToolUse"].as_array_mut().unwrap().push(pre);
        hooks["SessionStart"].as_array_mut().unwrap().push(start);
    }
    // Tidy: drop now-empty event arrays we created.
    if let Some(o) = hooks.as_object_mut() {
        o.retain(|_, v| v.as_array().is_none_or(|a| !a.is_empty()));
    }
    if hooks.as_object().is_some_and(|o| o.is_empty()) {
        settings.as_object_mut().unwrap().remove("hooks");
    }
    settings
}

pub fn run(path: Option<PathBuf>, uninstall: bool) -> Result<()> {
    let path = path.unwrap_or_else(|| dirs_home().join(".claude").join("settings.json"));
    // Follow a symlink (dotfile managers) instead of replacing it with a file.
    let path = path.canonicalize().unwrap_or(path);
    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    let current: Value = match std::fs::read_to_string(&path) {
        Ok(s) if !s.trim().is_empty() => serde_json::from_str(&s)
            .with_context(|| format!("{} is not valid JSON; fix it first", path.display()))?,
        Ok(_) => json!({}),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let updated = apply(current.clone(), &exe, !uninstall);
    if updated == current {
        println!("nothing to change in {}", path.display());
        return Ok(());
    }
    if path.exists() {
        let backup = path.with_extension("json.ao-backup");
        if !backup.exists() {
            std::fs::copy(&path, &backup)?;
            println!("backup: {}", backup.display());
        }
    } else if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.ao-tmp");
    // Settings can hold tokens: never widen the file's permissions.
    let file = std::fs::File::create(&tmp)?;
    if let Ok(meta) = std::fs::metadata(&path) {
        file.set_permissions(meta.permissions())?;
    }
    (&file).write_all((serde_json::to_string_pretty(&updated)? + "\n").as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&tmp, &path)?;
    if uninstall {
        println!("removed ao hooks from {}", path.display());
    } else {
        println!("installed ao hooks in {}\n  PreToolUse(Bash) -> output filtering\n  SessionStart     -> repo map refresh", path.display());
        println!("restart Claude Code to load them. Optional: route API traffic through the proxy with `ao claude`.");
    }
    Ok(())
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_is_idempotent_and_preserves_user_hooks() {
        let user = json!({"theme":"dark","hooks":{"PreToolUse":[{"matcher":"Edit","hooks":[{"type":"command","command":"fmt.sh"}]}]}});
        let once = apply(user.clone(), "/usr/bin/ao", true);
        let twice = apply(once.clone(), "/usr/bin/ao", true);
        assert_eq!(once, twice);
        assert_eq!(once["theme"], "dark");
        let pre = once["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[0]["hooks"][0]["command"], "fmt.sh");
        assert_eq!(once["hooks"]["SessionStart"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn uninstall_restores_original() {
        let user = json!({"hooks":{"PreToolUse":[{"matcher":"Edit","hooks":[{"type":"command","command":"fmt.sh"}]}]}});
        let back = apply(apply(user.clone(), "/x/ao", true), "/x/ao", false);
        assert_eq!(back, user);
        assert_eq!(
            apply(apply(json!({}), "/x/ao", true), "/x/ao", false),
            json!({})
        );
    }

    #[test]
    fn upgrades_stale_path() {
        let old = apply(json!({}), "/old/ao", true);
        let new = apply(old, "/new/ao", true);
        assert_eq!(new["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
        assert!(new["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains("/new/ao"));
    }
}
