use std::num::NonZeroU64;
use std::path::Path;

use serde_json::{Value, json};
use simi_wire::sortie::{
    ListingError, MAX_FILE_BYTES, MAX_LISTING_BYTES, MAX_LISTING_FILES, MAX_LISTING_SORTIES,
    MAX_METADATA_BYTES, ReleaseAnswer, ReleaseAnswerError, ReleaseReason, SortieFilePath, SortieId,
    SortieListing, SortieState, YIELD_PATH, YieldAnswer, YieldAnswerInvalid, parse_listing,
    parse_release_answer, parse_yield_answer, read_listing, release_path,
};

const SHA: &str = "c1f1a2fcbfcd352f0990b3a9b4d9815b9c234fe322232d0093bb90dcd9debf35";
const ID: &str = "7-20261001T120000Z";

fn file_entry(id: &str, path: &str) -> Value {
    json!({"role": "photo", "path": path, "sha256": SHA, "bytes": 10,
           "url": format!("/api/v1/sorties/{id}/files/{path}"), "log_format": null})
}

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

fn with_files(id: &str, paths: &[&str]) -> Value {
    let mut sortie = record(id);
    sortie["files"] = paths.iter().map(|path| file_entry(id, path)).collect();
    sortie
}

fn listing(sorties: &[Value]) -> Vec<u8> {
    serde_json::to_vec(&json!({"schema_version": 2, "sorties": sorties})).expect("serializes")
}

fn parse(document: &Value) -> Result<SortieListing, ListingError> {
    parse_listing(&serde_json::to_vec(document).expect("serializes"))
}

/// The one sortie of a listing was refused, and why.
fn refusal(sortie: Value) -> ListingError {
    let mut read = parse_listing(&listing(&[sortie])).expect("the listing itself reads");
    assert!(read.sorties.is_empty(), "{:?}", read.sorties);
    assert_eq!(read.rejected.len(), 1);
    let rejected = read.rejected.remove(0);
    assert_eq!(rejected.index, 0);
    rejected.error
}

#[test]
fn sortie_listing_reads_the_agent_record() {
    let uuid = "0192f5a4-1111-7abc-8def-0123456789ab";
    let read = parse_listing(&listing(&[record(uuid), record(ID)])).expect("valid");
    assert_eq!(read.schema_version, 2);
    assert!(read.rejected.is_empty(), "{:?}", read.rejected);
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
        offer.vehicle.as_ref().and_then(|v| v.get("device_id")),
        Some(&json!("dx-CC6WTAB6RGSPD48J"))
    );
    assert_eq!(
        offer.files_digest().to_string(),
        "0d150010eff3e713a6de9a648e91c7162c2865cbe3e4f16e852b18b9cf538b8d"
    );
}

#[test]
fn sortie_listing_reads_version_one_defaults() {
    let mut old = record(ID);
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
    type Mutation = fn(&mut Value);
    let mutations: [(&str, Mutation); 23] = [
        ("generation zero", |r| r["generation"] = json!(0)),
        ("generation over i64", |r| {
            r["generation"] = json!(1_u64 << 63);
        }),
        ("generation bool", |r| r["generation"] = json!(true)),
        ("generation null", |r| r["generation"] = json!(null)),
        ("state", |r| r["state"] = json!("open")),
        ("id shape", |r| r["sortie_id"] = json!("../etc")),
        ("id upper uuid", |r| {
            r["sortie_id"] = json!("0192F5A4-1111-7ABC-8DEF-0123456789AB");
        }),
        ("id sysid differs", |r| r["sysid"] = json!(8)),
        ("not an object", |r| *r = json!([1])),
        ("files", |r| r["files"] = json!({})),
        ("path escapes", |r| r["files"][0]["path"] = json!("../../x")),
        ("path absolute", |r| {
            r["files"][0]["path"] = json!("/etc/passwd");
        }),
        ("sha256", |r| r["files"][0]["sha256"] = json!("abc")),
        ("bytes", |r| r["files"][0]["bytes"] = json!(-1)),
        ("bytes huge", |r| {
            r["files"][0]["bytes"] = json!(MAX_FILE_BYTES + 1);
        }),
        ("url missing", |r| {
            r["files"][0].as_object_mut().expect("file").remove("url");
        }),
        ("url foreign host", |r| {
            r["files"][0]["url"] = json!("http://evil.example/x");
        }),
        ("url traversal", |r| {
            r["files"][0]["url"] = json!("/api/v1/sorties/../../admin");
        }),
        ("url header injection", |r| {
            r["files"][0]["url"] = json!("/api/v1/sorties/x\r\nHost: evil");
        }),
        ("url of another sortie", |r| {
            r["files"][0]["url"] =
                json!("/api/v1/sorties/7-20261001T130000Z/files/channels/vehicle.position.jsonl");
        }),
        ("url of another file", |r| {
            r["files"][0]["url"] = json!(format!("/api/v1/sorties/{ID}/files/fc/00000042.BIN"));
        }),
        ("url quoted", |r| {
            r["files"][0]["url"] = json!(format!(
                "/api/v1/sorties/{ID}/files/channels%2Fvehicle.position.jsonl"
            ));
        }),
        ("vehicle oversize", |r| {
            r["vehicle"] = json!({"note": "x".repeat(MAX_METADATA_BYTES)});
        }),
    ];
    for (why, mutate) in mutations {
        let mut sortie = record(ID);
        mutate(&mut sortie);
        let error = refusal(sortie);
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
    assert!(matches!(
        parse(&json!({"schema_version": 2, "sorties": {}})),
        Err(ListingError::Invalid("sorties"))
    ));
    assert!(matches!(parse(&json!([])), Err(ListingError::NotAnObject)));
    assert!(matches!(
        parse_listing(b"{"),
        Err(ListingError::Malformed(_))
    ));
}

#[test]
fn one_bad_sortie_leaves_the_others_readable() {
    let other = "0192f5a4-1111-7abc-8def-0123456789ab";
    let mut bad = record("7-20261001T130000Z");
    bad["files"][0]["path"] = json!("channels/nul.jsonl");
    let read = parse_listing(&listing(&[record(ID), bad, json!(42), record(other)]))
        .expect("the listing reads");
    let ids: Vec<&str> = read.sorties.iter().map(|s| s.sortie_id.as_str()).collect();
    assert_eq!(ids, [ID, other]);
    let refused: Vec<usize> = read.rejected.iter().map(|r| r.index).collect();
    assert_eq!(refused, [1, 2]);
    assert!(matches!(
        read.rejected[0].error,
        ListingError::Invalid("file path")
    ));
}

#[test]
fn a_repeated_sortie_id_refuses_every_copy() {
    let other = "0192f5a4-1111-7abc-8def-0123456789ab";
    let read = parse_listing(&listing(&[record(ID), record(other), record(ID)])).expect("reads");
    let ids: Vec<&str> = read.sorties.iter().map(|s| s.sortie_id.as_str()).collect();
    assert_eq!(ids, [other]);
    let refused: Vec<(usize, &str)> = read
        .rejected
        .iter()
        .map(|r| match &r.error {
            ListingError::DuplicateSortieId(id) => (r.index, id.as_str()),
            error => panic!("{error:?}"),
        })
        .collect();
    assert_eq!(refused, [(0, ID), (2, ID)]);
}

#[test]
fn files_that_share_an_archive_name_refuse_the_sortie() {
    let clashes: [(&[&str], &str); 6] = [
        (&["a", "a"], "a"),
        (&["a.bin", "A.bin"], "A.bin"),
        (&["Photos/É.jpg", "photos/é.jpg"], "photos/é.jpg"),
        (&["οδός.txt", "οδόσ.txt"], "οδόσ.txt"),
        (&["a", "a/b"], "a"),
        (&["x/y/z", "X/Y"], "X/Y"),
    ];
    for (paths, culprit) in clashes {
        match refusal(with_files(ID, paths)) {
            ListingError::DuplicateFile(path) | ListingError::FileUnderFile(path) => {
                assert_eq!(path.as_str(), culprit, "{paths:?}");
            }
            error => panic!("{paths:?}: {error:?}"),
        }
    }
    let distinct = with_files(ID, &["a/b", "a/c", "ab", "a.b/c"]);
    let read = parse_listing(&listing(&[distinct])).expect("reads");
    assert_eq!(read.sorties[0].files.len(), 4);
}

#[test]
fn file_paths_name_a_plain_file_on_windows() {
    let refused: &[&str] = &[
        "channels/con.jsonl",
        "channels/nul.jsonl",
        "channels/aux.jsonl",
        "channels/prn.jsonl",
        "channels/com1.jsonl",
        "channels/lpt1.jsonl",
        "NUL",
        "nul",
        "CON",
        "COM1",
        "COM0",
        "LPT9",
        "NUL.jsonl",
        "nul.tar.gz",
        "x/nul",
        "aux.txt",
        "CON .txt",
        "CONIN$",
        "CONOUT$",
        "conin$.log",
        "COM\u{b9}",
        "lpt\u{b3}.txt",
        "com\u{b2}",
        "a.",
        "a ",
        "a/b./c",
        "a/b /c",
        "...",
        ".. ",
        "a/.. /b",
        ".. /pwn1",
        "... /pwn2",
        ".. ./pwn3",
        ". ./pwn4",
        "..  /pwn5",
        "a/.../pwn7",
        "sub./../pwn8",
        "a/../b",
        "a/./b",
        "a/b/c/../../../etc",
        "/abs",
        "a//b",
        "a/",
        "",
        "C:/x",
        "C:x",
        "//srv/share/x",
        r"\\srv\share",
        r"a\b",
        "file:stream",
        "file::$DATA",
        "a*",
        "a?",
        "a<b",
        "a>b",
        "a|b",
        "a\"b",
        "a\u{0}b",
        "a\u{1}b",
        "a\nb",
        "a\u{1f}b",
        "a\u{7f}b",
        "a\u{202a}b",
        "a\u{202e}b",
        "\u{2066}x",
        "x\u{2069}",
        "PROGRA~1",
        "LONGFI~12.JPG",
        "a/b/c/d/e/f/g/h/i",
    ];
    let long_component = "a".repeat(241);
    let many_parts = vec!["a"; 300].join("/");
    let huge = "a".repeat(100_000);
    let generated = [long_component.as_str(), many_parts.as_str(), huge.as_str()];
    for path in refused.iter().copied().chain(generated) {
        let shown: String = path.chars().take(40).collect();
        assert!(path.parse::<SortieFilePath>().is_err(), "{shown:?}");
        let error = refusal(with_files(ID, &[path]));
        assert!(
            matches!(error, ListingError::Invalid("file path")),
            "{shown:?}: {error:?}"
        );
    }

    let accepted: &[&str] = &[
        "channels/vehicle.position.jsonl",
        "fc/00000042.BIN",
        "A.bin",
        " a",
        ".hidden",
        "a/.git/config",
        "a%2e%2e/b",
        "console.log",
        "com10",
        "lpt",
        "nul_",
        "x.nul",
        "\u{ff0f}x",
        "..\u{2024}",
        "\u{ff0e}\u{ff0e}/x",
        "e\u{301}",
        "\u{e9}",
        "a~b",
        "a/b/c/d/e/f/g/h",
    ];
    let longest = "a".repeat(240);
    for path in accepted.iter().copied().chain([longest.as_str()]) {
        let parsed: SortieFilePath = path.parse().unwrap_or_else(|e| panic!("{path:?}: {e}"));
        assert_eq!(parsed.as_str(), path);
    }
}

#[test]
fn sortie_listing_cap_16mib() {
    let body = listing(&[record(ID)]);
    let mut at_cap = body.clone();
    at_cap.resize(MAX_LISTING_BYTES, b' ');
    assert_eq!(MAX_LISTING_BYTES, 16 * 1024 * 1024);
    assert_eq!(parse_listing(&at_cap).expect("at the cap").sorties.len(), 1);
    assert_eq!(
        read_listing(at_cap.as_slice())
            .expect("at the cap")
            .sorties
            .len(),
        1
    );

    let mut over = body;
    over.resize(MAX_LISTING_BYTES + 1, b' ');
    assert!(matches!(
        parse_listing(&over),
        Err(ListingError::TooLarge { len }) if len == MAX_LISTING_BYTES + 1
    ));
    assert!(matches!(
        read_listing(std::io::repeat(b' ')),
        Err(ListingError::TooLarge { len }) if len == MAX_LISTING_BYTES + 1
    ));
}

#[test]
fn listing_counts_are_capped() {
    let tiny = json!({"sortie_id": ID, "files": []});
    let sorties = vec![tiny; MAX_LISTING_SORTIES + 1];
    assert!(matches!(
        parse_listing(&listing(&sorties)),
        Err(ListingError::TooManySorties { len }) if len == MAX_LISTING_SORTIES + 1
    ));

    let zeros = vec![0; MAX_LISTING_FILES + 1];
    let error = refusal(json!({"sortie_id": ID, "files": zeros}));
    assert!(
        matches!(error, ListingError::TooManyFiles { len } if len == MAX_LISTING_FILES + 1),
        "{error:?}"
    );

    let half = MAX_LISTING_FILES / 2 + 1;
    let sortie = |id: &str| {
        let paths: Vec<String> = (0..half).map(|n| format!("p/{n}.jpg")).collect();
        let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
        with_files(id, &paths)
    };
    let two = [sortie(ID), sortie("0192f5a4-1111-7abc-8def-0123456789ab")];
    assert!(matches!(
        parse_listing(&listing(&two)),
        Err(ListingError::TooManyFiles { len }) if len == 2 * half
    ));
}

fn contract() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("vectors/contract-vectors.json");
    serde_json::from_slice(&std::fs::read(path).expect("contract-vectors.json")).expect("json")
}

fn generation(n: u64) -> NonZeroU64 {
    NonZeroU64::new(n).unwrap()
}

/// A vector case `{status, body}` read as a release answer.
fn release_answer(case: &Value) -> Result<ReleaseAnswer, ReleaseAnswerError> {
    let status = u16::try_from(case["status"].as_u64().unwrap()).unwrap();
    parse_release_answer(status, &serde_json::to_vec(&case["body"]).unwrap())
}

/// The agent's `SortieReleased` 200, with the generation under the vectors' `tombstone_key`.
fn released(key: &str, already: bool, reason: &str) -> Value {
    let mut body = json!({
        "sortie_id": ID,
        "freed_bytes": 1_048_620,
        "tombstone": format!("released/{ID}.json"),
        "already_released": already,
        "release_reason": reason,
        "released_at_ns": if already { json!(1_759_300_900_000_000_000_u64) } else { Value::Null },
    });
    body[key] = json!(3);
    body
}

fn answer_to(status: u16, body: &Value) -> Result<ReleaseAnswer, ReleaseAnswerError> {
    parse_release_answer(status, &serde_json::to_vec(body).unwrap())
}

#[test]
fn release_answers_read_as_the_vectors_say() {
    let contract = contract();
    let sortie = &contract["sortie"];
    let release = &sortie["release"];

    let query = release["query"].as_str().unwrap();
    for (id, n) in [
        (ID, 1),
        (ID, 3),
        ("0192f5a4-1111-7abc-8def-0123456789ab", 7),
    ] {
        let parsed: SortieId = id.parse().unwrap();
        assert_eq!(
            release_path(&parsed, generation(n)),
            format!("/api/v1/sorties/{id}?{query}={n}"),
            "the generation always goes, the first one included"
        );
    }

    let mismatch = &release["mismatch"];
    let held = mismatch["body"]["detail"]["generation"].as_u64().unwrap();
    assert_ne!(Some(held), mismatch["requested"].as_u64());
    assert_eq!(
        release_answer(mismatch),
        Ok(ReleaseAnswer::GenerationMismatch {
            generation: generation(held)
        }),
        "a mismatch names the generation the vehicle holds"
    );
    assert_eq!(
        release_answer(&release["log_pending"]),
        Ok(ReleaseAnswer::LogPending)
    );

    let key = release["tombstone_key"].as_str().unwrap();
    for reason in sortie["release_reasons"].as_array().unwrap() {
        let reason = reason.as_str().unwrap();
        let expected = match reason {
            "released_by_gcs" => ReleaseReason::ReleasedByGcs,
            "disk_floor" => ReleaseReason::DiskFloor,
            "unknown" => ReleaseReason::Unknown,
            other => panic!("the drone names release reason {other}, which the GCS does not read"),
        };
        for already in [false, true] {
            assert_eq!(
                answer_to(200, &released(key, already, reason)),
                Ok(ReleaseAnswer::Released {
                    sortie_id: ID.to_owned(),
                    generation: Some(generation(3)),
                    already,
                    reason: expected,
                }),
                "{reason}, already_released {already}"
            );
        }
    }

    let mut unversioned = released(key, true, "disk_floor");
    unversioned.as_object_mut().unwrap().remove(key);
    assert_eq!(
        answer_to(200, &unversioned),
        Ok(ReleaseAnswer::Released {
            sortie_id: ID.to_owned(),
            generation: None,
            already: true,
            reason: ReleaseReason::DiskFloor,
        }),
        "a tombstone without a generation names none"
    );

    assert_eq!(
        answer_to(404, &json!({"detail": {"code": "sortie_not_found"}})),
        Ok(ReleaseAnswer::NotFound)
    );

    let mut no_tombstone = released(key, false, "released_by_gcs");
    no_tombstone.as_object_mut().unwrap().remove("tombstone");
    let mut no_id = released(key, false, "released_by_gcs");
    no_id.as_object_mut().unwrap().remove("sortie_id");
    for body in [no_tombstone, no_id, json!([]), json!("released")] {
        assert_eq!(
            answer_to(200, &body),
            Err(ReleaseAnswerError::Invalid),
            "a 200 without a sortie and its tombstone is no release receipt: {body}"
        );
    }
    assert_eq!(
        parse_release_answer(200, b"not json"),
        Err(ReleaseAnswerError::Invalid)
    );

    for (status, body) in [
        (404, json!({"detail": "Not Found"})),
        (
            409,
            json!({"detail": {"code": "workload_busy", "error": "workload_busy"}}),
        ),
        (500, json!({})),
        (503, json!({"detail": {"code": "nonce_pressure"}})),
    ] {
        assert_eq!(
            answer_to(status, &body),
            Err(ReleaseAnswerError::Status(status)),
            "an answer the contract does not name for a release: {status} {body}"
        );
    }
}

#[test]
fn yield_answers_read_as_the_vectors_say() {
    let contract = contract();
    let vectors = &contract["sortie"]["log_pull_yield"];
    assert_eq!(vectors["method"], "POST");
    assert_eq!(vectors["path"], YIELD_PATH);

    let cases = vectors["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 3);
    for case in cases {
        let response = &case["response"];
        let expected = YieldAnswer {
            answered: response["answered"].as_bool().unwrap(),
            was_pulling: response["was_pulling"].as_bool().unwrap(),
            sortie_id: response["sortie_id"].as_str().map(str::to_owned),
            attempts: response["attempts"]
                .as_u64()
                .map(|attempts| u32::try_from(attempts).unwrap()),
        };
        assert_eq!(
            parse_yield_answer(&serde_json::to_vec(response).unwrap()),
            Ok(expected),
            "{}",
            case["why"]
        );
    }
    assert_eq!(
        parse_yield_answer(&serde_json::to_vec(&cases[0]["response"]).unwrap()),
        Ok(YieldAnswer {
            answered: true,
            was_pulling: true,
            sortie_id: Some("6f0c2a4e-8d1b-4c3a-9e2f-0a1b2c3d4e5f".to_owned()),
            attempts: Some(0),
        }),
        "a stopped pull names its sortie and its attempts"
    );

    for body in [
        json!({"answered": true}),
        json!({"was_pulling": false}),
        json!({"answered": "yes", "was_pulling": false}),
        json!({"answered": true, "was_pulling": 0}),
        json!([true, false]),
    ] {
        assert_eq!(
            parse_yield_answer(&serde_json::to_vec(&body).unwrap()),
            Err(YieldAnswerInvalid),
            "{body}"
        );
    }
    assert_eq!(parse_yield_answer(b"not json"), Err(YieldAnswerInvalid));
}
