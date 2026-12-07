//! Frames come off the network from a vehicle. Every truncation of a valid frame is refused, and bit
//! flips anywhere in it never panic.

use std::path::Path;

use serde_json::Value;
use simi_wire::canonical_json;
use simi_wire::collect::{StreamMessage, collect_lines};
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
        for _ in 0..4000 {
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
            refused > 1000,
            "{name}: only {refused} of 4000 flips refused"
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
