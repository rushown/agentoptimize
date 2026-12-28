//! `ao run`: execute a shell command, filter its combined output, preserve its
//! exit code.

use crate::{engine::FilterSet, process};
use anyhow::{Context, Result};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub struct RunResult {
    pub exit_code: i32,
}

/// Output beyond twice this size loses its middle, to bound memory.
const KEEP: usize = 32 << 20;
/// Once the command has exited, wait this long for the pipe to go quiet...
const IDLE: Duration = Duration::from_millis(250);
/// ...but never longer than this. Only a process left running in the background
/// still holds the pipe by then, and it must not block the agent.
const DRAIN: Duration = Duration::from_secs(2);
/// Cap on originals kept in the temp directory when the data directory is read-only.
const SPILL_MB: u64 = 64;

#[derive(Default)]
struct Captured {
    head: Vec<u8>,
    tail: Vec<u8>,
    dropped: usize,
    done: bool,
}

impl Captured {
    fn push(&mut self, chunk: &[u8]) {
        let n = chunk.len().min(KEEP.saturating_sub(self.head.len()));
        self.head.extend_from_slice(&chunk[..n]);
        self.tail.extend_from_slice(&chunk[n..]);
        if self.tail.len() > 2 * KEEP {
            let cut = self.tail.len() - KEEP;
            self.tail.drain(..cut);
            self.dropped += cut;
        }
    }

    fn len(&self) -> usize {
        self.head.len() + self.tail.len() + self.dropped
    }

    fn take(&mut self) -> Vec<u8> {
        let mut out = std::mem::take(&mut self.head);
        if self.dropped > 0 {
            out.extend(format!("\n[… {} bytes not captured …]\n", self.dropped).bytes());
        }
        out.append(&mut self.tail);
        out
    }
}

/// Pass SIGINT/SIGTERM/SIGHUP on to the command instead of dying with its output
/// unread: a timed-out test run should still show what it printed.
#[cfg(unix)]
mod signals {
    use std::sync::atomic::{AtomicI32, Ordering};

    static CHILD: AtomicI32 = AtomicI32::new(0);

    extern "C" fn forward(sig: libc::c_int) {
        let pid = CHILD.load(Ordering::SeqCst);
        if pid > 0 {
            // SAFETY: kill(2) is async-signal-safe.
            unsafe { libc::kill(pid, sig) };
        }
    }

    pub fn forward_to(pid: u32) {
        CHILD.store(pid as i32, Ordering::SeqCst);
        let handler = forward as extern "C" fn(libc::c_int) as libc::sighandler_t;
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: the handler only touches an atomic and calls kill(2).
            unsafe {
                if libc::signal(sig, handler) == libc::SIG_IGN {
                    libc::signal(sig, libc::SIG_IGN); // e.g. under nohup
                }
            }
        }
    }

    /// The child has been reaped, so its pid may be reused.
    pub fn stop() {
        CHILD.store(0, Ordering::SeqCst);
    }
}

/// Agents run commands in bash, so use it when there is one.
fn shell() -> &'static str {
    ["/bin/bash", "/usr/bin/bash"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists())
        .unwrap_or("sh")
}

/// Run `command` via the shell's `-c` and return its merged output and exit code.
fn capture(command: &str) -> Result<(Vec<u8>, i32)> {
    let (mut reader, writer) = std::io::pipe().context("creating pipe")?;
    let mut cmd = Command::new(shell());
    cmd.arg("-c").arg(command).stdin(Stdio::inherit());
    cmd.stdout(writer.try_clone()?).stderr(writer);
    let mut child = cmd.spawn().context("starting the shell")?;
    #[cfg(unix)]
    signals::forward_to(child.id());
    drop(cmd); // closes our copies of the write end so the reader sees EOF

    let shared = Arc::new((Mutex::new(Captured::default()), Condvar::new()));
    let sink = shared.clone();
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = match reader.read(&mut buf) {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => 0,
            };
            let mut c = sink.0.lock().unwrap_or_else(|e| e.into_inner());
            c.push(&buf[..n]);
            c.done = n == 0;
            sink.1.notify_all();
            if n == 0 {
                break;
            }
        }
    });

    let status = child.wait()?;
    #[cfg(unix)]
    signals::stop();
    let exited = Instant::now();
    let mut c = shared.0.lock().unwrap_or_else(|e| e.into_inner());
    while !c.done && exited.elapsed() < DRAIN {
        let before = c.len();
        c = shared
            .1
            .wait_timeout(c, IDLE)
            .unwrap_or_else(|e| e.into_inner())
            .0;
        if !c.done && c.len() == before {
            break;
        }
    }
    Ok((c.take(), exit_code(&status)))
}

/// Run `command`, with stdout and stderr merged into one pipe so ordering
/// matches what the agent would have seen unwrapped, and print it filtered.
pub fn run(command: &str) -> Result<RunResult> {
    let started = Instant::now();
    let (buf, code) = capture(command)?;
    let raw = String::from_utf8_lossy(&buf).into_owned();
    print!("{}", filter(command, &raw, Some(code), started.elapsed()));
    Ok(RunResult { exit_code: code })
}

/// Filter the output of `command`, whoever ran it, and record the saving. Without
/// an exit code the output is treated like a failure's: never summarised.
pub fn filter(command: &str, raw: &str, code: Option<i32>, took: Duration) -> String {
    let set = FilterSet::load();
    let main = ao_core::db::open().ok();
    let spill = if main.is_none() {
        ao_core::db::open_spill()
            .inspect(|db| drop(ao_core::blobs::purge(db, 7, SPILL_MB)))
            .ok()
    } else {
        None
    };
    let db = main.as_ref().or(spill.as_ref());
    let mut p = process::process(&set, db, command, raw, code.unwrap_or(1));
    if raw.ends_with('\n') && !p.text.ends_with('\n') && !p.text.is_empty() {
        p.text.push('\n');
    }

    if let Some(db) = db {
        let cwd = std::env::current_dir().unwrap_or_default();
        let project = ao_core::paths::project_key(&cwd);
        let _ = ao_core::ledger::record_command(
            db,
            &ao_core::ledger::CommandRecord {
                project: &project,
                cmd: command,
                exit_code: code.unwrap_or(-1),
                raw_bytes: p.raw_bytes,
                out_bytes: p.text.len(),
                filter: p.filter.as_deref(),
                dur_ms: took.as_millis() as u64,
            },
        );
        if let (Some(_), Some(code)) = (&main, code) {
            let _ = ao_memory::record_command_outcome(db, &cwd, command, code);
        }
    }
    p.text
}

fn exit_code(status: &std::process::ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    status.code().unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_output_is_bounded_and_keeps_both_ends() {
        let mut c = Captured::default();
        c.push(b"START");
        let chunk = vec![b'x'; 1 << 20];
        for _ in 0..200 {
            c.push(&chunk);
        }
        c.push(b"END");
        assert_eq!(c.len(), (200 << 20) + 8);
        let out = c.take();
        assert!(out.len() < 3 * KEEP + 100);
        assert!(out.starts_with(b"START") && out.ends_with(b"END"));
    }
}
