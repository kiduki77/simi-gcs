//! Frames come off the network from a vehicle. Every truncation of a valid frame is refused, and bit
//! flips anywhere in it never panic. Neither do valid frames with any value swapped for an extreme one.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use simi_wire::ai::{
    AiControlResponse, AiLogsResponse, CapabilityReport, DeployJobStatus, ProbationReport,
    TaskProfile, TaskProfileBody,
};
use simi_wire::canonical_json;
use simi_wire::collect::{
    ChannelDescriptor, CollectLiveCapability, LatestOnly, StreamMessage, Subscribe, collect_lines,
    schema_for,
};
use simi_wire::detection::DetectionMessage;
use simi_wire::sortie::parse_listing;

fn vector(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("vectors")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).expect("vector file")).expect("vector JSON")
}

type Parser = fn(&[u8]) -> bool;

fn frames() -> Vec<(&'static str, Vec<u8>, Parser)> {
    let live = vector("vectors-collect-live.json");
    let stream = live["stream"].as_array().expect("stream");
    let message = |id: &str| {
        let case = stream.iter().find(|case| case["id"] == id).expect(id);
        serde_json::to_vec(&case["message"]).expect("serializes")
    };
    let collect = vector("vectors-collect.json");
    let mut line = canonical_json(&collect["cases"][0]["expect"]["vehicle.attitude"][0])
        .expect("canonical")
        .into_bytes();
    line.push(b'\n');
    let detection =
        serde_json::to_vec(&vector("vectors-ai.json")["detection_message"]).expect("serializes");
    let listing = br#"{"schema_version":2,"sorties":[{"sortie_id":"7-20261001T120000Z","sysid":7,"state":"complete","generation":2,"armed_at":{"t_ns":1,"domain":"fc_boot","method":"m","sigma_ns":null},"files":[{"role":"channel","path":"channels/battery.0.jsonl","sha256":"c1f1a2fcbfcd352f0990b3a9b4d9815b9c234fe322232d0093bb90dcd9debf35","bytes":44,"url":"/api/v1/sorties/7-20261001T120000Z/files/channels/battery.0.jsonl"}]}]}"#;

    let stream_ok: Parser = |raw| StreamMessage::parse(raw).is_ok();
    let line_ok: Parser = |raw| collect_lines(raw).all(|result| result.is_ok());
    let detection_ok: Parser = |raw| DetectionMessage::parse(raw).is_ok();
    let listing_ok: Parser = |raw| parse_listing(raw).is_ok();
    vec![
        ("hello", message("hello"), stream_ok),
        ("samples", message("samples"), stream_ok),
        ("gap", message("gap_collect_drop"), stream_ok),
        ("collect line", line, line_ok),
        ("detection", detection, detection_ok),
        ("listing", listing.to_vec(), listing_ok),
    ]
}

const FLIPS: usize = 20_000;

/// xorshift64: deterministic, so a failure reproduces.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

#[test]
fn truncated_frames_are_refused() {
    for (name, frame, parses) in frames() {
        assert!(parses(&frame), "{name} is valid whole");
        for cut in 0..frame.len() {
            let parsed = parses(&frame[..cut]);
            let blank_line = name == "collect line" && cut == 0;
            assert_eq!(parsed, blank_line, "{name} cut at {cut}");
        }
    }
}

#[test]
fn bit_flipped_frames_never_panic() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for (name, frame, parses) in frames() {
        let mut refused = 0;
        for _ in 0..FLIPS {
            let mut flipped = frame.clone();
            for _ in 0..=rng.below(3) {
                let at = rng.below(flipped.len());
                flipped[at] ^= 1 << rng.below(8);
            }
            if !parses(&flipped) {
                refused += 1;
            }
        }
        assert!(
            refused > FLIPS / 4,
            "{name}: only {refused} of {FLIPS} flips refused"
        );
    }
}

#[test]
fn random_bytes_are_refused() {
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    for (name, _, parses) in frames() {
        for _ in 0..2000 {
            let len = 1 + rng.below(512);
            let garbage: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
            let parsed = parses(&garbage);
            assert!(
                !parsed || garbage.iter().all(u8::is_ascii_whitespace),
                "{name}"
            );
        }
    }
}

/// Values that break naive arithmetic, sizes and indexing.
fn extreme(rng: &mut Rng) -> Value {
    match rng.below(26) {
        0 => Value::Null,
        1 => json!(true),
        2 => json!(false),
        3 => json!(0),
        4 => json!(-1),
        5 => json!(1),
        6 => json!(i64::MAX),
        7 => json!(i64::MIN),
        8 => json!(u64::MAX),
        9 => json!(1e308),
        10 => json!(-1e308),
        11 => json!(5e-324),
        12 => json!(1e-300),
        13 => json!(0.5),
        14 => json!(-0.0),
        15 => json!(""),
        16 => json!("x".repeat(70_000)),
        17 => json!([]),
        18 => json!({}),
        19 => json!([[[[[[1]]]]]]),
        20 => json!("../../etc/passwd"),
        21 => json!("nul"),
        22 => json!(255),
        23 => json!(256),
        24 => json!(4_294_967_296_u64),
        _ => json!(1.0),
    }
}

/// Replaces, removes, adds or duplicates one value somewhere in the tree.
fn mutate(value: &mut Value, rng: &mut Rng) {
    match value {
        Value::Object(map) if !map.is_empty() && rng.below(8) != 0 => {
            let key = map.keys().nth(rng.below(map.len())).cloned().expect("key");
            match rng.below(6) {
                0 => {
                    map.remove(&key);
                }
                1 => {
                    map.insert(key, extreme(rng));
                }
                _ => mutate(map.get_mut(&key).expect("key"), rng),
            }
        }
        Value::Object(map) => {
            map.insert(format!("k{}", rng.below(4)), extreme(rng));
        }
        Value::Array(items) if !items.is_empty() && rng.below(8) != 0 => {
            let at = rng.below(items.len());
            match rng.below(6) {
                0 => {
                    items.remove(at);
                }
                1 => items[at] = extreme(rng),
                2 => items.push(items[at].clone()),
                _ => mutate(&mut items[at], rng),
            }
        }
        Value::Array(items) => items.push(extreme(rng)),
        _ => *value = extreme(rng),
    }
}

type Exercise = Box<dyn Fn(&[u8])>;

fn parsed(raw: &[u8]) -> Option<Value> {
    serde_json::from_slice(raw).ok()
}

/// Each parser with valid seeds, and what the GCS does with a parse that succeeds.
fn exercises() -> Vec<(&'static str, Vec<Value>, Exercise)> {
    let live = vector("vectors-collect-live.json");
    let ai = vector("vectors-ai.json");
    let collect = vector("vectors-collect.json");
    let messages = |section: &str| -> Vec<Value> {
        live[section]
            .as_array()
            .expect(section)
            .iter()
            .map(|case| case["message"].clone())
            .collect()
    };
    let mut stream = messages("stream");
    stream.extend(messages("datagrams"));
    let lines: Vec<Value> = collect["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .flat_map(|case| case["expect"].as_object().expect("expect").values())
        .flat_map(|samples| samples.as_array().expect("samples").iter().cloned())
        .collect();
    let id = "7-20261001T120000Z";
    let path = "channels/vehicle.position.jsonl";
    let sortie = json!({"sortie_id": id, "sysid": 7, "state": "closed", "close_reason": "disarmed",
        "armed_at": {"t_ns": 1, "domain": "d", "method": "m", "sigma_ns": null},
        "files": [{"role": "channel", "path": path, "bytes": 44, "log_format": null,
                   "sha256": "c1f1a2fcbfcd352f0990b3a9b4d9815b9c234fe322232d0093bb90dcd9debf35",
                   "url": format!("/api/v1/sorties/{id}/files/{path}")}],
        "schema_version": 2, "generation": 3, "vehicle": {"device_id": "d", "sysid": 7},
        "fc_boot_epoch": 5, "arm_sequence": 2, "companion_boot_id": "x", "time": {"a": 1}});
    let listing = json!({"schema_version": 2, "sorties": [sortie.clone(), sortie]});
    let mut reports = vec![
        ai["capabilities"].clone(),
        ai["capabilities_phase2"]["blocks"].clone(),
        ai["ai_page_redesign"]["blocks"].clone(),
        ai["probation_report"].clone(),
    ];
    reports.extend(
        ai["deploy_job_status"]
            .as_object()
            .expect("jobs")
            .values()
            .cloned(),
    );
    reports.push(
        json!({"workload": "w", "enabled": true, "forced_by_env": false,
        "changed_at": "t", "request_id": "abcdefgh", "lines": ["a", "b"], "truncated": false}),
    );
    let mut profiles = ai["task_profile"]["valid_bodies"]
        .as_array()
        .expect("bodies")
        .clone();
    profiles.push(
        json!({"profile_id": "0192f5a4-7c1e-7b3a-9d10-4e5f6a7b8c9d", "revision": 1,
        "body": profiles[0].clone()}),
    );
    let descriptor = live["stream"][2]["message"]["descriptor"].clone();

    vec![
        (
            "listing",
            vec![listing],
            Box::new(|raw: &[u8]| drop(parse_listing(raw))),
        ),
        (
            "stream",
            stream,
            Box::new(|raw: &[u8]| drop(StreamMessage::parse(raw))),
        ),
        (
            "collect line",
            lines,
            Box::new(|raw: &[u8]| {
                let mut line = raw.to_vec();
                line.push(b'\n');
                for sample in collect_lines(&line).flatten() {
                    for channel in ["vehicle.position", "battery.0", "gimbal.1.pointing"] {
                        let _ = sample.values_error(schema_for(channel).expect("fixed"));
                    }
                }
            }),
        ),
        (
            "detection",
            vec![ai["detection_message"].clone()],
            Box::new(|raw: &[u8]| drop(DetectionMessage::parse(raw))),
        ),
        (
            "subscribe",
            messages("subscribe"),
            Box::new(|raw: &[u8]| {
                let Some(Ok(subscribe)) = parsed(raw).map(Subscribe::parse) else {
                    return;
                };
                let _ = subscribe.to_json();
                for channel in ["vehicle.position", "events", "a"] {
                    if let Some(Some(rate)) = subscribe.rate_for(channel) {
                        let mut thinning = LatestOnly::new(rate.interval());
                        let late = Duration::MAX - Duration::from_secs(1);
                        let _ = thinning.offer(1, late);
                        let _ = thinning.offer(2, late);
                        let _ = thinning.release(Duration::MAX);
                    }
                }
            }),
        ),
        (
            "descriptor and capability",
            vec![descriptor, live["capability_block"].clone()],
            Box::new(|raw: &[u8]| {
                let _ = serde_json::from_slice::<ChannelDescriptor>(raw);
                if let Ok(block) = serde_json::from_slice::<CollectLiveCapability>(raw) {
                    let _ = block.stream_usable();
                }
            }),
        ),
        (
            "task profile",
            profiles,
            Box::new(|raw: &[u8]| {
                if let Some(value) = parsed(raw) {
                    let _ = TaskProfile::parse(value.clone());
                    let _ = TaskProfileBody::parse(value);
                }
            }),
        ),
        (
            "ai reports",
            reports,
            Box::new(|raw: &[u8]| {
                let _ = serde_json::from_slice::<CapabilityReport>(raw);
                let _ = serde_json::from_slice::<DeployJobStatus>(raw);
                let _ = serde_json::from_slice::<ProbationReport>(raw);
                let _ = serde_json::from_slice::<AiControlResponse>(raw);
                let _ = serde_json::from_slice::<AiLogsResponse>(raw);
            }),
        ),
    ]
}

/// `SIMI_FUZZ_ITERS` raises the count per parser for a long local run.
#[test]
fn extreme_values_never_panic() {
    let iterations: usize = std::env::var("SIMI_FUZZ_ITERS")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(10_000);
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    for (name, seeds, exercise) in exercises() {
        for _ in 0..iterations {
            let mut value = seeds[rng.below(seeds.len())].clone();
            for _ in 0..=rng.below(3) {
                mutate(&mut value, &mut rng);
            }
            let raw = serde_json::to_vec(&value).expect("serializes");
            if catch_unwind(AssertUnwindSafe(|| exercise(&raw))).is_err() {
                let shown = String::from_utf8_lossy(&raw[..raw.len().min(400)]).into_owned();
                panic!("{name} panicked on {shown}");
            }
        }
    }
}
