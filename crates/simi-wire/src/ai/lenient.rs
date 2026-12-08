//! Field readers for agent reports, after the old GCS's `_str`/`_int`/`_strings` helpers: a field that
//! does not fit its type reads as its default instead of failing the report. Pair each with
//! `#[serde(default)]` so a missing key reads the same way.

use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

pub(super) fn value<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let raw = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(raw).unwrap_or_default())
}

/// Keeps the items that fit and drops the rest; anything but a list reads as empty.
pub(super) fn list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    Ok(items(Value::deserialize(deserializer)?).unwrap_or_default())
}

/// As [`list`], but anything but a list reads as `None`: unknown, not empty.
pub(super) fn known_list<'de, D, T>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    Ok(items(Value::deserialize(deserializer)?))
}

/// Keeps the entries that fit; anything but an object reads as empty.
pub(super) fn map<'de, D, T>(deserializer: D) -> Result<BTreeMap<String, T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let Value::Object(entries) = Value::deserialize(deserializer)? else {
        return Ok(BTreeMap::new());
    };
    Ok(entries
        .into_iter()
        .filter_map(|(key, raw)| Some((key, serde_json::from_value(raw).ok()?)))
        .collect())
}

fn items<T: DeserializeOwned>(raw: Value) -> Option<Vec<T>> {
    let Value::Array(items) = raw else {
        return None;
    };
    Some(
        items
            .into_iter()
            .filter_map(|item| serde_json::from_value(item).ok())
            .collect(),
    )
}
