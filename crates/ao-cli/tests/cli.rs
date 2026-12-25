//! Runs the real binary, isolated from the user's data and settings.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn ao(dir: &std::path::Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_ao"));
    c.current_dir(dir)
        .env("AO_DATA_DIR", dir.join("data"))
        .env("AO_CONFIG", dir.join("ao.toml"))
        .env("TMPDIR", dir);
    c
}

fn stdout(c: &mut Command) -> (String, Option<i32>) {
    let o = c.output().unwrap();
    (String::from_utf8(o.stdout).unwrap(), o.status.code())
}

#[test]
fn run_keeps_exit_code_and_merges_streams() {
    let d = tempfile::tempdir().unwrap();
    let (out, code) = stdout(ao(d.path()).args(["run", "-c", "echo a; echo b >&2; exit 3"]));
    assert_eq!((out.as_str(), code), ("a\nb\n", Some(3)));
}

#[test]
fn show_into_a_closed_pipe_does_not_panic() {
    let d = tempfile::tempdir().unwrap();
    let (out, _) = stdout(ao(d.path()).args(["run", "-c", "seq 200000"]));
    let id = &out.split("ao show ").nth(1).unwrap()[..16];
    let mut child = ao(d.path())
        .args(["show", id])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut first)
        .unwrap();
    assert_eq!(first, "1\n");
    let mut err = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    child.wait().unwrap();
    assert_eq!(err, "");
}

#[test]
fn terminated_run_still_prints_partial_output() {
    let d = tempfile::tempdir().unwrap();
    let ready = d.path().join("ready");
    let child = ao(d.path())
        .args(["run", "-c", "echo partial; touch ready; exec sleep 30"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let t = Instant::now();
    while !ready.exists() {
        assert!(t.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(10));
    }
    // SAFETY: signals the child we just spawned and have not reaped.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let o = child.wait_with_output().unwrap();
    assert_eq!(String::from_utf8(o.stdout).unwrap(), "partial\n");
    assert_eq!(o.status.code(), Some(128 + libc::SIGTERM));
    assert!(t.elapsed() < Duration::from_secs(15));
}

#[test]
fn pipe_filters_captured_output() {
    let d = tempfile::tempdir().unwrap();
    let mut child = ao(d.path())
        .args(["pipe", "-c", "make x", "--exit-code", "0"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let big: String = (0..5000).map(|i| format!("row {i}\n")).collect();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), big.as_bytes()).unwrap();
    let out = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
    let id = &out.split("ao show ").nth(1).unwrap()[..16];
    let (full, _) = stdout(ao(d.path()).args(["show", id]));
    assert_eq!(full, big);
}

/// Agents such as Codex run commands where the data directory is read-only.
#[test]
fn read_only_data_dir_still_filters_recoverably_and_reads() {
    let d = tempfile::tempdir().unwrap();
    stdout(ao(d.path()).args(["memory", "index"]));
    let data = d.path().join("data");
    let mode = |m| std::fs::set_permissions(&data, std::fs::Permissions::from_mode(m)).unwrap();
    // `ao` puts a directory we own back to 0700, so make the path itself unusable.
    let moved = d.path().join("elsewhere");
    std::fs::rename(&data, &moved).unwrap();
    std::fs::write(&data, "").unwrap();
    let (out, code) = stdout(ao(d.path()).args(["run", "-c", "seq 200000"]));
    assert_eq!(code, Some(0));
    let id = out.split("ao show ").nth(1).unwrap()[..16].to_string();
    std::fs::remove_file(&data).unwrap();
    std::fs::rename(&moved, &data).unwrap();
    mode(0o700);
    let (full, _) = stdout(ao(d.path()).args(["show", &id, "--lines", "100000"]));
    assert_eq!(full.trim(), "100000");
    let (gain, _) = stdout(ao(d.path()).args(["gain", "--json"]));
    assert!(gain.contains("\"commands\": 1"), "{gain}");
}

#[test]
fn background_process_does_not_block_the_run() {
    let d = tempfile::tempdir().unwrap();
    let t = Instant::now();
    let (out, code) = stdout(ao(d.path()).args(["run", "-c", "(sleep 12 &); echo hi"]));
    assert_eq!((out.as_str(), code), ("hi\n", Some(0)));
    assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
}

fn hook(dir: &std::path::Path, args: &[&str], event: &str) -> (String, Option<i32>) {
    let mut child = ao(dir)
        .arg("hook")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), event.as_bytes()).unwrap();
    let o = child.wait_with_output().unwrap();
    (String::from_utf8(o.stdout).unwrap(), o.status.code())
}

#[test]
fn hook_shortens_output_and_never_fails() {
    let d = tempfile::tempdir().unwrap();
    let log = "   Compiling foo v0.1.0\\n".repeat(200) + "test result: ok. 1 passed";
    let event = format!(
        r#"{{"hook_event_name":"PostToolUse","tool_name":"Bash","tool_input":{{"command":"cargo test"}},"tool_response":{{"stdout":"{log}","stderr":""}}}}"#
    );
    let (out, code) = hook(d.path(), &[], &event);
    assert_eq!(code, Some(0));
    assert!(out.contains("updatedToolOutput") && out.contains("test result: ok"));
    assert!(!out.contains("Compiling"));
    // What versions before 0.2 installed, and garbage: silent success.
    let old = r#"{"tool_name":"Bash","tool_input":{"command":"cargo test"}}"#;
    for (args, event) in [
        (&["pre-tool-use"][..], old),
        (&["session-start"], "{}"),
        (&["--x"], "junk"),
    ] {
        assert_eq!(hook(d.path(), args, event), (String::new(), Some(0)));
    }
}

#[test]
fn guide_is_built_in() {
    let d = tempfile::tempdir().unwrap();
    assert!(stdout(ao(d.path()).arg("guide")).0.contains("ao hook"));
}
