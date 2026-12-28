//! The old shell's bridge vectors, for the tests of every crate that speaks the bridge.

use serde_json::Value;

/// The route the old GCS served its MCP tools on. It is the vectors' first difference from this
/// GCS.
const OLD_MCP_PATH: &str = "/api/v1/assistant/mcp";

/// The old shell refused more than 64 tool names a turn. This GCS offers more tools than that, so
/// its shell refuses more than 256 (a PLT-37 deviation, G7-04 amendments A2 and A3). It is the
/// vectors' second difference.
const OLD_TOOL_CAP: usize = 64;
const TOOL_CAP: usize = 256;

/// `vectors/assistant_bridge_vectors.json`, with the old MCP path replaced by [`super::MCP_PATH`]
/// and the refusal one name over the old tool cap moved to one name over this shell's cap.
#[doc(hidden)]
pub fn test_vectors() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/vectors/assistant_bridge_vectors.json"
    );
    let text = std::fs::read_to_string(path).expect("the vectors are in the checkout");
    let mut vectors: Value = serde_json::from_str(&text.replace(OLD_MCP_PATH, super::MCP_PATH))
        .expect("the vectors are JSON");

    let mut moved = 0;
    for case in vectors["refused_requests"]
        .as_array_mut()
        .expect("the vectors have refused_requests")
    {
        let Some(names) = case
            .pointer_mut("/request/mcp/tool_names")
            .and_then(Value::as_array_mut)
        else {
            continue;
        };
        if names.len() == OLD_TOOL_CAP + 1 {
            *names = (0..=TOOL_CAP)
                .map(|index| Value::String(format!("t{index}")))
                .collect();
            moved += 1;
        }
    }
    assert_eq!(
        moved, 1,
        "the vectors hold one refusal over the old tool cap"
    );
    vectors
}
