//! Parameter descriptions per firmware series (spec FLT-29): units, ranges, value names. The
//! field is offline, so seven sets ship inside the binary, each one zstd frame that
//! `examples/build_param_metadata.rs` writes from the old GCS snapshots. A set is decompressed
//! and parsed the first time someone asks for it.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use simi_mavlink::{Firmware, FirmwareVersion};
use utoipa::ToSchema;

/// One firmware series' descriptions, as served.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ParamMetadataSet {
    /// `ardupilot-4.5`, `px4-1.15` and so on.
    pub set: String,
    /// The release the descriptions were taken from, such as `stable-4.5.7`.
    pub version: String,
    pub source: String,
    pub captured_at: String,
    /// By parameter name. A set describes every parameter of its release, more than one vehicle
    /// has; screens show the ones in the vehicle's list.
    pub parameters: BTreeMap<String, ParamMeta>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ParamMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub units: Option<String>,
    /// The recommended range. The vehicle may accept values outside it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub increment: Option<f64>,
    /// A new value takes effect only after the autopilot restarts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reboot: bool,
    /// Named values, by value.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<ParamValueName>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ParamValueName {
    pub value: f64,
    pub name: String,
}

/// Which embedded set describes a firmware series.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SetId {
    pub firmware: Firmware,
    pub major: u8,
    pub minor: u8,
}

impl SetId {
    pub fn parse(text: &str) -> Option<SetId> {
        SETS.iter()
            .map(|set| set.id)
            .find(|id| id.to_string() == text)
    }
}

impl fmt::Display for SetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let firmware = match self.firmware {
            Firmware::ArduPilot => "ardupilot",
            Firmware::Px4 => "px4",
        };
        write!(f, "{firmware}-{}.{}", self.major, self.minor)
    }
}

/// How well the chosen set fits the vehicle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MetadataSupport {
    /// The set is the vehicle's own series.
    Supported,
    /// No set for the vehicle's series. The nearest older one is used, or the oldest when every
    /// set is newer: an older set never shows a setting the vehicle lacks.
    Unverified,
    /// The vehicle has not said its version. The newest set is used.
    UnknownVersion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    pub set: SetId,
    pub support: MetadataSupport,
}

/// The set that describes a vehicle with this firmware and AUTOPILOT_VERSION.
pub fn choose(firmware: Firmware, version: Option<FirmwareVersion>) -> Choice {
    let mut ids = SETS
        .iter()
        .map(|set| set.id)
        .filter(|id| id.firmware == firmware);
    let oldest = ids.next().expect("every firmware has a set");
    let Some(version) = version else {
        let newest = ids.next_back().unwrap_or(oldest);
        return Choice {
            set: newest,
            support: MetadataSupport::UnknownVersion,
        };
    };
    let series = (version.major, version.minor);
    let below = SETS
        .iter()
        .map(|set| set.id)
        .rfind(|id| id.firmware == firmware && (id.major, id.minor) <= series);
    match below {
        Some(id) if (id.major, id.minor) == series => Choice {
            set: id,
            support: MetadataSupport::Supported,
        },
        Some(id) => Choice {
            set: id,
            support: MetadataSupport::Unverified,
        },
        None => Choice {
            set: oldest,
            support: MetadataSupport::Unverified,
        },
    }
}

/// The set, parsed on first use.
pub fn set(id: SetId) -> &'static ParamMetadataSet {
    let index = SETS
        .iter()
        .position(|set| set.id == id)
        .expect("a SetId names an embedded set");
    static PARSED: [OnceLock<ParamMetadataSet>; SETS.len()] =
        [const { OnceLock::new() }; SETS.len()];
    PARSED[index].get_or_init(|| decode(SETS[index].compressed))
}

fn decode(compressed: &[u8]) -> ParamMetadataSet {
    let json = zstd::decode_all(compressed).expect("embedded metadata is one zstd frame");
    serde_json::from_slice(&json).expect("embedded metadata matches ParamMetadataSet")
}

struct Embedded {
    id: SetId,
    compressed: &'static [u8],
}

macro_rules! embedded {
    ($firmware:ident, $major:literal, $minor:literal, $file:literal) => {
        Embedded {
            id: SetId {
                firmware: Firmware::$firmware,
                major: $major,
                minor: $minor,
            },
            compressed: include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/assets/param-metadata/",
                $file,
                ".json.zst"
            )),
        }
    };
}

/// Oldest first within each firmware.
const SETS: [Embedded; 7] = [
    embedded!(ArduPilot, 4, 5, "ardupilot-4.5"),
    embedded!(ArduPilot, 4, 6, "ardupilot-4.6"),
    embedded!(ArduPilot, 4, 7, "ardupilot-4.7"),
    embedded!(Px4, 1, 14, "px4-1.14"),
    embedded!(Px4, 1, 15, "px4-1.15"),
    embedded!(Px4, 1, 16, "px4-1.16"),
    embedded!(Px4, 1, 17, "px4-1.17"),
];

/// Every embedded set, oldest first within each firmware.
pub fn set_ids() -> impl Iterator<Item = SetId> {
    SETS.iter().map(|set| set.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(major: u8, minor: u8, patch: u8) -> Option<FirmwareVersion> {
        Some(FirmwareVersion {
            major,
            minor,
            patch,
        })
    }

    fn chosen(firmware: Firmware, version: Option<FirmwareVersion>) -> (String, MetadataSupport) {
        let choice = choose(firmware, version);
        (choice.set.to_string(), choice.support)
    }

    #[test]
    fn metadata_embedded_size_under_2mib() {
        let total: usize = SETS.iter().map(|set| set.compressed.len()).sum();
        assert!(total < 2 * 1024 * 1024, "{total} bytes embedded");
    }

    #[test]
    fn every_embedded_set_parses_and_names_itself() {
        for id in set_ids() {
            let set = set(id);
            assert_eq!(set.set, id.to_string());
            assert!(
                set.parameters.len() > 1000,
                "{id}: {}",
                set.parameters.len()
            );
            assert_eq!(SetId::parse(&set.set), Some(id));
        }
    }

    #[test]
    fn a_vehicle_gets_its_own_series_or_the_nearest_older_one() {
        use Firmware::{ArduPilot, Px4};
        let cases = [
            (
                ArduPilot,
                version(4, 5, 7),
                "ardupilot-4.5",
                MetadataSupport::Supported,
            ),
            (
                ArduPilot,
                version(4, 7, 0),
                "ardupilot-4.7",
                MetadataSupport::Supported,
            ),
            (
                ArduPilot,
                version(4, 8, 1),
                "ardupilot-4.7",
                MetadataSupport::Unverified,
            ),
            (
                ArduPilot,
                version(4, 4, 4),
                "ardupilot-4.5",
                MetadataSupport::Unverified,
            ),
            (
                ArduPilot,
                None,
                "ardupilot-4.7",
                MetadataSupport::UnknownVersion,
            ),
            (
                Px4,
                version(1, 15, 2),
                "px4-1.15",
                MetadataSupport::Supported,
            ),
            (
                Px4,
                version(1, 18, 0),
                "px4-1.17",
                MetadataSupport::Unverified,
            ),
            (
                Px4,
                version(1, 13, 3),
                "px4-1.14",
                MetadataSupport::Unverified,
            ),
            (Px4, None, "px4-1.17", MetadataSupport::UnknownVersion),
        ];
        for (firmware, version, set, support) in cases {
            assert_eq!(
                chosen(firmware, version),
                (set.to_owned(), support),
                "{firmware:?} {version:?}"
            );
        }
    }

    #[test]
    fn descriptions_keep_ranges_value_names_and_plain_text() {
        let set = set(SetId::parse("px4-1.15").unwrap());
        let emergency = &set.parameters["ADSB_EMERGC"];
        assert_eq!((emergency.min, emergency.max), (Some(0.0), Some(6.0)));
        assert_eq!(
            emergency.values.first().map(|v| v.name.as_str()),
            Some("NoEmergency")
        );
        let callsign = &set.parameters["ADSB_CALLSIGN_1"];
        let description = callsign.description.as_deref().unwrap();
        assert!(description.contains("\"PX4 \""), "{description}");
        assert!(!description.contains("&quot;"), "{description}");
        let values: Vec<f64> = set.parameters["ADSB_EMIT_TYPE"]
            .values
            .iter()
            .map(|v| v.value)
            .collect();
        assert!(values.is_sorted(), "{values:?}");
    }
}
