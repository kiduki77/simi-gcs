//! Diagnoses a running `dx-sky_drone` agent the way the GCS routes do: the probe by address, then,
//! after pairing, signed diagnostics over TLS pinned to the drone's key, and the same diagnostics
//! pinned to another key. `parity/e2e/scenarios/agent_probe.py` runs it against the SITL `agent`
//! stack.
//!
//! ```text
//! cargo run -p fleet-agent --example agent_probe -- --agent 127.0.0.1:18765 --code <pairing code> --key <file>
//! ```
//!
//! Exits 0 only when every step held.

use std::error::Error;
use std::net::{SocketAddr, TcpListener, ToSocketAddrs as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use fleet_agent::diagnostics::{DeclarationsReading, HealthReading, ReadFailure, read_diagnostics};
use fleet_agent::probe::{ProbeError, probe};
use fleet_agent::{AgentClient, PairedAgent};
use serde::Deserialize;
use serde_json::json;
use simi_identity::GcsIdentity;
use simi_identity::first_contact::read_identity;
use simi_identity::pairing::{Claim, ClaimAck, PairingCode, PairingKey};
use simi_wire::signing::{DeviceKey, Nonce};

type Failure = Box<dyn Error>;

struct Args {
    agent: SocketAddr,
    code: PairingCode,
    key: PathBuf,
}

impl Args {
    fn parse() -> Result<Self, Failure> {
        let (mut agent, mut code, mut key) = (None, None, None);
        let mut words = std::env::args().skip(1);
        while let Some(flag) = words.next() {
            let value = words.next().ok_or(format!("{flag} needs a value"))?;
            match flag.as_str() {
                "--agent" => agent = Some(value),
                "--code" => code = Some(value),
                "--key" => key = Some(value),
                _ => return Err(format!("unknown flag {flag}").into()),
            }
        }
        let agent = agent.ok_or("--agent host:port is required")?;
        Ok(Self {
            agent: agent
                .to_socket_addrs()?
                .next()
                .ok_or(format!("{agent} does not resolve"))?,
            code: PairingCode::parse(&code.ok_or("--code is required")?)?,
            key: key.ok_or("--key is required")?.into(),
        })
    }
}

/// The fields of the `POST /api/v1/pairing/claim` answer that the acknowledgement covers.
#[derive(Deserialize)]
struct Ack {
    device_id: String,
    device_public_key: String,
    ack_mac: String,
    signature: String,
    encryption_key: String,
    encryption_key_epoch: u64,
    encryption_key_signature: String,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("agent probe failed: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Failure> {
    let args = Args::parse()?;
    let (gcs, _) = GcsIdentity::load_or_create(&args.key)?;
    let gcs = Arc::new(gcs);

    let found = probe(args.agent)
        .await
        .map_err(|error| format!("probe of the agent: {error:?}"))?;
    println!("probe: {}", serde_json::to_string(&found)?);

    let closed = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    match probe(closed).await {
        Err(ProbeError::Unreachable) => println!("probe of a closed port: unreachable"),
        other => return Err(format!("probe of a closed port answered {other:?}").into()),
    }

    let device = pair(&gcs, &args).await?;
    let client = AgentClient::new(
        Arc::clone(&gcs),
        PairedAgent {
            address: args.agent,
            device,
        },
    );
    let diagnostics = read_diagnostics(&client).await;
    println!("diagnostics: {}", serde_json::to_string(&diagnostics)?);
    if !matches!(diagnostics.health, HealthReading::Observed { .. })
        || !matches!(
            diagnostics.declarations,
            DeclarationsReading::Declared { .. }
        )
    {
        return Err("the paired agent's diagnostics were not both read".into());
    }

    // The GCS's own key is a valid Ed25519 key that is not the drone's.
    let wrong = AgentClient::new(
        Arc::clone(&gcs),
        PairedAgent {
            address: args.agent,
            device: DeviceKey::parse(gcs.public_key())?,
        },
    );
    let refused = read_diagnostics(&wrong).await;
    let pin = ReadFailure::TlsPinMismatch;
    if refused.health != (HealthReading::Unavailable { reason: pin })
        || refused.declarations != (DeclarationsReading::Unavailable { reason: pin })
    {
        return Err(format!(
            "diagnostics pinned to another key: {}",
            serde_json::to_string(&refused)?
        )
        .into());
    }
    println!("diagnostics pinned to another key: tls_pin_mismatch");

    let after = probe(args.agent)
        .await
        .map_err(|error| format!("probe after pairing: {error:?}"))?;
    println!("probe after pairing: {}", serde_json::to_string(&after)?);
    Ok(())
}

/// Pairs over TLS pinned to the key first contact saw. The claim is a public path, so the agent
/// takes it whatever the request signature, and signs its answer because one was sent.
async fn pair(gcs: &Arc<GcsIdentity>, args: &Args) -> Result<DeviceKey, Failure> {
    let agent = args.agent;
    let first = tokio::task::spawn_blocking(move || read_identity(agent)).await??;
    let salt = first
        .pairing_salt
        .ok_or("the agent has no open pairing offer")?;
    let key = PairingKey::derive(&args.code, &salt);
    let claim = Claim::new(gcs, &key, &first.device, Nonce::generate(), unix_now());
    let body = json!({
        "schema_version": 1,
        "device_id": claim.device_id,
        "gcs_id": claim.gcs_id,
        "gcs_public_key": claim.gcs_public_key,
        "nonce": claim.nonce.as_str(),
        "timestamp": claim.timestamp,
        "gcs_pop": claim.gcs_pop,
        "proof": claim.proof,
    });
    let pinned = AgentClient::new(
        Arc::clone(gcs),
        PairedAgent {
            address: agent,
            device: first.device.clone(),
        },
    );
    let answer = pinned
        .post_json("/api/v1/pairing/claim", serde_json::to_vec(&body)?)
        .await?;
    if answer.status() != 200 {
        return Err(format!(
            "the claim answered {}: {}",
            answer.status(),
            String::from_utf8_lossy(answer.bytes())
        )
        .into());
    }
    let ack: Ack = answer.json()?;
    let paired = claim.verify_ack(
        &key,
        &ClaimAck {
            device_id: &ack.device_id,
            device_public_key: &ack.device_public_key,
            ack_mac: &ack.ack_mac,
            signature: &ack.signature,
            encryption_key: &ack.encryption_key,
            encryption_key_epoch: ack.encryption_key_epoch,
            encryption_key_signature: &ack.encryption_key_signature,
        },
    )?;
    println!("paired: {}", paired.device.device_id());
    Ok(paired.device)
}

fn unix_now() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after 1970");
    i64::try_from(elapsed.as_secs()).expect("seconds fit in i64")
}
