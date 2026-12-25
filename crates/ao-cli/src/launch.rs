use anyhow::{bail, Context, Result};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

fn local(bind: &str) -> String {
    bind.replace("0.0.0.0", "127.0.0.1")
        .replace("[::]", "127.0.0.1")
}

/// Version of the ao proxy answering at `addr`; `None` if nothing does, or if it
/// is some other server (which must not be sent the user's credentials).
fn probe(addr: &str) -> Option<String> {
    let sock = addr.to_socket_addrs().ok()?.next()?;
    let mut s = TcpStream::connect_timeout(&sock, Duration::from_millis(800)).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(800)));
    s.write_all(b"GET /healthz HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .ok()?;
    let mut buf = String::new();
    let _ = s.read_to_string(&mut buf);
    parse_probe(&buf)
}

fn parse_probe(response: &str) -> Option<String> {
    let mut lines = response.lines();
    if lines.next()?.split(' ').nth(1) != Some("200") {
        return None;
    }
    lines
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case(ao_proxy::server::VERSION_HEADER))
        .map(|(_, v)| v.trim().to_string())
}

fn healthy(addr: &str) -> bool {
    probe(addr).is_some()
}

/// Start `proxy.log` afresh once it is large, keeping one old copy.
fn rotate_log(path: &std::path::Path) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > 10 << 20) {
        let _ = std::fs::rename(path, path.with_extension("log.1"));
    }
}

pub fn health(addr: Option<String>) -> i32 {
    let addr = addr.unwrap_or_else(|| {
        let cfg = ao_core::Config::load_default().unwrap_or_default();
        local(&cfg.server.bind)
    });
    if healthy(&addr) {
        0
    } else {
        1
    }
}

/// Base URL of the running proxy, starting it if needed.
fn ensure_proxy(cfg: &ao_core::Config) -> Result<String> {
    let addr = local(&cfg.server.bind);
    let ours = env!("CARGO_PKG_VERSION");
    if let Some(v) = probe(&addr).filter(|v| v != ours) {
        eprintln!("ao: the running proxy is v{v} but this is v{ours}; restart it to update");
    }
    if !healthy(&addr) {
        let exe = std::env::current_exe()?;
        let dir = ao_core::paths::data_dir();
        ao_core::paths::ensure_private_dir(&dir)?;
        rotate_log(&dir.join("proxy.log"));
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("proxy.log"))?;
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("proxy")
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        let mut child = cmd.spawn().context("starting proxy")?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while !healthy(&addr) {
            if Instant::now() > deadline || child.try_wait()?.is_some() {
                bail!(
                    "proxy did not start (is another program using {addr}?); see {}",
                    dir.join("proxy.log").display()
                );
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        eprintln!("ao: started proxy on http://{addr}");
    }
    Ok(format!("http://{addr}"))
}

/// Run any agent with the usual base-URL variables pointing at the proxy.
pub fn with(command: Vec<String>) -> Result<i32> {
    use ao_proxy::server::{GEMINI_PREFIX, OPENAI_PREFIX};
    let cfg = ao_core::Config::load_default()?;
    let (program, args) = command.split_first().context("no command given")?;
    let base = ensure_proxy(&cfg)?;
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    for (var, prefix, key) in [
        ("ANTHROPIC_BASE_URL", "", "upstream"),
        ("OPENAI_BASE_URL", OPENAI_PREFIX, "openai_upstream"),
        ("GOOGLE_GEMINI_BASE_URL", GEMINI_PREFIX, "gemini_upstream"),
    ] {
        let url = format!("{base}{prefix}");
        if std::env::var(var).is_ok_and(|u| u.trim_end_matches('/') != url) {
            eprintln!("ao: replacing {var}; to forward somewhere else, set server.{key}");
        }
        cmd.env(var, url);
    }
    #[cfg(unix)]
    {
        let err = std::os::unix::process::CommandExt::exec(&mut cmd);
        bail!("could not exec `{program}`: {err}");
    }
    #[cfg(not(unix))]
    {
        Ok(cmd.status()?.code().unwrap_or(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_ao_proxy_counts_as_healthy() {
        let ok = "HTTP/1.0 200 OK\r\nX-AO-Version: 1.2.3\r\n\r\nok";
        assert_eq!(parse_probe(ok).as_deref(), Some("1.2.3"));
        assert!(parse_probe("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok").is_none());
        assert!(parse_probe("HTTP/1.1 200 OK\r\n\r\nx-ao-version: 1").is_none());
        assert!(parse_probe("HTTP/1.1 500 X\r\nx-ao-version: 1\r\n\r\n").is_none());
        assert!(parse_probe("").is_none());
    }
}
