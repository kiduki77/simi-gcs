//! Writes `assets/param-metadata/<set>.json.zst` from the old GCS snapshots (spec FLT-29).
//!
//!     cargo run -p fleet-setup --example build_param_metadata -- [OLD_GCS]
//!
//! OLD_GCS defaults to C:/workspace/01_company/gcs/old/dx-sky_gcs and is only read. Each set is
//! parsed into `ParamMetadataSet`, so the embedded bytes are exactly what the server serves. Value
//! names are sorted by value, and HTML entities the old snapshots kept are decoded.

use std::collections::BTreeMap;
use std::path::PathBuf;

use fleet_setup::params::metadata::{ParamMeta, ParamMetadataSet, ParamValueName, set_ids};
use serde::Deserialize;

const LEVEL: i32 = 19;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OldSet {
    version: String,
    source: String,
    captured_at: String,
    parameters: BTreeMap<String, OldMeta>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OldMeta {
    summary: Option<String>,
    description: Option<String>,
    units: Option<String>,
    min: Option<f64>,
    max: Option<f64>,
    increment: Option<f64>,
    #[serde(default)]
    reboot: bool,
    #[serde(default)]
    values: BTreeMap<String, String>,
}

fn unescape(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn convert(name: &str, old: OldSet) -> ParamMetadataSet {
    let parameters = old
        .parameters
        .into_iter()
        .map(|(param, meta)| {
            let mut values: Vec<ParamValueName> = meta
                .values
                .into_iter()
                .map(|(value, label)| ParamValueName {
                    value: value
                        .parse()
                        .unwrap_or_else(|_| panic!("{name} {param}: value {value:?}")),
                    name: unescape(&label),
                })
                .collect();
            values.sort_by(|a, b| a.value.total_cmp(&b.value));
            let meta = ParamMeta {
                summary: meta.summary.as_deref().map(unescape),
                description: meta.description.as_deref().map(unescape),
                units: meta.units,
                min: meta.min,
                max: meta.max,
                increment: meta.increment,
                reboot: meta.reboot,
                values,
            };
            (param, meta)
        })
        .collect();
    ParamMetadataSet {
        set: name.to_owned(),
        version: old.version,
        source: old.source,
        captured_at: old.captured_at,
        parameters,
    }
}

fn main() {
    let old = PathBuf::from(
        std::env::args()
            .nth(1)
            .unwrap_or_else(|| "C:/workspace/01_company/gcs/old/dx-sky_gcs".to_owned()),
    )
    .join("backend/contracts/parameter_metadata");
    let out = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("assets/param-metadata");
    let mut total = 0;
    for id in set_ids() {
        let name = id.to_string();
        let source = std::fs::read(old.join(format!("{name}.json")))
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        let set = convert(
            &name,
            serde_json::from_slice(&source).expect("an old set parses"),
        );
        let json = serde_json::to_vec(&set).expect("a set serializes");
        let compressed = zstd::encode_all(json.as_slice(), LEVEL).expect("zstd compresses");
        std::fs::write(out.join(format!("{name}.json.zst")), &compressed).expect("write");
        total += compressed.len();
        println!(
            "{name}: {} parameters, {} -> {} bytes",
            set.parameters.len(),
            json.len(),
            compressed.len()
        );
    }
    println!("total {total} bytes");
}
