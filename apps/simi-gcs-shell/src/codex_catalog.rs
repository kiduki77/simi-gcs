//! The Codex model catalog, pinned to one model. Codex's apply_patch, sub-agent and tool-search
//! tools cannot be turned off by argument, so the pinned catalog turns them off. The shell gets
//! the catalog itself, with `codex debug models`; the server has no way to hand it one.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

/// The one entry of `raw` for `model`, with its tool switches off. `None` when the catalog does
/// not list the model.
pub fn pin_catalog(raw: &str, model: &str) -> Option<String> {
    let catalog: Value = serde_json::from_str(raw).ok()?;
    let entry = catalog
        .get("models")?
        .as_array()?
        .iter()
        .find(|entry| entry.get("slug").and_then(Value::as_str) == Some(model))?;
    let mut pinned: Map<String, Value> = entry.as_object()?.clone();
    for (key, value) in [
        ("apply_patch_tool_type", Value::Null),
        ("tool_mode", Value::Null),
        ("multi_agent_version", Value::Null),
        ("supports_search_tool", Value::Bool(false)),
        ("experimental_supported_tools", json!([])),
    ] {
        pinned.insert(key.to_owned(), value);
    }
    Some(json!({ "models": [pinned] }).to_string())
}

/// The lowercase hex SHA-256 of the pinned catalog, sent in `started`.
pub fn catalog_sha(catalog: &str) -> String {
    Sha256::digest(catalog.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use cli_sandbox::bridge::test_vectors;

    use super::*;

    #[test]
    fn the_catalog_keeps_one_model_with_its_tool_switches_off() {
        let case = &test_vectors()["catalog"];
        let model = case["model"].as_str().unwrap();
        let pinned = pin_catalog(&case["raw"].to_string(), model).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&pinned).unwrap(),
            case["pinned"]
        );
        assert_eq!(catalog_sha(&pinned).len(), 64);
    }

    #[test]
    fn a_model_the_catalog_does_not_list_gives_nothing() {
        let case = &test_vectors()["catalog"];
        assert_eq!(pin_catalog(&case["raw"].to_string(), "not-there"), None);
        assert_eq!(pin_catalog("not json", "m"), None);
    }
}
