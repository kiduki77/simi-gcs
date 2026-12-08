//! Pairing against a fake agent: first contact, then the claim over TLS pinned to the key first
//! contact saw. The accepted acknowledgement is covered by the real agent in
//! `parity/e2e/scenarios/enroll_px4_companion.py`.

mod support;

use std::sync::Arc;

use fleet_agent::pairing::{CLAIM_PATH, ClaimRefusal, PairError};
use fleet_agent::{
    AgentError, FleetAgent, PairedAgents, PairedDevice, RegistryUnavailable, UNPAIR_PATH,
};
use ops_api::Sysid;
use serde_json::json;
use simi_http::BoxFuture;
use simi_identity::first_contact::IDENTITY_PATH;
use support::{Keys, Reply, closed_port, serve};
use tempfile::TempDir;

const DRONE: u8 = 1;
const OTHER: u8 = 2;
const CODE: &str = "ABCDE-FGHJK";

struct Nobody;

impl PairedAgents for Nobody {
    fn paired_device(&self, _: Sysid) -> BoxFuture<'_, Option<PairedDevice>> {
        Box::pin(async { None })
    }

    fn acknowledge_key_change(
        &self,
        _: Sysid,
        _: String,
    ) -> BoxFuture<'_, Result<bool, RegistryUnavailable>> {
        Box::pin(async { Ok(false) })
    }
}

fn gcs() -> (FleetAgent, TempDir) {
    let dir = TempDir::new().unwrap();
    let agent = FleetAgent::open(&dir.path().join("gcs-identity.key"), Arc::new(Nobody)).unwrap();
    (agent, dir)
}

#[tokio::test]
async fn pairing_refusals_say_what_to_do_next() {
    let (gcs, _dir) = gcs();
    let (keys, other) = (Keys::new(DRONE), Keys::new(OTHER));
    let device_id = keys.device().device_id().to_owned();

    assert_eq!(
        gcs.pair(closed_port().await, &device_id, CODE).await,
        Err(PairError::Unreachable)
    );

    let document = keys.identity_document();
    let open = serve(keys.tls(), move |_| Reply::json(200, &document)).await;
    assert_eq!(
        gcs.pair(open.address, &device_id, "not a code").await,
        Err(PairError::InvalidCode)
    );
    assert!(
        open.received().is_empty(),
        "a malformed code reaches no drone"
    );
    assert_eq!(
        gcs.pair(open.address, other.device().device_id(), CODE)
            .await,
        Err(PairError::OtherDevice {
            found: device_id.clone()
        }),
        "the device at the address is not the one the admin picked"
    );

    let mut closed = keys.identity_document();
    closed["pairing_open"] = json!(false);
    closed["pairing_salt"] = json!(null);
    let not_open = serve(keys.tls(), move |_| Reply::json(200, &closed)).await;
    assert_eq!(
        gcs.pair(not_open.address, &device_id, CODE).await,
        Err(PairError::NotOpen)
    );
}

/// A drone that answers first contact, then the claim with `claim`, signed by `signer`.
async fn drone(
    keys: &Keys,
    signer: &Keys,
    claim: serde_json::Value,
    status: u16,
) -> support::FakeAgent {
    let document = keys.identity_document();
    let (key, device_id) = (signer.signing.clone(), keys.device().device_id().to_owned());
    serve(keys.tls(), move |request| match request.target.as_str() {
        IDENTITY_PATH => Reply::json(200, &document),
        CLAIM_PATH => Reply::json(status, &claim).signed(&key, &device_id, request),
        _ => Reply::json(404, &json!({})),
    })
    .await
}

#[tokio::test]
async fn a_claim_answer_must_prove_the_device() {
    let (gcs, _dir) = gcs();
    let (keys, other) = (Keys::new(DRONE), Keys::new(OTHER));
    let device_id = keys.device().device_id().to_owned();

    let wrong = drone(
        &keys,
        &keys,
        json!({ "detail": { "code": "bad_proof", "attempts_left": 4 } }),
        401,
    )
    .await;
    assert_eq!(
        gcs.pair(wrong.address, &device_id, CODE).await,
        Err(PairError::Refused(ClaimRefusal::WrongCode {
            attempts_left: Some(4)
        }))
    );
    let claim = wrong
        .received()
        .into_iter()
        .find(|request| request.target == CLAIM_PATH)
        .expect("the claim was sent");
    let body: serde_json::Value = serde_json::from_slice(&claim.body).unwrap();
    assert_eq!(body["device_id"], device_id.as_str());
    assert!(
        !String::from_utf8_lossy(&claim.body).contains("ABCDEFGHJK"),
        "the code itself never leaves the GCS"
    );

    let forged_ack = json!({
        "schema_version": 1,
        "device_id": device_id,
        "device_public_key": keys.device().public_key(),
        "sysid": 1,
        "ack_mac": "00".repeat(32),
        "signature": "A".repeat(86),
        "encryption_key": "A".repeat(43),
        "encryption_key_epoch": 1,
        "encryption_key_signature": "A".repeat(86),
    });
    let forger = drone(&keys, &keys, forged_ack.clone(), 200).await;
    assert_eq!(
        gcs.pair(forger.address, &device_id, CODE).await,
        Err(PairError::IdentityMismatch),
        "an acknowledgement that does not prove the code is not a typo"
    );

    let relay = drone(&keys, &other, forged_ack, 200).await;
    assert_eq!(
        gcs.pair(relay.address, &device_id, CODE).await,
        Err(PairError::IdentityMismatch),
        "an answer the paired key did not sign"
    );

    let too_old = drone(
        &keys,
        &keys,
        json!({
            "schema_version": 1,
            "device_id": device_id,
            "device_public_key": keys.device().public_key(),
            "ack_mac": "00".repeat(32),
            "signature": "A".repeat(86),
        }),
        200,
    )
    .await;
    assert_eq!(
        gcs.pair(too_old.address, &device_id, CODE).await,
        Err(PairError::AgentTooOld)
    );
}

#[tokio::test]
async fn unpair_counts_only_a_signed_confirmation() {
    let (gcs, _dir) = gcs();
    let (keys, other) = (Keys::new(DRONE), Keys::new(OTHER));
    let device_id = keys.device().device_id().to_owned();
    let answer = |signer: &Keys, status: u16, body: serde_json::Value| {
        let (key, device_id) = (signer.signing.clone(), device_id.clone());
        serve(keys.tls(), move |request| {
            Reply::json(status, &body).signed(&key, &device_id, request)
        })
    };

    let confirmed = json!({ "schema_version": 1, "unpaired": true, "was_paired": true });
    let drone = answer(&keys, 200, confirmed.clone()).await;
    assert!(gcs.unpair(drone.paired(&keys)).await.unwrap());
    let received = drone.received();
    assert_eq!(received.len(), 1);
    assert_eq!(
        (received[0].method.as_str(), received[0].target.as_str()),
        ("DELETE", UNPAIR_PATH)
    );
    assert!(
        received[0].header("x-dxsky-signature").is_some(),
        "the request is signed"
    );

    let again = answer(
        &keys,
        200,
        json!({ "schema_version": 1, "unpaired": true, "was_paired": false }),
    )
    .await;
    assert!(
        !gcs.unpair(again.paired(&keys)).await.unwrap(),
        "an agent that already forgot answers the same"
    );

    let forged = answer(&other, 200, confirmed).await;
    assert!(matches!(
        gcs.unpair(forged.paired(&keys)).await,
        Err(AgentError::ResponseSignatureInvalid(_))
    ));
    let refused = answer(&keys, 401, json!({ "detail": { "code": "unknown_gcs" } })).await;
    assert!(matches!(
        gcs.unpair(refused.paired(&keys)).await,
        Err(AgentError::Protocol(_))
    ));
    let gone = fleet_agent::PairedAgent {
        address: closed_port().await,
        device: keys.device(),
    };
    assert!(matches!(
        gcs.unpair(gone).await,
        Err(AgentError::Unreachable(_))
    ));
}
