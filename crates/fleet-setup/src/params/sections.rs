//! The setup tabs' parameter groups (spec FLT-29). Each item lists candidate names per firmware
//! in priority order, because releases rename parameters (`GPS1_TYPE` was `GPS_TYPE`). A vehicle
//! gets the first candidate it has; items it has none of, and groups left empty, are dropped.
//! `assets/setup-sections.json` is written by `tools/export_setup_sections.py` from the old GCS.

use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use simi_mavlink::Firmware;
use utoipa::ToSchema;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SetupSection {
    pub key: String,
    pub groups: Vec<SetupGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SetupGroup {
    pub key: String,
    pub items: Vec<SetupItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct SetupItem {
    pub key: String,
    /// The vehicle's parameter for this item.
    pub param: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    sections: Vec<SectionDef>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SectionDef {
    key: String,
    groups: Vec<GroupDef>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GroupDef {
    key: String,
    items: Vec<ItemDef>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ItemDef {
    key: String,
    ardupilot: Vec<String>,
    px4: Vec<String>,
}

fn catalog() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/setup-sections.json"
        )))
        .expect("the embedded setup catalog parses")
    })
}

/// The sections a vehicle with this firmware and these parameters shows.
pub fn resolve(firmware: Firmware, has: impl Fn(&str) -> bool) -> Vec<SetupSection> {
    let resolve_group = |group: &GroupDef| {
        let items: Vec<SetupItem> = group
            .items
            .iter()
            .filter_map(|item| {
                let candidates = match firmware {
                    Firmware::ArduPilot => &item.ardupilot,
                    Firmware::Px4 => &item.px4,
                };
                let param = candidates.iter().find(|name| has(name))?;
                Some(SetupItem {
                    key: item.key.clone(),
                    param: param.clone(),
                })
            })
            .collect();
        (!items.is_empty()).then(|| SetupGroup {
            key: group.key.clone(),
            items,
        })
    };
    catalog()
        .sections
        .iter()
        .filter_map(|section| {
            let groups: Vec<SetupGroup> = section.groups.iter().filter_map(resolve_group).collect();
            (!groups.is_empty()).then(|| SetupSection {
                key: section.key.clone(),
                groups,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(sections: &[SetupSection]) -> Vec<(String, String, String)> {
        sections
            .iter()
            .flat_map(|section| {
                section.groups.iter().flat_map(move |group| {
                    group.items.iter().map(move |item| {
                        (section.key.clone(), group.key.clone(), item.param.clone())
                    })
                })
            })
            .collect()
    }

    #[test]
    fn an_item_takes_the_first_candidate_the_vehicle_has() {
        let has = |name: &str| ["GPS_TYPE", "GPS1_TYPE", "FENCE_ENABLE"].contains(&name);
        let sections = resolve(Firmware::ArduPilot, has);
        assert_eq!(
            keys(&sections),
            [
                ("sensors".into(), "gps".into(), "GPS1_TYPE".into()),
                ("safety".into(), "fence".into(), "FENCE_ENABLE".into()),
            ]
        );
        let older = resolve(Firmware::ArduPilot, |name| name == "GPS_TYPE");
        assert_eq!(older[0].groups[0].items[0].param, "GPS_TYPE");
    }

    #[test]
    fn candidates_come_from_the_vehicles_firmware() {
        let sections = resolve(Firmware::Px4, |name| {
            ["GPS_1_CONFIG", "GPS_TYPE", "COM_ARM_WO_GPS"].contains(&name)
        });
        assert_eq!(
            keys(&sections),
            [
                ("sensors".into(), "gps".into(), "GPS_1_CONFIG".into()),
                ("safety".into(), "arming".into(), "COM_ARM_WO_GPS".into()),
            ]
        );
    }

    #[test]
    fn a_vehicle_with_none_of_the_names_gets_no_sections() {
        assert!(resolve(Firmware::ArduPilot, |_| false).is_empty());
    }
}
