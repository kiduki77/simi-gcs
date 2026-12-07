use serde_json::{Value, json};
use simi_wire::sortie::{
    ListingError, MAX_LISTING_BYTES, SortieListing, SortieState, parse_listing,
};

const SHA: &str = "c1f1a2fcbfcd352f0990b3a9b4d9815b9c234fe322232d0093bb90dcd9debf35";

/// One sortie as the agent's `as_record` writes it, schema 2.
fn record(id: &str) -> Value {
    json!({
        "sortie_id": id,
        "sysid": 7,
        "state": "complete",
        "close_reason": "disarmed",
        "autopilot": {"declared": "ardupilot", "observed": "ardupilot", "agrees": true},
        "armed_at": {"t_ns": 1_759_300_000_000_000_000_u64, "domain": "gps_utc", "method": "fc_telemetry", "sigma_ns": null},
        "disarmed_at": {"t_ns": 1_759_300_600_000_000_000_u64, "domain": "gps_utc", "method": "fc_telemetry", "sigma_ns": 1_000_000},
        "captures": 1,
        "files": [
            {"role": "channel", "path": "channels/vehicle.position.jsonl", "sha256": SHA, "bytes": 44,
             "url": format!("/api/v1/sorties/{id}/files/channels/vehicle.position.jsonl"), "log_format": null},
            {"role": "fc_log", "path": "fc/00000042.BIN", "sha256": SHA, "bytes": 1_048_576,
             "url": format!("/api/v1/sorties/{id}/files/fc/00000042.BIN"), "log_format": "ardupilot_dataflash"},
        ],
        "total_bytes": 1_048_620,
        "notes": [],
        "last_seen": null,
        "schema_version": 2,
        "generation": 3,
        "vehicle": {"device_id": "dx-CC6WTAB6RGSPD48J", "sysid": 7},
        "fc_boot_epoch": 1_759_299_000_000_000_000_u64,
        "arm_sequence": 2,
        "companion_boot_id": "1f0e9c1a-0000-4000-8000-000000000000",
        "time": {"armed_at": {"t_ns": 1, "domain": "fc_boot", "method": "fc_telemetry", "sigma_ns": null}},
    })
}

fn listing(sorties: &[Value]) -> Vec<u8> {
    serde_json::to_vec(&json!({"schema_version": 2, "sorties": sorties})).expect("serializes")
}

fn parse(document: &Value) -> Result<SortieListing, ListingError> {
    parse_listing(&serde_json::to_vec(document).expect("serializes"))
}

#[test]
fn sortie_listing_reads_the_agent_record() {
    let uuid = "0192f5a4-1111-7abc-8def-0123456789ab";
    let read =
        parse_listing(&listing(&[record(uuid), record("7-20261001T120000Z")])).expect("valid");
    assert_eq!(read.schema_version, 2);
    let offer = &read.sorties[0];
    assert_eq!(offer.sortie_id.as_str(), uuid);
    assert_eq!(offer.state, SortieState::Complete);
    assert_eq!(offer.generation.get(), 3);
    assert_eq!(offer.sysid, Some(7));
    assert_eq!(
        offer.disarmed_at.as_ref().and_then(|stamp| stamp.sigma_ns),
        Some(1_000_000)
    );
    assert_eq!(offer.files.len(), 2);
    assert_eq!(
        offer.files[1].log_format.as_deref(),
        Some("ardupilot_dataflash")
    );
    assert_eq!(offer.files[1].sha256.to_string(), SHA);
    assert_eq!(
        offer.companion_boot_id.as_deref(),
        Some("1f0e9c1a-0000-4000-8000-000000000000")
    );
    assert_eq!(
        offer.files_digest().to_string(),
        "0d150010eff3e713a6de9a648e91c7162c2865cbe3e4f16e852b18b9cf538b8d"
    );
}

#[test]
fn sortie_listing_reads_version_one_defaults() {
    let mut old = record("7-20261001T120000Z");
    let fields = old.as_object_mut().expect("record");
    for key in ["state", "generation", "schema_version", "vehicle", "time"] {
        fields.remove(key);
    }
    fields.insert("armed_at".to_owned(), json!("not a stamp"));
    fields.insert("sysid".to_owned(), json!(true));
    fields["files"]
        .as_array_mut()
        .expect("files")
        .push(json!("not an entry"));
    let read = parse(&json!({"sorties": [old]})).expect("version 1");
    assert_eq!(read.schema_version, 1);
    let offer = &read.sorties[0];
    assert_eq!(offer.state, SortieState::Complete);
    assert_eq!(offer.generation.get(), 1);
    assert_eq!(offer.schema_version, 1);
    assert_eq!((offer.armed_at.as_ref(), offer.sysid), (None, None));
    assert_eq!(offer.files.len(), 2, "a non-object file entry is skipped");
}

#[test]
fn sortie_listing_refuses_what_the_ground_cannot_trust() {
    let id = "7-20261001T120000Z";
    type Mutation = fn(&mut Value);
    let mutations: [(&str, Mutation); 11] = [
        ("generation zero", |r| r["generation"] = json!(0)),
        ("generation bool", |r| r["generation"] = json!(true)),
        ("state", |r| r["state"] = json!("open")),
        ("id shape", |r| r["sortie_id"] = json!("../etc")),
        ("id upper uuid", |r| {
            r["sortie_id"] = json!("0192F5A4-1111-7ABC-8DEF-0123456789AB");
        }),
        ("files", |r| r["files"] = json!({})),
        ("path escapes", |r| r["files"][0]["path"] = json!("../../x")),
        ("path absolute", |r| {
            r["files"][0]["path"] = json!("/etc/passwd");
        }),
        ("sha256", |r| r["files"][0]["sha256"] = json!("abc")),
        ("bytes", |r| r["files"][0]["bytes"] = json!(-1)),
        ("url", |r| {
            r["files"][0].as_object_mut().expect("file").remove("url");
        }),
    ];
    for (why, mutate) in mutations {
        let mut sortie = record(id);
        mutate(&mut sortie);
        let error = parse_listing(&listing(&[sortie])).expect_err(why);
        assert!(
            matches!(error, ListingError::Invalid(_)),
            "{why}: {error:?}"
        );
    }
    assert!(matches!(
        parse(&json!({"schema_version": 3, "sorties": []})),
        Err(ListingError::SchemaUnsupported(Some(3)))
    ));
    assert!(matches!(
        parse(&json!({"schema_version": "2", "sorties": []})),
        Err(ListingError::SchemaUnsupported(None))
    ));
    assert!(matches!(
        parse(&json!({"schema_version": 2})),
        Err(ListingError::Invalid("sorties"))
    ));
    assert!(matches!(parse(&json!([])), Err(ListingError::NotAnObject)));
    assert!(matches!(
        parse_listing(b"{"),
        Err(ListingError::Malformed(_))
    ));
}

#[test]
fn sortie_listing_cap_16mib() {
    let body = listing(&[record("7-20261001T120000Z")]);
    let mut at_cap = body.clone();
    at_cap.resize(MAX_LISTING_BYTES, b' ');
    assert_eq!(MAX_LISTING_BYTES, 16 * 1024 * 1024);
    assert_eq!(parse_listing(&at_cap).expect("at the cap").sorties.len(), 1);

    let mut over = body;
    over.resize(MAX_LISTING_BYTES + 1, b' ');
    assert!(matches!(
        parse_listing(&over),
        Err(ListingError::TooLarge { len }) if len == MAX_LISTING_BYTES + 1
    ));
}
