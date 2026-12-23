use anyhow::Result;

fn line(ok: bool, msg: &str) {
    println!("[{}] {msg}", if ok { " ok " } else { "FAIL" });
}

pub fn run() -> Result<i32> {
    let mut bad = 0;
    let mut check = |ok: bool, msg: String| {
        if !ok {
            bad += 1;
        }
        line(ok, &msg);
    };
    let cfg_path = ao_core::paths::config_path();
    let cfg = ao_core::Config::load(&cfg_path);
    check(
        cfg.is_ok(),
        match &cfg {
            Ok(_) => format!(
                "config {} ({})",
                cfg_path.display(),
                if cfg_path.exists() {
                    "loaded"
                } else {
                    "absent, defaults"
                }
            ),
            Err(e) => format!("config {}: {e:#}", cfg_path.display()),
        },
    );
    let cfg = cfg.unwrap_or_default();
    check(
        ao_core::db::open().is_ok(),
        format!("database {}", ao_core::paths::db_path().display()),
    );
    check(
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok(),
        "git available (needed for working-tree verification)".into(),
    );
    let settings = std::env::var_os("HOME")
        .map(|h| std::path::PathBuf::from(h).join(".claude/settings.json"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default();
    check(
        settings.contains("hook pre-tool-use"),
        "Claude Code hooks installed (run `ao init`)".into(),
    );
    check(
        std::process::Command::new("claude")
            .arg("--version")
            .output()
            .is_ok(),
        "`claude` on PATH".into(),
    );
    let addr = cfg.server.bind.replace("0.0.0.0", "127.0.0.1");
    let up = crate::launch::health(Some(addr.clone())) == 0;
    println!(
        "[{}] proxy at http://{addr} ({})",
        if up { " ok " } else { "info" },
        if up {
            "running"
        } else {
            "not running — `ao claude` or `ao proxy` starts it"
        }
    );
    for (name, p) in &cfg.providers {
        check(
            std::env::var(&p.api_key_env).is_ok(),
            format!("provider '{name}': ${} set", p.api_key_env),
        );
    }
    if cfg.pricing.is_empty() {
        println!("[info] no [pricing] configured: `ao gain` will show tokens but not dollars");
    }
    Ok(if bad == 0 { 0 } else { 1 })
}
