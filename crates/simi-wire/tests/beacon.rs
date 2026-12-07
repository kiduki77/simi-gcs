use std::path::Path;

use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::Value;
use simi_wire::beacon::{BEACON_MAX_BYTES, BEACON_SCHEME, BeaconRejected, parse_beacon};
use simi_wire::signing::b64url_encode;

fn contract() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("vectors/contract-vectors.json");
    serde_json::from_slice(&std::fs::read(path).expect("contract-vectors.json")).expect("json")
}

fn text<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{pointer} is not a string"))
}

fn device_seed(contract: &Value) -> SigningKey {
    let hex = text(contract, "/seeds/device_ed25519");
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("hex"))
        .collect();
    SigningKey::from_bytes(&bytes.try_into().expect("32 bytes"))
}

#[test]
fn beacon_vectors() {
    let contract = contract();
    let beacon = &contract["beacon_identity"];
    assert_eq!(beacon["max_bytes"].as_u64(), Some(BEACON_MAX_BYTES as u64));
    assert_eq!(text(&contract, "/schemes/beacon_identity"), BEACON_SCHEME);

    let accepted = beacon["accepted"].as_array().expect("accepted");
    assert_eq!(accepted.len(), 1);
    for case in accepted {
        let why = text(case, "/why");
        let datagram = text(case, "/datagram");
        let parsed =
            parse_beacon(datagram.as_bytes()).unwrap_or_else(|error| panic!("{why}: {error}"));
        assert_eq!(
            parsed.device.device_id(),
            text(&contract, "/identities/device_id"),
            "{why}"
        );
        assert_eq!(
            parsed.device.public_key(),
            text(&contract, "/identities/device_public_key"),
            "{why}"
        );
        assert_eq!(
            u64::from(parsed.sysid.get()),
            case["sysid"].as_u64().expect("sysid"),
            "{why}"
        );
        assert_eq!(
            Some(parsed.timestamp_ms),
            case["timestamp_ms"].as_u64(),
            "{why}"
        );

        // The datagram is the signed message, a newline, and the device seed's signature over it.
        let message = text(case, "/message");
        let signature = b64url_encode(&device_seed(&contract).sign(message.as_bytes()).to_bytes());
        assert_eq!(datagram, format!("{message}\n{signature}"), "{why}");
    }

    let rejected = beacon["rejected"].as_array().expect("rejected");
    assert_eq!(rejected.len(), 8);
    for case in rejected {
        let why = text(case, "/why");
        assert!(
            parse_beacon(text(case, "/datagram").as_bytes()).is_err(),
            "{why} was accepted"
        );
    }
}

#[test]
fn a_beacon_is_judged_on_its_own_bytes() {
    let contract = contract();
    let datagram = text(&contract, "/beacon_identity/accepted/0/datagram");
    let signature_moved = datagram.replacen("1757500000000", "1757500000001", 1);
    assert_eq!(
        parse_beacon(signature_moved.as_bytes()),
        Err(BeaconRejected::BadSignature)
    );
    let renamed = text(&contract, "/beacon_identity/rejected/2/datagram");
    assert_eq!(
        parse_beacon(renamed.as_bytes()),
        Err(BeaconRejected::DeviceIdMismatch)
    );
    let oversized = format!("{datagram}{}", " ".repeat(BEACON_MAX_BYTES));
    assert_eq!(
        parse_beacon(oversized.as_bytes()),
        Err(BeaconRejected::Malformed)
    );
    assert_eq!(parse_beacon(b"\xff"), Err(BeaconRejected::Malformed));
}
