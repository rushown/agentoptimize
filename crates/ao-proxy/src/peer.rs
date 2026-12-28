//! Which local user is on the other end of a loopback connection.
//!
//! The proxy has no password: agents could not all send one, since their
//! credential headers belong to the provider. On Linux the kernel's socket
//! table says who owns the client socket, so no configuration is needed.

use axum::{extract::connect_info::Connected, serve::IncomingStream};
use std::net::{IpAddr, SocketAddr};
use tokio::net::TcpListener;

#[derive(Clone, Copy, Debug)]
pub struct Peer {
    /// True only for a loopback client that is known not to be our user.
    pub other_user: bool,
}

impl Connected<IncomingStream<'_, TcpListener>> for Peer {
    fn connect_info(stream: IncomingStream<'_, TcpListener>) -> Self {
        let client = *stream.remote_addr();
        let other_user = stream
            .io()
            .local_addr()
            .is_ok_and(|server| is_other_user(client, server));
        Self { other_user }
    }
}

#[cfg(target_os = "linux")]
fn is_other_user(client: SocketAddr, server: SocketAddr) -> bool {
    use std::os::unix::fs::MetadataExt;
    if !client.ip().to_canonical().is_loopback() {
        return false; // another machine or container: not in our socket table
    }
    let Ok(us) = std::fs::metadata("/proc/self").map(|m| m.uid()) else {
        return false;
    };
    let tables: Vec<String> = ["/proc/net/tcp", "/proc/net/tcp6"]
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .collect();
    // With no socket table there is nothing to check against. With one, a
    // client that is not listed is refused.
    !tables.is_empty() && tables.iter().find_map(|t| owner(t, client, server)) != Some(us)
}

#[cfg(not(target_os = "linux"))]
fn is_other_user(_client: SocketAddr, _server: SocketAddr) -> bool {
    false
}

/// uid owning the socket whose local end is `client` and remote end `server`.
#[cfg(any(target_os = "linux", test))]
fn owner(table: &str, client: SocketAddr, server: SocketAddr) -> Option<u32> {
    let same = |field: &str, a: SocketAddr| {
        parse_addr(field).is_some_and(|(ip, port)| {
            port == a.port() && ip.to_canonical() == a.ip().to_canonical()
        })
    };
    table.lines().skip(1).find_map(|line| {
        let f: Vec<&str> = line.split_whitespace().collect();
        (same(f.get(1)?, client) && same(f.get(2)?, server))
            .then(|| f.get(7)?.parse().ok())
            .flatten()
    })
}

/// `0100007F:2253`: each 32-bit word of the address is in host byte order.
#[cfg(any(target_os = "linux", test))]
fn parse_addr(field: &str) -> Option<(IpAddr, u16)> {
    let (ip, port) = field.split_once(':')?;
    let mut bytes = Vec::with_capacity(16);
    for word in ip.as_bytes().chunks(8) {
        let word = u32::from_str_radix(std::str::from_utf8(word).ok()?, 16).ok()?;
        bytes.extend(word.to_ne_bytes());
    }
    let ip = match bytes.len() {
        4 => IpAddr::from(<[u8; 4]>::try_from(bytes).ok()?),
        16 => IpAddr::from(<[u8; 16]>::try_from(bytes).ok()?),
        _ => return None,
    };
    Some((ip, u16::from_str_radix(port, 16).ok()?))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn our_own_connections_are_recognised() {
        for bind in ["127.0.0.1:0", "[::1]:0"] {
            let Ok(l) = std::net::TcpListener::bind(bind) else {
                continue; // no IPv6 loopback here
            };
            let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
            let (server, client) = (c.peer_addr().unwrap(), c.local_addr().unwrap());
            assert!(!is_other_user(client, server));
            // A socket that is not in the table is not ours.
            assert!(is_other_user(SocketAddr::new(client.ip(), 1), server));
        }
    }

    #[test]
    #[cfg(target_endian = "little")]
    fn owner_is_read_from_the_client_side_entry() {
        let table = "header\n\
            0: 0100007F:2253 0100007F:D431 01 0:0 00:0 0 1000 0\n\
            1: 0100007F:D431 0100007F:2253 01 0:0 00:0 0 1001 0\n";
        let client = "127.0.0.1:54321".parse().unwrap();
        let server = "127.0.0.1:8787".parse().unwrap();
        assert_eq!(owner(table, client, server), Some(1001));
    }
}
