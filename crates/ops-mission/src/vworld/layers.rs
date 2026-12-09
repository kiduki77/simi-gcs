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
    /// The zone's upper altitude limit, for airspace layers.
    pub upper_limit: Option<&'static str>,
    /// Building height in metres.
    pub height_m: Option<&'static str>,
    /// Building floors above ground.
    pub floors: Option<&'static str>,
}

const UNCONFIRMED: KnownProperties = KnownProperties {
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

/// Every ID here answered a live probe on 2026-12-09 with features or `NOT_FOUND`. V-World
/// answers a valid ID with nothing in the box `NOT_FOUND` and an unknown ID `ERROR`
/// `INVALID_RANGE`, so `NOT_FOUND` for these IDs means the box is empty.
pub const LAYERS: [VworldLayer; 15] = [
    layer("LT_C_AISPRHC", "비행금지구역", LayerKind::AirspaceBlocking),
    layer("LT_C_AISRESC", "비행제한구역", LayerKind::AirspaceBlocking),
    layer("LT_C_AISCTRC", "관제권", LayerKind::AirspaceBlocking),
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
    layer("LT_C_SPBD", "도로명주소 건물", LayerKind::Building),
    layer("LT_C_BLDGINFO", "건축물정보", LayerKind::Building),
    layer("LT_C_UPISUQ151", "도시계획 도로", LayerKind::Road),
    layer("LT_L_MOCTLINK", "교통 링크", LayerKind::Road),
];

/// The layers of `kind`, in table order.
pub fn layers_of(kind: LayerKind) -> impl Iterator<Item = &'static VworldLayer> {
    LAYERS.iter().filter(move |layer| layer.kind == kind)
}
