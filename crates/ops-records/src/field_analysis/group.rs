//! What names an analysed set of sorties: its group key, the request's sortie labels, its capture
//! set id and the request id. The same set, stages and mode always give the same names.

use sha2::{Digest, Sha256};
use world_api::ReshootRequestId;
use world_api::reshoot::{AnalysisStage, CaptureSetId};

use super::{AnalysedSortie, FieldMode};

/// `world_api::reshoot::MAX_ID_CHARS`: the longest sortie label a request carries.
const MAX_LABEL_CHARS: usize = 64;
/// A long label keeps this many characters before its hash.
const LABEL_HEAD_CHARS: usize = 47;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `<device>/<sortie>/<generation>` of every sortie, sorted, one per line.
pub(crate) fn group_key(sorties: &[AnalysedSortie]) -> String {
    let mut keys: Vec<String> = sorties
        .iter()
        .map(|s| format!("{}/{}/{}", s.device_id, s.sortie_id, s.generation))
        .collect();
    keys.sort();
    keys.join("\n")
}

/// `<device>/<sortie>`, or its first 47 characters, `~` and 16 hex of its sha256 when that is
/// longer than a request label may be.
pub(crate) fn label(sortie: &AnalysedSortie) -> String {
    let key = format!("{}/{}", sortie.device_id, sortie.sortie_id);
    if key.chars().count() <= MAX_LABEL_CHARS {
        return key;
    }
    let head: String = key.chars().take(LABEL_HEAD_CHARS).collect();
    let hash = hex(&Sha256::digest(key.as_bytes()));
    format!("{head}~{}", &hash[..16])
}

/// `field-` and 16 hex of the group key's sha256.
pub(crate) fn capture_id(group_key: &str) -> CaptureSetId {
    let hash = hex(&Sha256::digest(group_key.as_bytes()));
    serde_json::from_value(serde_json::Value::String(format!("field-{}", &hash[..16])))
        .expect("a capture set id is a JSON string")
}

/// A UUID v8 over everything the request is made from.
pub(crate) fn request_id(
    gcs_id: &str,
    intent_digest: &str,
    group_key: &str,
    weights: u32,
    stages: &[AnalysisStage],
    mode: FieldMode,
) -> ReshootRequestId {
    let stages: Vec<&str> = stages
        .iter()
        .map(|stage| match stage {
            AnalysisStage::Geometry => "geometry",
            AnalysisStage::PreviewSfm => "preview_sfm",
            AnalysisStage::Predictor => "predictor",
        })
        .collect();
    let mode = match mode {
        FieldMode::Full => "full",
        FieldMode::Throttled => "throttled",
    };
    let text = serde_json::json!({
        "gcs": gcs_id,
        "intent": intent_digest,
        "sorties": group_key,
        "weights": weights,
        "stages": stages,
        "mode": mode,
    })
    .to_string();
    let digest = Sha256::digest(text.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    ReshootRequestId::from_uuid(uuid::Builder::from_custom_bytes(bytes).into_uuid())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sortie(id: &str) -> AnalysedSortie {
        AnalysedSortie {
            device_id: "dx-0123456789ABCDEF".to_owned(),
            sortie_id: id.to_owned(),
            generation: 1,
        }
    }

    #[test]
    fn a_short_label_is_the_key_and_a_long_one_is_cut_with_its_hash() {
        assert_eq!(
            label(&sortie("3-20261208T101500Z")),
            "dx-0123456789ABCDEF/3-20261208T101500Z"
        );
        let long = sortie(&format!("3-20261208T101500Z-{}", "a".repeat(45)));
        let cut = label(&long);
        assert_eq!(cut.chars().count(), 64);
        assert_eq!(cut.as_bytes()[47], b'~');
    }

    #[test]
    fn the_same_inputs_name_the_same_request() {
        let key = group_key(&[sortie("b"), sortie("a")]);
        assert_eq!(key, group_key(&[sortie("a"), sortie("b")]));
        let id = |mode| request_id("gcs-1", "d", &key, 1, &[AnalysisStage::Geometry], mode);
        assert_eq!(id(FieldMode::Full), id(FieldMode::Full));
        assert_ne!(id(FieldMode::Full), id(FieldMode::Throttled));
        assert_eq!(id(FieldMode::Full).as_uuid().get_version_num(), 8);
        assert_eq!(capture_id(&key).as_str().len(), 22);
    }
}
