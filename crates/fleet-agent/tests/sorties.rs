mod support;

use std::sync::Arc;

use fleet_agent::sorties::{SortieListingError, list_sorties};
use fleet_agent::{AgentClient, AgentError};
use serde_json::json;
use simi_wire::sortie::{LISTING_PATH, MAX_LISTING_BYTES};
use support::{Keys, Reply, serve};

const DRONE: u8 = 1;
const GCS: u8 = 3;

/// A drone answering every request with `body` as is, signed by its own key.
async fn drone(keys: &Keys, status: u16, body: Vec<u8>) -> support::FakeAgent {
    let key = keys.signing.clone();
    let device_id = keys.device().device_id().to_owned();
    serve(keys.tls(), move |request| {
        let reply = Reply {
            status,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: body.clone(),
        };
        reply.signed(&key, &device_id, request)
    })
    .await
}

/// A listing of one sortie, padded with spaces to exactly `len` bytes.
fn listing_of_len(len: usize) -> Vec<u8> {
    let mut body = json!({
        "schema_version": 2,
        "sorties": [{
            "sortie_id": "3-20261208T101500Z",
            "generation": 1,
            "files": [],
        }],
    })
    .to_string()
    .into_bytes();
    body.resize(len, b' ');
    body
}

#[tokio::test]
async fn listing_cap_enforced() {
    let (keys, gcs) = (Keys::new(DRONE), Keys::new(GCS));

    let at_cap = drone(&keys, 200, listing_of_len(MAX_LISTING_BYTES)).await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), at_cap.paired(&keys));
    let listing = list_sorties(&client).await.unwrap();
    assert_eq!(
        listing.sorties.len(),
        1,
        "a signed listing of exactly 16 MiB reads, past the client's usual 4 MiB"
    );
    assert_eq!(at_cap.received()[0].target, LISTING_PATH);

    let over = drone(&keys, 200, listing_of_len(MAX_LISTING_BYTES + 1)).await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), over.paired(&keys));
    match list_sorties(&client).await {
        Err(SortieListingError::Agent(AgentError::ResponseTooLarge { limit })) => {
            assert_eq!(limit, MAX_LISTING_BYTES);
        }
        other => panic!("one byte over 16 MiB is refused as too large, got {other:?}"),
    }
}

#[tokio::test]
async fn an_unsigned_listing_is_forged_not_unreadable() {
    let (keys, other, gcs) = (Keys::new(DRONE), Keys::new(2), Keys::new(GCS));
    let key = other.signing.clone();
    let device_id = keys.device().device_id().to_owned();
    let agent = serve(keys.tls(), move |request| {
        Reply::json(200, &json!({"sorties": []})).signed(&key, &device_id, request)
    })
    .await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), agent.paired(&keys));
    assert!(matches!(
        list_sorties(&client).await,
        Err(SortieListingError::Agent(
            AgentError::ResponseSignatureInvalid(_)
        ))
    ));
}

#[tokio::test]
async fn a_signed_error_status_and_a_bad_schema_are_told_apart() {
    let (keys, gcs) = (Keys::new(DRONE), Keys::new(GCS));
    let failing = drone(&keys, 503, b"{}".to_vec()).await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), failing.paired(&keys));
    assert!(matches!(
        list_sorties(&client).await,
        Err(SortieListingError::Status(503))
    ));

    let future = drone(
        &keys,
        200,
        json!({"schema_version": 9, "sorties": []})
            .to_string()
            .into_bytes(),
    )
    .await;
    let client = AgentClient::new(Arc::clone(&gcs.identity), future.paired(&keys));
    assert!(matches!(
        list_sorties(&client).await,
        Err(SortieListingError::Listing(
            simi_wire::sortie::ListingError::SchemaUnsupported(Some(9))
        ))
    ));
}
