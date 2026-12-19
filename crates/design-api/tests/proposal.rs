//! `ParamProposal` files: what `read_proposal` accepts and what it refuses (spec FLT-36).

use design_api::{
    DesignId, MAX_PROPOSAL_BYTES, MAX_PROPOSAL_ITEMS, ParamName, ProposalFirmware, read_proposal,
};
use serde_json::{Value, json};

const HASH: &str = "4f2c9a1e0b7d3c5a6e8f9b0c1d2e3f4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e";

fn item(name: &str, value: f64) -> Value {
    json!({
        "name": name,
        "value": value,
        "reason": "matches the design's hover throttle",
        "source": "simi-studio 0.1 tuning",
    })
}

fn proposal(items: &[Value]) -> Value {
    json!({
        "format": "simi-param-proposal",
        "version": 1,
        "design": { "id": "x500-survey", "revision": 3, "content_hash": HASH },
        "firmware": "ardupilot",
        "items": items,
    })
}

fn valid() -> Value {
    proposal(&[item("WPNAV_SPEED", 800.0), item("MOT_THST_HOVER", 0.35)])
}

fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

fn with(mut value: Value, pointer: &str, replacement: Value) -> Value {
    *value.pointer_mut(pointer).unwrap() = replacement;
    value
}

#[test]
fn invalid_proposals_are_refused() {
    let read = read_proposal(&bytes(&valid())).expect("a valid proposal reads");
    assert_eq!(read.design.id, DesignId::parse("x500-survey").unwrap());
    assert_eq!(read.design.revision, 3);
    assert_eq!(read.design.content_hash.to_string(), HASH);
    assert_eq!(read.firmware, ProposalFirmware::Ardupilot);
    assert_eq!(read.items.len(), 2);
    assert_eq!(read.items[0].name, ParamName::parse("WPNAV_SPEED").unwrap());
    assert_eq!(read.items[1].value, 0.35);
    let full = proposal(
        &(0..MAX_PROPOSAL_ITEMS)
            .map(|index| item(&format!("P{index}"), 1.0))
            .collect::<Vec<_>>(),
    );
    assert!(
        read_proposal(&bytes(&full)).is_ok(),
        "{MAX_PROPOSAL_ITEMS} items is the limit, not past it"
    );

    let mut unknown_top = valid();
    unknown_top["note"] = json!("extra");
    let mut unknown_item = valid();
    unknown_item["items"][0]["unit"] = json!("cm/s");
    let too_many = proposal(
        &(0..=MAX_PROPOSAL_ITEMS)
            .map(|index| item(&format!("P{index}"), 1.0))
            .collect::<Vec<_>>(),
    );
    let refused: Vec<(&str, Vec<u8>)> = vec![
        (
            "wrong format",
            bytes(&with(valid(), "/format", json!("simi-vehicle-design"))),
        ),
        ("wrong version", bytes(&with(valid(), "/version", json!(2)))),
        ("unknown field", bytes(&unknown_top)),
        ("unknown item field", bytes(&unknown_item)),
        (
            "unknown firmware",
            bytes(&with(valid(), "/firmware", json!("inav"))),
        ),
        (
            "duplicate name",
            bytes(&proposal(&[
                item("WPNAV_SPEED", 800.0),
                item("WPNAV_SPEED", 900.0),
            ])),
        ),
        (
            "non-finite value",
            br#"{"format":"simi-param-proposal","version":1,"design":{"id":"x500-survey","revision":3,"content_hash":"4f2c9a1e0b7d3c5a6e8f9b0c1d2e3f4a5b6c7d8e9f0a1b2c3d4e5f6a7b8c9d0e"},"firmware":"ardupilot","items":[{"name":"WPNAV_SPEED","value":1e400,"reason":"r","source":"s"}]}"#.to_vec(),
        ),
        ("no items", bytes(&proposal(&[]))),
        ("too many items", bytes(&too_many)),
        (
            "lowercase name",
            bytes(&proposal(&[item("wpnav_speed", 800.0)])),
        ),
        (
            "name over 16 characters",
            bytes(&proposal(&[item("WPNAV_SPEED_UP_DN", 800.0)])),
        ),
        (
            "empty reason",
            bytes(&with(valid(), "/items/0/reason", json!(""))),
        ),
        (
            "reason over 500 characters",
            bytes(&with(valid(), "/items/0/reason", json!("r".repeat(501)))),
        ),
        (
            "empty source",
            bytes(&with(valid(), "/items/0/source", json!(""))),
        ),
        (
            "source over 100 characters",
            bytes(&with(valid(), "/items/0/source", json!("s".repeat(101)))),
        ),
        (
            "bad design hash",
            bytes(&with(valid(), "/design/content_hash", json!("abc"))),
        ),
        ("not JSON", b"simi-param-proposal".to_vec()),
    ];
    for (what, input) in refused {
        assert!(read_proposal(&input).is_err(), "{what} must be refused");
    }

    let mut padded = bytes(&valid());
    padded.truncate(padded.len() - 1);
    padded.extend(std::iter::repeat_n(b' ', MAX_PROPOSAL_BYTES));
    padded.push(b'}');
    assert!(
        padded.len() > MAX_PROPOSAL_BYTES,
        "the padded file is over the byte limit"
    );
    assert!(
        read_proposal(&padded).is_err(),
        "a file over {MAX_PROPOSAL_BYTES} bytes is refused even when its JSON is valid"
    );
}
