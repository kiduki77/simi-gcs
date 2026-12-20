//! The V-World layers the GCS keeps, one constant table. Layer IDs are from the V-World developer
//! centre's 2D data list (checked 2026-12-09, spec MIS-36).

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ToSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum LayerKind {
    /// A route inside one is refused without an approval number (spec appendix C-6).
    AirspaceBlocking,
    /// Shown and recorded, never refused.
    AirspaceAdvisory,
    Building,
    Road,
}

/// Property names whose meaning is known. `None` until a real V-World response showed the key;
/// until then readers keep the raw properties and use none of these meanings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownProperties {
    /// The zone's label, such as `RK P73A`, for airspace layers.
    pub zone_name: Option<&'static str>,
    /// The zone's lower altitude limit label, such as `GND`, for airspace layers.
    pub lower_limit: Option<&'static str>,
    /// The zone's upper altitude limit label, such as `UNL`, for airspace layers.
    pub upper_limit: Option<&'static str>,
    /// Building height in metres. `0` means unknown, never 0 m.
    pub height_m: Option<&'static str>,
    /// Building floors above ground.
    pub floors: Option<&'static str>,
}

const UNCONFIRMED: KnownProperties = KnownProperties {
    zone_name: None,
    lower_limit: None,
    upper_limit: None,
    height_m: None,
    floors: None,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VworldLayer {
    /// The `data` parameter of `GetFeature`.
    pub id: &'static str,
    pub name: &'static str,
    pub kind: LayerKind,
    pub properties: KnownProperties,
    /// A live V-World answer showed this ID exists. Until then a blocking layer that answers
    /// `NOT_FOUND` everywhere is not kept. Within a fetch, any `OK` answer, even one with `total`
    /// 0, also counts as proof, which assumes V-World never answers `OK` for an unknown ID.
    pub id_confirmed: bool,
}

const fn layer(id: &'static str, name: &'static str, kind: LayerKind) -> VworldLayer {
    VworldLayer {
        id,
        name,
        kind,
        properties: UNCONFIRMED,
        id_confirmed: true,
    }
}

/// An airspace layer whose label and limit property names a live answer showed (2026-12-09).
const fn zone_layer(
    id: &'static str,
    name: &'static str,
    zone_name: &'static str,
    limits: Option<(&'static str, &'static str)>,
) -> VworldLayer {
    let (lower_limit, upper_limit) = match limits {
        Some((lower, upper)) => (Some(lower), Some(upper)),
        None => (None, None),
    };
    VworldLayer {
        properties: KnownProperties {
            zone_name: Some(zone_name),
            lower_limit,
            upper_limit,
            ..UNCONFIRMED
        },
        ..layer(id, name, LayerKind::AirspaceBlocking)
    }
}

/// A building layer whose height and floor property names a live answer showed (2026-12-09).
const fn building_layer(
    id: &'static str,
    name: &'static str,
    height_m: Option<&'static str>,
    floors: &'static str,
) -> VworldLayer {
    VworldLayer {
        properties: KnownProperties {
            height_m,
            floors: Some(floors),
            ..UNCONFIRMED
        },
        ..layer(id, name, LayerKind::Building)
    }
}

/// Every ID here answered a live probe on 2026-12-09 with features or `NOT_FOUND`. V-World
/// answers a valid ID with nothing in the box `NOT_FOUND` and an unknown ID `ERROR`
/// `INVALID_RANGE`, so `NOT_FOUND` for these IDs means the box is empty.
pub const LAYERS: [VworldLayer; 15] = [
    zone_layer(
        "LT_C_AISPRHC",
        "비행금지구역",
        "prh_lbl_1",
        Some(("prh_lbl_3", "prh_lbl_2")),
    ),
    zone_layer(
        "LT_C_AISRESC",
        "비행제한구역",
        "res_lbl_1",
        Some(("res_lbl_3", "res_lbl_2")),
    ),
    zone_layer("LT_C_AISCTRC", "관제권", "ctr_lbl_1", None),
    layer("LT_C_AISDNGC", "위험구역", LayerKind::AirspaceBlocking),
    layer("LT_C_AISALTC", "경계구역", LayerKind::AirspaceAdvisory),
    layer(
        "LT_C_AISUAC",
        "(UA)초경량비행장치공역",
        LayerKind::AirspaceAdvisory,
    ),
    layer(
        "LT_C_AISATZC",
        "비행장교통구역",
        LayerKind::AirspaceAdvisory,
    ),
    layer("LT_C_AISMOAC", "군작전구역", LayerKind::AirspaceAdvisory),
    layer(
        "LT_C_AISPCA",
        "비행금지구역 사전협의구역",
        LayerKind::AirspaceAdvisory,
    ),
    layer(
        "LT_C_AISFLDC",
        "경량항공기이착륙장",
        LayerKind::AirspaceAdvisory,
    ),
    layer("LT_P_AISHCSTRIP", "헬기장", LayerKind::AirspaceAdvisory),
    building_layer("LT_C_SPBD", "도로명주소 건물", None, "gro_flo_co"),
    building_layer("LT_C_BLDGINFO", "건축물정보", Some("height"), "grnd_flr"),
    layer("LT_C_UPISUQ151", "도시계획 도로", LayerKind::Road),
    layer("LT_L_MOCTLINK", "교통 링크", LayerKind::Road),
];

/// The layers of `kind`, in table order.
pub fn layers_of(kind: LayerKind) -> impl Iterator<Item = &'static VworldLayer> {
    LAYERS.iter().filter(move |layer| layer.kind == kind)
}
