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
        .env("AO_CONFIG", dir.join("ao.toml"));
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
fn background_process_does_not_block_the_run() {
    let d = tempfile::tempdir().unwrap();
    let t = Instant::now();
    let (out, code) = stdout(ao(d.path()).args(["run", "-c", "(sleep 12 &); echo hi"]));
    assert_eq!((out.as_str(), code), ("hi\n", Some(0)));
    assert!(t.elapsed() < Duration::from_secs(8), "{:?}", t.elapsed());
}

#[test]
fn init_keeps_symlink_permissions_and_key_order() {
    let d = tempfile::tempdir().unwrap();
    let real = d.path().join("real.json");
    let link = d.path().join("settings.json");
    std::fs::write(&real, "{\"z\":1,\"a\":2}").unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let init = |extra: &[&str]| {
        let s = ao(d.path())
            .args(["init", "--settings"])
            .arg(&link)
            .args(extra)
            .output()
            .unwrap();
        assert!(s.status.success());
        assert!(link.is_symlink());
        let mode = std::fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::read_to_string(&real).unwrap()
    };
    let on = init(&[]);
    assert!(on.contains("hook pre-tool-use"));
    assert!(on.find("\"z\"").unwrap() < on.find("\"a\"").unwrap());
    let off = init(&["--uninstall"]);
    assert!(!off.contains("hook") && off.contains("\"z\": 1"));
}
