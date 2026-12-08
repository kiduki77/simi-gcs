use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use simi_wire::canonical_json;
use simi_wire::collect::{
    COLLECT_LIVE_SCHEMA_VERSION, ChannelName, ChannelPattern, CollectError, CollectLiveCapability,
    GapReason, LatestOnly, LineError, MAX_HZ, MAX_LINE_ERRORS, MAX_SUBSCRIPTIONS, MaxHz,
    STREAM_PATH, Sample, StreamMessage, Subscribe, UNTHROTTLED_CHANNELS, collect_lines, schema_for,
    throttled,
};

fn vector(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("vectors")
        .join(name);
    let text = std::fs::read_to_string(&path).expect("vector file");
    serde_json::from_str(&text).expect("vector JSON")
}

fn cases<'a>(file: &'a Value, section: &str) -> &'a [Value] {
    file[section].as_array().expect(section)
}

fn id(case: &Value) -> &str {
    case["id"].as_str().expect("id")
}

fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("serializes")
}

/// Every expected channel sample of the drone's normalization vectors, written as the recorder files
/// them (one canonical line each), reads back byte for byte and fits its fixed schema.
#[test]
fn collect_vectors() {
    let file = vector("vectors-collect.json");
    assert_eq!(file["schema_version"], 1);
    let mut read = 0;
    for case in cases(&file, "cases") {
        let name = case["name"].as_str().expect("name");
        for (channel, samples) in case["expect"].as_object().expect("expect") {
            ChannelName::try_from(channel.clone()).expect(channel);
            let samples = samples.as_array().expect("samples");
            let lines: Vec<String> = samples
                .iter()
                .map(|sample| canonical_json(sample).expect("canonical"))
                .collect();
            let filed = lines
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>();
            let parsed: Vec<Sample> = collect_lines(filed.as_bytes())
                .collect::<Result<_, _>>()
                .unwrap_or_else(|error| panic!("{name} {channel}: {error}"));
            assert_eq!(parsed.len(), samples.len(), "{name} {channel}");
            for (sample, line) in parsed.iter().zip(&lines) {
                assert_eq!(
                    canonical_json(sample).as_ref(),
                    Ok(line),
                    "{name} {channel}"
                );
                if let Some(schema) = schema_for(channel) {
                    assert_eq!(sample.values_error(schema), None, "{name} {channel}");
                }
            }
            assert!(
                parsed.windows(2).all(|pair| pair[0].seq < pair[1].seq),
                "{name} {channel} seq increases"
            );
            read += parsed.len();
        }
    }
    assert_eq!(read, 40);
}

#[test]
fn collect_vectors_schemas_match_the_drone_descriptors() {
    let file = vector("vectors-collect-live.json");
    let mut descriptors: Vec<&Value> = cases(&file, "stream")
        .iter()
        .filter(|case| case["valid"] == true)
        .flat_map(|case| {
            let message = &case["message"];
            match message["type"].as_str() {
                Some("hello") => message["descriptors"]
                    .as_array()
                    .expect("list")
                    .iter()
                    .collect(),
                Some("descriptor") => vec![&message["descriptor"]],
                _ => vec![],
            }
        })
        .collect();
    descriptors.extend(
        cases(&file, "datagrams")
            .iter()
            .filter(|case| case["valid"] == true && case["message"]["type"] == "descriptor")
            .map(|case| &case["message"]["descriptor"]),
    );
    assert_eq!(descriptors.len(), 5);
    for descriptor in descriptors {
        let name = descriptor["name"].as_str().expect("name");
        let schema = schema_for(name).unwrap_or_else(|| panic!("{name} has a fixed schema"));
        let ours: serde_json::Map<String, Value> = schema
            .iter()
            .map(|(key, spec)| {
                let spec = serde_json::to_value(spec.to_spec()).expect("spec");
                ((*key).to_owned(), spec)
            })
            .collect();
        assert_eq!(Value::Object(ours), descriptor["schema"], "{name}");
    }
}

#[test]
fn collect_vectors_value_types_are_checked() {
    let line = br#"{"fc_boot_ns":null,"seq":1,"t":{"domain":"fc_boot","method":"fc_telemetry","sigma_ns":null,"t_ns":1},"v":{"alt_amsl_m":null,"alt_rel_m":1,"lat":"37.5","lon":126.9}}
"#;
    let sample = collect_lines(line).next().expect("line").expect("sample");
    let schema = schema_for("vehicle.position").expect("schema");
    assert!(sample.values_error(schema).is_some(), "lat as a string");
    assert!(schema_for("battery.12").is_some());
    assert!(schema_for("gimbal.0.pointing").is_some());
    assert!(schema_for("battery.x").is_none());
    assert!(schema_for("camera.0.frame").is_none());
}

#[test]
fn collect_file_reads_on_past_a_bad_line() {
    let good = br#"{"fc_boot_ns":5,"seq":1,"t":{"domain":"fc_boot","method":"fc_telemetry","sigma_ns":null,"t_ns":5},"v":{"x":1}}"#;
    let mut file = Vec::new();
    file.extend_from_slice(good);
    file.extend_from_slice(b"\r\n\n{\"seq\":2}\n");
    file.extend_from_slice(good);
    file.extend_from_slice(b"\n");
    file.extend_from_slice(&good[..40]);
    let results: Vec<_> = collect_lines(&file).collect();
    assert_eq!(results.len(), 4);
    assert!(results[0].is_ok());
    let error = results[1].as_ref().expect_err("missing keys");
    assert_eq!(error.line, 3);
    assert!(matches!(error.error, LineError::Malformed(_)));
    assert!(results[2].is_ok());
    let torn = results[3].as_ref().expect_err("torn tail");
    assert!(matches!(torn.error, LineError::Unterminated));
}

#[test]
fn collect_file_refuses_an_overlong_line() {
    let mut file = vec![b' '; simi_wire::collect::MAX_COLLECT_LINE_BYTES + 1];
    file[0] = b'{';
    file.push(b'\n');
    let error = collect_lines(&file)
        .next()
        .expect("line")
        .expect_err("too long");
    assert!(matches!(error.error, LineError::TooLong { .. }));
}

/// The old GCS read the agent's datagram envelopes on the stream, with one exception: a descriptor may
/// omit `source`, as the drone's own receiver allows.
const READER_LENIENT: [&str; 1] = ["descriptor_without_source"];

#[test]
fn collect_live_vectors_stream() {
    let file = vector("vectors-collect-live.json");
    let stream = cases(&file, "stream");
    assert_eq!(stream.len(), 16);
    for case in stream {
        let parsed = StreamMessage::parse(&bytes(&case["message"]));
        assert_eq!(
            parsed.is_ok(),
            case["valid"] == true,
            "{}: {parsed:?}",
            id(case)
        );
    }
}

#[test]
fn collect_live_vectors_datagrams() {
    let file = vector("vectors-collect-live.json");
    let datagrams = cases(&file, "datagrams");
    assert_eq!(datagrams.len(), 16);
    for case in datagrams {
        let expected = case["valid"] == true || READER_LENIENT.contains(&id(case));
        let parsed = StreamMessage::parse(&bytes(&case["message"]));
        assert_eq!(parsed.is_ok(), expected, "{}: {parsed:?}", id(case));
    }
}

#[test]
fn collect_live_vectors_valid_messages_keep_their_values() {
    let file = vector("vectors-collect-live.json");
    let mut checked = 0;
    for case in cases(&file, "stream")
        .iter()
        .chain(cases(&file, "datagrams"))
    {
        let message = &case["message"];
        let Ok(parsed) = StreamMessage::parse(&bytes(message)) else {
            continue;
        };
        match parsed {
            StreamMessage::Samples { channel, samples } => {
                assert_eq!(channel.as_str(), message["channel"]);
                assert_eq!(
                    serde_json::to_value(&samples).ok().as_ref(),
                    Some(&message["samples"])
                );
            }
            StreamMessage::Hello {
                sysid, descriptors, ..
            } => {
                assert_eq!(
                    sysid.map(|id| u64::from(id.get())),
                    message["sysid"].as_u64()
                );
                assert_eq!(
                    descriptors.len(),
                    message["descriptors"].as_array().expect("list").len()
                );
            }
            StreamMessage::Gap { reason, .. } => {
                assert_eq!(
                    serde_json::to_value(reason).ok().as_ref(),
                    Some(&message["reason"])
                );
            }
            StreamMessage::Descriptor(descriptor) => {
                assert_eq!(descriptor.name.as_str(), message["descriptor"]["name"]);
            }
        }
        checked += 1;
    }
    assert_eq!(checked, 13);
}

#[test]
fn collect_live_vectors_errors_name_the_rule() {
    let samples =
        |seqs: &str| format!(r#"{{"type":"samples","channel":"battery.0","samples":[{seqs}]}}"#);
    let line = |seq: u64| {
        format!(
            r#"{{"seq":{seq},"t":{{"t_ns":1,"domain":"fc_boot","method":"m","sigma_ns":null}},"fc_boot_ns":null,"v":{{}}}}"#
        )
    };
    assert!(matches!(
        StreamMessage::parse(samples("").as_bytes()),
        Err(CollectError::EmptySamples)
    ));
    assert!(matches!(
        StreamMessage::parse(samples(&format!("{},{}", line(2), line(2))).as_bytes()),
        Err(CollectError::SeqNotIncreasing { index: 1 })
    ));
    assert!(matches!(
        StreamMessage::parse(
            br#"{"type":"gap","channel":"a","reason":"reconnect","from_seq":3,"to_seq":2}"#
        ),
        Err(CollectError::GapReversed)
    ));
    assert!(matches!(
        StreamMessage::parse(br#"{"type":"subscribe","schema_version":1,"channels":[]}"#),
        Err(CollectError::UnknownType)
    ));
    assert!(matches!(
        StreamMessage::parse(
            br#"{"type":"gap","channel":"a","reason":"reconnect","from_seq":NaN,"to_seq":2}"#
        ),
        Err(CollectError::Malformed(_))
    ));
    let oversized = vec![b' '; simi_wire::collect::MAX_STREAM_MESSAGE_BYTES + 1];
    assert!(matches!(
        StreamMessage::parse(&oversized),
        Err(CollectError::TooLarge { .. })
    ));
}

#[test]
fn collect_live_vectors_subscribe() {
    let file = vector("vectors-collect-live.json");
    let subscribe = cases(&file, "subscribe");
    assert_eq!(subscribe.len(), 13);
    for case in subscribe {
        let parsed = Subscribe::parse(case["message"].clone());
        assert_eq!(
            parsed.is_ok(),
            case["valid"] == true,
            "{}: {parsed:?}",
            id(case)
        );
    }
}

#[test]
fn collect_live_vectors_subscribe_round_trips() {
    let file = vector("vectors-collect-live.json");
    let message = &cases(&file, "subscribe")[0]["message"];
    let parsed = Subscribe::parse(message.clone()).expect("valid");
    assert_eq!(
        Subscribe::parse(serde_json::from_str(&parsed.to_json()).expect("JSON")).ok(),
        Some(parsed.clone())
    );
    // Rates go out as floats, as the old GCS sent `float(max_hz)`.
    assert_eq!(
        parsed.to_json(),
        r#"{"type":"subscribe","schema_version":1,"channels":[{"channel":"vehicle.position","max_hz":10.0},{"channel":"battery.*","max_hz":1.5},{"channel":"events","max_hz":null},{"channel":"*","max_hz":2.0}]}"#
    );
}

#[test]
fn collect_live_vectors_patterns() {
    let file = vector("vectors-collect-live.json");
    let patterns = cases(&file, "patterns");
    assert_eq!(patterns.len(), 8);
    for case in patterns {
        let pattern = case["pattern"].as_str().expect("pattern");
        let channel = case["channel"].as_str().expect("channel");
        let parsed = ChannelPattern::try_from(pattern.to_owned()).expect(pattern);
        assert_eq!(
            parsed.matches(channel),
            case["match"] == true,
            "{pattern} ~ {channel}"
        );
    }
}

#[test]
fn collect_live_vectors_precedence() {
    let file = vector("vectors-collect-live.json");
    let precedence = &file["precedence"];
    let subscribe = Subscribe::parse(precedence["subscribe"].clone()).expect("valid");
    let expect = precedence["expect"].as_array().expect("expect");
    assert_eq!(expect.len(), 4);
    for case in expect {
        let channel = case["channel"].as_str().expect("channel");
        let rate = subscribe.rate_for(channel).expect("matched");
        assert_eq!(rate.map(MaxHz::get), case["max_hz"].as_f64(), "{channel}");
    }
    let battery_only = Subscribe::parse(serde_json::json!({
        "type": "subscribe", "schema_version": 1,
        "channels": [{"channel": "battery.*", "max_hz": 1.0}],
    }))
    .expect("valid");
    assert_eq!(battery_only.rate_for("vehicle.position"), None);
}

#[test]
fn collect_live_vectors_throttle() {
    let file = vector("vectors-collect-live.json");
    let case = &file["throttle"];
    let channel = case["channel"].as_str().expect("channel");
    let max_hz = MaxHz::try_from(case["max_hz"].as_f64().expect("rate")).expect("in range");
    assert!(throttled(channel, Some(max_hz)));
    let at = |value: &Value| Duration::from_secs_f64(value.as_f64().expect("seconds"));
    let mut thinning = LatestOnly::new(max_hz.interval());
    let mut forwarded: Vec<(Duration, u64)> = Vec::new();
    let run_until = |thinning: &mut LatestOnly<u64>, until: Duration, out: &mut Vec<_>| {
        while let Some(deadline) = thinning.deadline().filter(|due| *due <= until) {
            if let Some(seq) = thinning.release(deadline) {
                out.push((deadline, seq));
            }
        }
    };
    let arrivals = case["arrivals"].as_array().expect("arrivals");
    assert_eq!(arrivals.len(), 5);
    for arrival in arrivals {
        let now = at(&arrival["at_s"]);
        run_until(&mut thinning, now, &mut forwarded);
        let newest = arrival["seqs"]
            .as_array()
            .and_then(|seqs| seqs.last())
            .and_then(Value::as_u64);
        if let Some(seq) = thinning.offer(newest.expect("seq"), now) {
            forwarded.push((now, seq));
        }
    }
    run_until(&mut thinning, Duration::MAX, &mut forwarded);
    let expected: Vec<(Duration, u64)> = case["forwarded"]
        .as_array()
        .expect("forwarded")
        .iter()
        .map(|item| {
            let seqs = item["seqs"].as_array().expect("seqs");
            assert_eq!(seqs.len(), 1);
            (at(&item["at_s"]), seqs[0].as_u64().expect("seq"))
        })
        .collect();
    assert_eq!(expected.len(), 4);
    assert_eq!(forwarded, expected);
}

#[test]
fn collect_live_vectors_capability_and_limits() {
    let file = vector("vectors-collect-live.json");
    assert_eq!(file["schema_version"], COLLECT_LIVE_SCHEMA_VERSION);
    assert_eq!(file["stream_path"], STREAM_PATH);
    assert_eq!(file["capability_word"], simi_wire::collect::CAPABILITY_WORD);

    let block: CollectLiveCapability =
        serde_json::from_value(file["capability_block"].clone()).expect("block");
    assert!(block.stream_usable());
    assert_eq!(
        serde_json::to_value(&block).ok().as_ref(),
        Some(&file["capability_block"])
    );
    let newer = CollectLiveCapability {
        schema_version: 2,
        ..block
    };
    assert!(!newer.stream_usable());

    let limits = &file["limits"];
    assert_eq!(limits["max_hz"].as_f64(), Some(MAX_HZ));
    assert_eq!(
        limits["max_subscriptions"].as_u64(),
        Some(MAX_SUBSCRIPTIONS as u64)
    );
    let unthrottled: Vec<&str> = limits["unthrottled_channels"]
        .as_array()
        .expect("list")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(unthrottled, UNTHROTTLED_CHANNELS);
    let reasons: Vec<Value> = [
        GapReason::AgentDrop,
        GapReason::CollectDrop,
        GapReason::Reconnect,
    ]
    .iter()
    .map(|reason| serde_json::to_value(reason).expect("word"))
    .collect();
    assert_eq!(&Value::Array(reasons), &limits["gap_reasons"]);
}

#[test]
fn channel_names_never_name_a_windows_device() {
    let refused = [
        "con",
        "prn",
        "aux",
        "nul",
        "com0",
        "com1",
        "com9",
        "lpt1",
        "lpt9",
        "con.x",
        "nul.jsonl",
        "aux.a.b",
    ];
    for name in refused {
        assert!(ChannelName::try_from(name.to_owned()).is_err(), "{name}");
        assert!(ChannelPattern::try_from(name.to_owned()).is_err(), "{name}");
        let prefix = format!("{name}.*");
        assert!(
            ChannelPattern::try_from(prefix.clone()).is_err(),
            "{prefix}"
        );
    }
    let accepted = [
        "a.con",
        "console",
        "com10",
        "lpt",
        "nul_",
        "x.nul",
        "vehicle.position",
    ];
    for name in accepted {
        assert!(ChannelName::try_from(name.to_owned()).is_ok(), "{name}");
    }
}

/// The drone takes any positive `max_hz`, so the GCS must too, and thin without panicking.
#[test]
fn tiny_rates_thin_without_overflow() {
    for hz in [1e-5, 1e-10, 1e-19, 5.4e-20, 1e-20, 1e-300, 5e-324] {
        let rate = MaxHz::try_from(hz).expect("positive rates are legal");
        let interval = rate.interval();
        assert!(interval >= Duration::from_secs(100_000), "{hz:e}");
        let mut thinning = LatestOnly::new(interval);
        let late = Duration::MAX - Duration::from_secs(1);
        assert_eq!(thinning.offer(1, late), Some(1), "{hz:e}");
        let held = late + Duration::from_millis(1);
        assert_eq!(thinning.offer(2, held), None, "{hz:e}");
        assert_eq!(thinning.deadline(), Some(Duration::MAX), "{hz:e}");
        assert_eq!(thinning.release(Duration::MAX), Some(2), "{hz:e}");
    }
    let subscribe = serde_json::json!({"type": "subscribe", "schema_version": 1,
        "channels": [{"channel": "*", "max_hz": 1e-300}]});
    let subscribe = Subscribe::parse(subscribe).expect("valid");
    let rate = subscribe
        .rate_for("vehicle.position")
        .flatten()
        .expect("rate");
    assert_eq!(rate.interval(), Duration::MAX);
}

#[test]
fn collect_file_stops_after_too_many_bad_lines() {
    let good = br#"{"fc_boot_ns":5,"seq":1,"t":{"domain":"fc_boot","method":"fc_telemetry","sigma_ns":null,"t_ns":5},"v":{"x":1}}"#;
    let mut file = Vec::new();
    file.extend_from_slice(good);
    file.push(b'\n');
    for _ in 0..MAX_LINE_ERRORS + 500 {
        file.extend_from_slice(b"x\n");
    }
    file.extend_from_slice(good);
    file.push(b'\n');
    let results: Vec<_> = collect_lines(&file).collect();
    assert_eq!(results.len(), 1 + MAX_LINE_ERRORS + 1);
    assert!(results[0].is_ok());
    let errors: Vec<_> = results[1..]
        .iter()
        .map(|result| result.as_ref().expect_err("bad line"))
        .collect();
    assert!(
        errors[..MAX_LINE_ERRORS]
            .iter()
            .all(|error| matches!(error.error, LineError::Malformed(_)))
    );
    let last = errors[MAX_LINE_ERRORS];
    assert!(matches!(last.error, LineError::TooManyErrors));
    assert_eq!(last.line, MAX_LINE_ERRORS + 2);
}
