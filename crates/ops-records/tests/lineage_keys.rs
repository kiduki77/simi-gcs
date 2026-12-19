//! A stored lineage key that is not its node's one spelling, or names no node, makes the trace
//! unreadable rather than skipping the row.

mod support;

use axum::http::StatusCode;
use simi_store::lineage::{self, NodeKey};
use simi_store::{Durability, StoreError};
use support::*;

const K: &str = "0123456789abcdef0123456789abcdef";

#[tokio::test]
async fn stored_keys_outside_the_one_spelling_are_unreadable() {
    let parents = [
        format!("sortie:DX-0123456789abcdef.{S1}"),
        format!("plan:{K}.1"),
        format!("mission_revision:{K}.01"),
    ];
    for parent in parents {
        let gcs = gcs_with(Options {
            filler: false,
            ..Options::default()
        })
        .await;
        let child = format!("mission_revision:{K}.1");
        let linked = parent.clone();
        gcs.store
            .write(Durability::Normal, move |tx| {
                let child = NodeKey::parse(&child).unwrap();
                let parent = NodeKey::parse(&linked).unwrap();
                lineage::link(tx, &child, &parent, "reinspects", 10)
            })
            .await
            .unwrap_or_else(|error: StoreError| panic!("{parent}: {error}"));

        let (status, body) = gcs
            .call("GET", &format!("/lineage/mission_revision/{K}.1"), None)
            .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{parent}: {body}");
        assert_eq!(body["code"], "records_unavailable", "{parent}");
    }
}
