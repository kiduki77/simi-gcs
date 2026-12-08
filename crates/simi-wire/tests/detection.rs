use std::path::Path;

use serde_json::{Value, json};
use simi_wire::detection::{
    DetectionError, DetectionMessage, MAX_DETECTION_MESSAGE_BYTES, rtp_diff,
};

fn ai_vectors() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("vectors/vectors-ai.json");
    serde_json::from_str(&std::fs::read_to_string(path).expect("vector file")).expect("vector JSON")
}

fn parse(message: &Value) -> Result<DetectionMessage, DetectionError> {
    DetectionMessage::parse(&serde_json::to_vec(message).expect("serializes"))
}

#[test]
fn ai_vectors_detection_message() {
    let vector = ai_vectors()["detection_message"].clone();
    let parsed = parse(&vector).expect("the shared vector is a valid message");
    assert_eq!(parsed.sysid.get(), 200);
    assert_eq!(parsed.frame.rtp_timestamp, 4_294_960_000);
    assert_eq!(parsed.boxes.len(), 1);
    assert_eq!(serde_json::to_value(&parsed).ok(), Some(vector.clone()));

    let mut heartbeat = vector.clone();
    heartbeat["boxes"] = json!([]);
    assert!(parse(&heartbeat).is_ok(), "empty boxes are a heartbeat");

    let mut extra = vector.clone();
    extra["future_key"] = json!(1);
    extra["frame"]["capture"]["future_key"] = json!(1);
    extra["boxes"][0]
        .as_object_mut()
        .expect("box")
        .remove("track_id");
    assert!(
        parse(&extra).is_ok(),
        "unknown keys are ignored, a missing track_id is null"
    );
}

#[test]
fn ai_vectors_detection_message_refusals() {
    let vector = ai_vectors()["detection_message"].clone();
    type Mutation = fn(&mut Value);
    let broken: [(&str, Mutation); 16] = [
        ("type", |m| m["type"] = json!("detection")),
        ("schema_version", |m| m["schema_version"] = json!(2)),
        ("sysid bool", |m| m["sysid"] = json!(true)),
        ("sysid zero", |m| m["sysid"] = json!(0)),
        ("digest", |m| m["release_digest"] = json!("ABC")),
        ("digest upper", |m| {
            m["release_digest"] =
                json!("9C5C619A2048D56ADC8C504FFD741D44963A29D9FD8CCDCFF677945E0385285A");
        }),
        ("rtp", |m| m["frame"]["rtp_timestamp"] = json!(1_u64 << 32)),
        ("ssrc", |m| m["frame"]["ssrc"] = json!(-1)),
        ("capture t_ns", |m| {
            m["frame"]["capture"]
                .as_object_mut()
                .expect("capture")
                .remove("t_ns");
        }),
        ("capture sigma_ns absent", |m| {
            m["frame"]["capture"]
                .as_object_mut()
                .expect("capture")
                .remove("sigma_ns");
        }),
        ("latency", |m| m["inference"]["latency_ms"] = json!("fast")),
        ("x", |m| m["boxes"][0]["x"] = json!(1.5)),
        ("score", |m| m["boxes"][0]["score"] = Value::Null),
        ("track_id", |m| m["boxes"][0]["track_id"] = json!("a")),
        ("boxes", |m| {
            m.as_object_mut().expect("message").remove("boxes");
        }),
        ("width", |m| m["frame"]["width"] = json!(0)),
    ];
    for (why, mutate) in broken {
        let mut message = vector.clone();
        mutate(&mut message);
        assert!(parse(&message).is_err(), "{why}");
    }
    let nan = serde_json::to_string(&vector)
        .expect("text")
        .replace("181.5", "NaN");
    assert!(DetectionMessage::parse(nan.as_bytes()).is_err());
    assert!(DetectionMessage::parse(b"[]").is_err());
    let oversized = vec![b' '; MAX_DETECTION_MESSAGE_BYTES + 1];
    assert!(matches!(
        DetectionMessage::parse(&oversized),
        Err(DetectionError::TooLarge { .. })
    ));
}

#[test]
fn ai_vectors_rtp_diff() {
    let vectors = ai_vectors();
    let cases = vectors["rtp_diff"].as_array().expect("cases");
    assert_eq!(cases.len(), 5);
    for case in cases {
        let side = |key: &str| u32::try_from(case[key].as_u64().expect(key)).expect("uint32");
        let diff = case["diff"].as_i64().expect("diff");
        assert_eq!(i64::from(rtp_diff(side("a"), side("b"))), diff, "{case}");
    }
}
