//! The OS socket table: which TCP ports listen and which UDP ports are bound, and whether this
//! process holds each. Windows reads `netstat -ano`; Linux reads `/proc/net` and matches socket
//! inodes against `/proc/self/fd`.

use std::io;

use serde::Serialize;
use utoipa::ToSchema;

#[cfg(windows)]
use super::run_tool;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Tcp,
    Udp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    Us,
    /// `pid` is `None` where the OS does not say cheaply (Linux).
    Other {
        pid: Option<u32>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Socket {
    pub protocol: Protocol,
    pub port: u16,
    pub owner: Owner,
}

#[cfg(windows)]
pub async fn listening() -> io::Result<Vec<Socket>> {
    let text = run_tool("netstat", &["-ano"]).await?;
    Ok(parse_netstat(&text, std::process::id()))
}

#[cfg(target_os = "linux")]
pub async fn listening() -> io::Result<Vec<Socket>> {
    tokio::task::spawn_blocking(|| {
        let ours = our_socket_inodes()?;
        let mut sockets = Vec::new();
        for (file, protocol) in [
            ("/proc/net/tcp", Protocol::Tcp),
            ("/proc/net/tcp6", Protocol::Tcp),
            ("/proc/net/udp", Protocol::Udp),
            ("/proc/net/udp6", Protocol::Udp),
        ] {
            match std::fs::read_to_string(file) {
                Ok(text) => sockets.extend(parse_proc_net(&text, protocol, &ours)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(sockets)
    })
    .await
    .map_err(io::Error::other)?
}

#[cfg(not(any(windows, target_os = "linux")))]
pub async fn listening() -> io::Result<Vec<Socket>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "no socket table reader for this OS",
    ))
}

/// The image name of `pid`, where the OS says it.
#[cfg(windows)]
pub async fn process_name(pid: Option<u32>) -> Option<String> {
    let filter = format!("PID eq {}", pid?);
    let text = run_tool("tasklist", &["/FO", "CSV", "/NH", "/FI", &filter])
        .await
        .ok()?;
    let line = text.lines().find(|line| line.starts_with('"'))?;
    line.split("\",\"")
        .next()
        .map(|name| name.trim_matches('"').to_owned())
}

#[cfg(not(windows))]
pub async fn process_name(_: Option<u32>) -> Option<String> {
    None
}

/// Rows start with `TCP` or `UDP` in every language; the header does not. A TCP row listens
/// when its foreign address has port 0, so the localized state column is never read.
#[cfg_attr(not(windows), allow(dead_code))]
fn parse_netstat(text: &str, our_pid: u32) -> Vec<Socket> {
    let mut sockets = Vec::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        // The state may be several words; the PID is always last.
        let (protocol, local, pid) = match fields.as_slice() {
            ["TCP", local, foreign, .., pid] if foreign.ends_with(":0") => {
                (Protocol::Tcp, *local, *pid)
            }
            ["UDP", local, _foreign, pid] => (Protocol::Udp, *local, *pid),
            _ => continue,
        };
        let Some(port) = local.rsplit(':').next().and_then(|port| port.parse().ok()) else {
            continue;
        };
        let pid = pid.parse::<u32>().ok();
        let owner = if pid == Some(our_pid) {
            Owner::Us
        } else {
            Owner::Other { pid }
        };
        sockets.push(Socket {
            protocol,
            port,
            owner,
        });
    }
    sockets
}

#[cfg(target_os = "linux")]
fn our_socket_inodes() -> io::Result<std::collections::HashSet<u64>> {
    let mut inodes = std::collections::HashSet::new();
    for entry in std::fs::read_dir("/proc/self/fd")? {
        let Ok(target) = std::fs::read_link(entry?.path()) else {
            continue;
        };
        let target = target.to_string_lossy();
        if let Some(inode) = target
            .strip_prefix("socket:[")
            .and_then(|rest| rest.strip_suffix(']'))
            .and_then(|inode| inode.parse().ok())
        {
            inodes.insert(inode);
        }
    }
    Ok(inodes)
}

/// `sl local_address rem_address st tx:rx tr:when retrnsmt uid timeout inode`. A TCP row
/// listens in state `0A`; every UDP row is bound.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_proc_net(
    text: &str,
    protocol: Protocol,
    ours: &std::collections::HashSet<u64>,
) -> Vec<Socket> {
    let mut sockets = Vec::new();
    for line in text.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (Some(local), Some(state), Some(inode)) = (fields.get(1), fields.get(3), fields.get(9))
        else {
            continue;
        };
        if protocol == Protocol::Tcp && *state != "0A" {
            continue;
        }
        let Some(port) = local
            .rsplit(':')
            .next()
            .and_then(|port| u16::from_str_radix(port, 16).ok())
        else {
            continue;
        };
        let owner = match inode.parse::<u64>() {
            Ok(inode) if ours.contains(&inode) => Owner::Us,
            _ => Owner::Other { pid: None },
        };
        sockets.push(Socket {
            protocol,
            port,
            owner,
        });
    }
    sockets
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn netstat_rows_in_any_language() {
        let text = "\n활성 연결\n\n  프로토콜  로컬 주소  외부 주소  상태  PID\n\
            \x20 TCP    0.0.0.0:135            0.0.0.0:0              LISTENING       1200\n\
            \x20 TCP    127.0.0.1:8000         0.0.0.0:0              수신 대기        42\n\
            \x20 TCP    127.0.0.1:51000        127.0.0.1:8000         ESTABLISHED     7\n\
            \x20 TCP    [::]:8443              [::]:0                 LISTENING       42\n\
            \x20 UDP    0.0.0.0:14549          *:*                                    900\n\
            \x20 UDP    [fe80::1%12]:1900      *:*                                    3\n";
        let sockets = parse_netstat(text, 42);
        let rows: Vec<(Protocol, u16, Owner)> = sockets
            .into_iter()
            .map(|socket| (socket.protocol, socket.port, socket.owner))
            .collect();
        assert_eq!(
            rows,
            [
                (Protocol::Tcp, 135, Owner::Other { pid: Some(1200) }),
                (Protocol::Tcp, 8000, Owner::Us),
                (Protocol::Tcp, 8443, Owner::Us),
                (Protocol::Udp, 14549, Owner::Other { pid: Some(900) }),
                (Protocol::Udp, 1900, Owner::Other { pid: Some(3) }),
            ]
        );
    }

    #[test]
    fn proc_net_rows() {
        let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
            \x20  0: 0100007F:1F40 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 5555 1 0\n\
            \x20  1: 0100007F:C350 0100007F:1F40 01 00000000:00000000 00:00000000 00000000  1000        0 6666 1 0\n";
        let udp = "  sl  local_address rem_address   st\n\
            \x20  7: 00000000:38D5 00000000:0000 07 00000000:00000000 00:00000000 00000000  1000        0 7777 2 0\n";
        let ours = HashSet::from([5555]);
        assert_eq!(
            parse_proc_net(tcp, Protocol::Tcp, &ours),
            [Socket {
                protocol: Protocol::Tcp,
                port: 8000,
                owner: Owner::Us
            }]
        );
        assert_eq!(
            parse_proc_net(udp, Protocol::Udp, &ours),
            [Socket {
                protocol: Protocol::Udp,
                port: 14549,
                owner: Owner::Other { pid: None }
            }]
        );
    }
}
