//! The connection check a paired Studio runs before it attaches a slot.
//!
//! Slot n uses three ports on the sim PC: MAVLink UDP 47100+4n (the Studio
//! sends HEARTBEATs to the GCS on it), the companion 47101+4n, and RTSP
//! video 47102+4n. The GCS listens for the HEARTBEATs on its own 47100+4n
//! and, at the same time, dials the other two on the sim PC. The answer is
//! what each side saw, plus hints at why a path is blocked. It takes two
//! to three seconds.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpStream, UdpSocket};
use utoipa::ToSchema;

pub const SLOTS: u8 = 16;
const FIRST_PORT: u16 = 47100;
/// How long the GCS listens for HEARTBEATs.
pub const LISTEN: Duration = Duration::from_secs(2);
/// Windows retries a refused connect for about two seconds before it
/// reports the refusal.
const DIAL_TIMEOUT: Duration = Duration::from_secs(3);
/// Companion connects timed for the latency baseline.
const RTT_SAMPLES: usize = 5;
/// A padded request body shorter than this says nothing about throughput.
pub const MIN_THROUGHPUT_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SlotPorts {
    pub mavlink: u16,
    pub companion: u16,
    pub video: u16,
}

impl SlotPorts {
    /// `None` past the 16 slots.
    pub fn of(slot: u8) -> Option<SlotPorts> {
        (slot < SLOTS).then(|| {
            let base = FIRST_PORT + 4 * u16::from(slot);
            SlotPorts {
                mavlink: base,
                companion: base + 1,
                video: base + 2,
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Probe {
    /// The path works.
    Ok,
    /// Nothing came back in time.
    NoResponse,
    /// The sim PC answered that nothing listens on the port.
    Refused,
    /// Something answered on the port, but not the expected protocol.
    WrongProtocol,
    /// The GCS could not listen on the port; a live link holds it.
    PortInUse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Hint {
    /// Neither direction gets through between two PCs on the same network.
    ClientIsolation,
    /// The GCS PC's Windows network is Public, which blocks inbound traffic.
    WindowsPublicProfile,
    /// The GCS reaches the sim PC but HEARTBEATs do not reach the GCS.
    FirewallRuleMissing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum NetworkProfile {
    Public,
    Private,
    Domain,
    /// Not Windows, or the profile could not be read.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Baseline {
    /// HEARTBEATs from the sim PC in the listening window.
    pub heartbeats: u32,
    /// Share of HEARTBEATs missing by their MAVLink sequence numbers, with
    /// two or more received.
    pub loss_ratio: Option<f64>,
    /// TCP connect time to the companion port, when it answers.
    pub rtt_ms_p50: Option<f64>,
    pub rtt_ms_p95: Option<f64>,
    /// Upload rate of the request body, when it is padded to 64 KiB or more.
    pub throughput_bps: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct CheckReport {
    pub slot: u8,
    pub ports: SlotPorts,
    /// Whether the GCS got HEARTBEATs on its MAVLink port.
    pub heartbeat: Probe,
    pub companion: Probe,
    pub video: Probe,
    pub network_profile: NetworkProfile,
    pub hints: Vec<Hint>,
    pub baseline: Baseline,
}

/// Runs the check against the sim PC at `peer`.
pub async fn run(
    slot: u8,
    ports: SlotPorts,
    peer: IpAddr,
    throughput_bps: Option<u64>,
) -> CheckReport {
    let ((heartbeat, heartbeats, loss_ratio), (companion, rtts), video, network_profile) = tokio::join!(
        listen_for_heartbeats(ports.mavlink, peer),
        dial_companion(SocketAddr::new(peer, ports.companion)),
        rtsp_options(SocketAddr::new(peer, ports.video)),
        network_profile(),
    );
    CheckReport {
        slot,
        ports,
        heartbeat,
        companion,
        video,
        network_profile,
        hints: hints(heartbeat, companion, video, network_profile),
        baseline: Baseline {
            heartbeats,
            loss_ratio,
            rtt_ms_p50: percentile(&rtts, 50),
            rtt_ms_p95: percentile(&rtts, 95),
            throughput_bps,
        },
    }
}

/// The hint rules. A Public profile is named whatever else happened. A
/// missing HEARTBEAT is a firewall when the GCS still reached the sim PC
/// (an answer or a refusal both mean packets got there), and client
/// isolation when nothing at all came back.
pub fn hints(
    heartbeat: Probe,
    companion: Probe,
    video: Probe,
    profile: NetworkProfile,
) -> Vec<Hint> {
    let mut hints = Vec::new();
    if profile == NetworkProfile::Public {
        hints.push(Hint::WindowsPublicProfile);
    }
    if heartbeat == Probe::NoResponse {
        let reached = |probe: Probe| probe != Probe::NoResponse;
        if reached(companion) || reached(video) {
            hints.push(Hint::FirewallRuleMissing);
        } else {
            hints.push(Hint::ClientIsolation);
        }
    }
    hints
}

async fn listen_for_heartbeats(port: u16, peer: IpAddr) -> (Probe, u32, Option<f64>) {
    // A sim PC on this same PC reaches loopback; listening wider would
    // only open the port to the network.
    let host = if peer.to_canonical().is_loopback() {
        Ipv4Addr::LOCALHOST
    } else {
        Ipv4Addr::UNSPECIFIED
    };
    let bind = SocketAddr::new(IpAddr::V4(host), port);
    let socket = match UdpSocket::bind(bind).await {
        Ok(socket) => socket,
        Err(error) => {
            tracing::info!(port, %error, "check could not listen");
            return (Probe::PortInUse, 0, None);
        }
    };
    let deadline = tokio::time::Instant::now() + LISTEN;
    let mut sequences = Vec::new();
    let mut buffer = [0u8; 300];
    while let Ok(Ok((length, from))) =
        tokio::time::timeout_at(deadline, socket.recv_from(&mut buffer)).await
    {
        if same_host(from.ip(), peer)
            && let Some(sequence) = heartbeat_sequence(&buffer[..length])
        {
            sequences.push(sequence);
        }
    }
    let count = u32::try_from(sequences.len()).unwrap_or(u32::MAX);
    let probe = if sequences.is_empty() {
        Probe::NoResponse
    } else {
        Probe::Ok
    };
    (probe, count, loss_ratio(&sequences))
}

fn same_host(a: IpAddr, b: IpAddr) -> bool {
    a.to_canonical() == b.to_canonical()
}

/// The sequence number of a MAVLink v1 or v2 HEARTBEAT (message 0), or
/// `None` for anything else. The checksum is not checked: this measures a
/// path, it does not act on the message.
pub fn heartbeat_sequence(datagram: &[u8]) -> Option<u8> {
    match datagram {
        [0xFE, _, sequence, _, _, 0, ..] => Some(*sequence),
        [0xFD, _, _, _, sequence, _, _, 0, 0, 0, ..] => Some(*sequence),
        _ => None,
    }
}

/// Missing sequence numbers over the span received, wrapping at 256.
pub fn loss_ratio(sequences: &[u8]) -> Option<f64> {
    if sequences.len() < 2 {
        return None;
    }
    let mut expected = 1u64;
    for pair in sequences.windows(2) {
        expected += u64::from(pair[1].wrapping_sub(pair[0]).max(1));
    }
    let received = sequences.len() as f64;
    Some((1.0 - received / expected as f64).max(0.0))
}

async fn dial_companion(addr: SocketAddr) -> (Probe, Vec<f64>) {
    let mut rtts = Vec::new();
    let mut probe = Probe::NoResponse;
    for _ in 0..RTT_SAMPLES {
        let started = Instant::now();
        match tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(_)) => {
                rtts.push(started.elapsed().as_secs_f64() * 1000.0);
                probe = Probe::Ok;
            }
            Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused => {
                return (Probe::Refused, rtts);
            }
            Ok(Err(_)) | Err(_) => return (probe, rtts),
        }
    }
    (probe, rtts)
}

async fn rtsp_options(addr: SocketAddr) -> Probe {
    let exchange = async {
        let mut stream = TcpStream::connect(addr).await?;
        let request = format!("OPTIONS rtsp://{addr}/ RTSP/1.0\r\nCSeq: 1\r\n\r\n");
        stream.write_all(request.as_bytes()).await?;
        let mut head = [0u8; 9];
        stream.read_exact(&mut head).await?;
        Ok::<_, std::io::Error>(head)
    };
    match tokio::time::timeout(DIAL_TIMEOUT, exchange).await {
        Ok(Ok(head)) if &head == b"RTSP/1.0 " => Probe::Ok,
        Ok(Ok(_)) => Probe::WrongProtocol,
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::ConnectionRefused => Probe::Refused,
        Ok(Err(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof => Probe::WrongProtocol,
        Ok(Err(_)) | Err(_) => Probe::NoResponse,
    }
}

fn percentile(samples: &[f64], percent: usize) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = (percent * sorted.len()).div_ceil(100).max(1) - 1;
    Some(sorted[rank.min(sorted.len() - 1)])
}

#[cfg(windows)]
async fn network_profile() -> NetworkProfile {
    let output = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Get-NetConnectionProfile | ForEach-Object { $_.NetworkCategory.ToString() }",
            ])
            .kill_on_drop(true)
            .output(),
    )
    .await;
    match output {
        Ok(Ok(output)) if output.status.success() => {
            parse_profiles(&String::from_utf8_lossy(&output.stdout))
        }
        _ => NetworkProfile::Unknown,
    }
}

#[cfg(not(windows))]
async fn network_profile() -> NetworkProfile {
    NetworkProfile::Unknown
}

/// One `NetworkCategory` per connected network. Any Public one wins, since
/// it is the one that blocks.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_profiles(text: &str) -> NetworkProfile {
    let categories: Vec<&str> = text.lines().map(str::trim).collect();
    if categories.contains(&"Public") {
        NetworkProfile::Public
    } else if categories.contains(&"Private") {
        NetworkProfile::Private
    } else if categories.contains(&"DomainAuthenticated") {
        NetworkProfile::Domain
    } else {
        NetworkProfile::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_ports_follow_47100_plus_4n() {
        assert_eq!(
            SlotPorts::of(0),
            Some(SlotPorts {
                mavlink: 47100,
                companion: 47101,
                video: 47102
            })
        );
        assert_eq!(SlotPorts::of(15).map(|p| p.video), Some(47162));
        assert_eq!(SlotPorts::of(16), None);
    }

    #[test]
    fn heartbeats_are_told_from_other_messages() {
        assert_eq!(heartbeat_sequence(&[0xFE, 9, 7, 1, 1, 0, 0]), Some(7));
        assert_eq!(heartbeat_sequence(&[0xFE, 9, 7, 1, 1, 30, 0]), None);
        assert_eq!(
            heartbeat_sequence(&[0xFD, 9, 0, 0, 42, 1, 1, 0, 0, 0, 0]),
            Some(42)
        );
        assert_eq!(
            heartbeat_sequence(&[0xFD, 9, 0, 0, 42, 1, 1, 0, 1, 0, 0]),
            None
        );
        assert_eq!(heartbeat_sequence(b"hello"), None);
    }

    #[test]
    fn loss_counts_sequence_gaps_across_the_wrap() {
        assert_eq!(loss_ratio(&[5]), None);
        assert_eq!(loss_ratio(&[1, 2, 3, 4]), Some(0.0));
        let lost = loss_ratio(&[254, 255, 0, 3]).unwrap();
        assert!(
            (lost - 2.0 / 6.0).abs() < 1e-9,
            "1 and 2 lost of 254..=3: {lost}"
        );
    }

    #[test]
    fn hint_rules() {
        use NetworkProfile::{Private, Public};
        use Probe::{NoResponse, Ok, Refused};
        assert_eq!(hints(Ok, Ok, Ok, Private), []);
        assert_eq!(
            hints(NoResponse, Refused, NoResponse, Private),
            [Hint::FirewallRuleMissing]
        );
        assert_eq!(
            hints(NoResponse, NoResponse, NoResponse, Private),
            [Hint::ClientIsolation]
        );
        assert_eq!(
            hints(NoResponse, Ok, Ok, Public),
            [Hint::WindowsPublicProfile, Hint::FirewallRuleMissing]
        );
    }

    #[test]
    fn a_public_network_wins_over_private() {
        assert_eq!(
            parse_profiles("Private\r\nPublic\r\n"),
            NetworkProfile::Public
        );
        assert_eq!(
            parse_profiles("DomainAuthenticated\n"),
            NetworkProfile::Domain
        );
        assert_eq!(parse_profiles(""), NetworkProfile::Unknown);
    }
}
