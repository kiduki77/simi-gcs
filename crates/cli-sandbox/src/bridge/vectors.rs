//! The old shell's bridge vectors, for the tests of every crate that speaks the bridge.

use serde_json::Value;

/// The route the old GCS served its MCP tools on. It is the vectors' only difference from this
/// GCS.
const OLD_MCP_PATH: &str = "/api/v1/assistant/mcp";

/// `vectors/assistant_bridge_vectors.json`, with the old MCP path replaced by [`super::MCP_PATH`].
#[doc(hidden)]
pub fn test_vectors() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/vectors/assistant_bridge_vectors.json"
    );
    let text = std::fs::read_to_string(path).expect("the vectors are in the checkout");
    serde_json::from_str(&text.replace(OLD_MCP_PATH, super::MCP_PATH))
        .expect("the vectors are JSON")
}
