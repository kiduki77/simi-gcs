//! A rehearsal (MIS-44, Studio S3-09): the GCS hands its paired Studio one lane of a saved plan as
//! the vehicle would get it, and Studio flies it in simulation and reports what happened.
//!
//! The GCS calls Studio, not the other way round: [`REHEARSALS_PATH`] on the TLS listener Studio
//! announced at pairing, with the GCS identity certificate as the client certificate and the
//! Studio certificate pinned. [`client::RehearsalClient`](crate::client::RehearsalClient)
//! implements [`RehearsalPort`] over a transport the GCS supplies.
//!
//! Studio answers `start` with any 2xx, `progress` with 200 and a [`RehearsalProgress`], and a
//! refusal with the error envelope `{code, status, params}`.

use design_api::VehicleDesignRef;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use world_api::manifest::GeoPoint;

use crate::BoxFuture;

/// `POST` starts a rehearsal; `GET {REHEARSALS_PATH}/{id}` reads its progress.
pub const REHEARSALS_PATH: &str = "/api/studio/v1/rehearsals";

/// 32 lowercase hex digits, 128 random bits. Studio's idempotency key: a `start` sent again with
/// the same id answers the rehearsal it began.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(transparent)]
pub struct RehearsalId(String);

impl RehearsalId {
    /// `None` unless `text` is 32 lowercase hex digits.
    pub fn parse(text: &str) -> Option<RehearsalId> {
        let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        (text.len() == 32 && text.bytes().all(hex)).then(|| RehearsalId(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// `POST` [`REHEARSALS_PATH`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RehearsalRequest {
    pub id: RehearsalId,
    /// The MISSION_ITEM_INT items the upload would send, in their order.
    pub wire_items: Vec<RehearsalItem>,
    pub safety: SafetyProfile,
    pub firmware: RehearsalFirmware,
    pub design_ref: VehicleDesignRef,
    pub world: WorldRef,
    pub home: RehearsalHome,
    /// Every fence the plan check applies: the plan's named fences and the fences for every
    /// vehicle.
    pub fences: Vec<RehearsalFence>,
    /// The airspace zones in the path's box. Never a truncated list.
    pub airspace_zones: Vec<RehearsalZone>,
    #[serde(default)]
    pub wind: Option<WindA1>,
}

/// One MISSION_ITEM_INT, as the upload record keeps it. A parameter that is not a number (NaN,
/// "leave as is") is `null`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RehearsalItem {
    pub seq: u32,
    pub frame: u32,
    pub command: u32,
    pub current: u8,
    pub autocontinue: u8,
    pub param1: Option<f64>,
    pub param2: Option<f64>,
    pub param3: Option<f64>,
    pub param4: Option<f64>,
    pub x: i32,
    pub y: i32,
    pub z: Option<f64>,
}

/// Every value the upload's safety push leaves on the vehicle, unchanged rows included.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SafetyProfile {
    pub params: Vec<RehearsalParam>,
    pub rally: Vec<RehearsalRally>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RehearsalParam {
    pub name: String,
    pub value: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RehearsalRally {
    pub at: GeoPoint,
    /// Above home.
    pub alt_m: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RehearsalFirmware {
    pub family: FirmwareFamily,
    /// `"4.6.3"`.
    pub version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FirmwareFamily {
    Ardupilot,
    Px4,
}

/// The world Studio flies in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorldRef {
    /// An imported world package whose extent holds the path.
    Package { id: String },
    /// Studio's public base data over this extent.
    PublicBase { extent: Vec<GeoPoint> },
}

/// The vehicle's own HOME_POSITION, as the upload judged it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RehearsalHome {
    pub position: GeoPoint,
    /// The terrain under home, above sea level.
    pub ground_amsl_m: f64,
    /// What the vehicle reported.
    pub reported_amsl_m: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RehearsalFence {
    pub name: String,
    pub kind: FenceKind,
    /// The upload would put this fence on the vehicle. Studio loads only these into the SITL.
    pub onboard: bool,
    pub polygon: Vec<GeoPoint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FenceKind {
    KeepIn,
    KeepOut,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RehearsalZone {
    /// The V-World feature id. A hit names it.
    pub id: String,
    /// The V-World layer, such as `LT_C_AISPRHC`.
    pub layer: String,
    #[serde(default)]
    pub name: Option<String>,
    /// Crossing it needs an approval number.
    pub blocking: bool,
    pub polygon: Vec<GeoPoint>,
    pub lower: ZoneBound,
    pub upper: ZoneBound,
}

/// A zone's floor or ceiling as its layer labels it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "ref", rename_all = "snake_case", deny_unknown_fields)]
pub enum ZoneBound {
    // A struct variant: serde ignores `deny_unknown_fields` on a unit variant of a tagged enum.
    Ground {},
    Unlimited {},
    Amsl { m: f64 },
    Agl { m: f64 },
    FlightLevel { level: u16 },
    Unknown { label: Option<String> },
}

/// The wind of spec appendix A1.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct WindA1 {
    /// 0 to 30.
    pub mean_speed_mps: f64,
    /// 0 to under 360, where the wind comes from.
    pub from_deg: f64,
    /// 1 to 100.
    pub ref_height_m: f64,
}

/// `GET {REHEARSALS_PATH}/{id}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum RehearsalProgress {
    // A struct variant: serde ignores `deny_unknown_fields` on a unit variant of a tagged enum.
    Queued {},
    Running { elapsed_s: f64 },
    Finished { result: RehearsalResult },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct RehearsalResult {
    pub outcome: RehearsalOutcome,
    pub min_terrain_clearance_m: f64,
    /// `null` when the world has no structures.
    #[serde(default)]
    pub min_structure_clearance_m: Option<f64>,
    pub fence_breaches: Vec<FenceBreach>,
    pub airspace_hits: Vec<ZoneHit>,
    /// 0 to 100. `null` when the vehicle did not land.
    #[serde(default)]
    pub landing_battery_pct: Option<f64>,
    pub duration_s: f64,
    pub run_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RehearsalOutcome {
    // A struct variant: serde ignores `deny_unknown_fields` on a unit variant of a tagged enum.
    Completed {},
    Failed { event: SimEvent },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SimEvent {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = RehearsalFenceBreach)]
pub struct FenceBreach {
    /// A [`RehearsalFence::name`] the request carried.
    pub fence: String,
    pub at: GeoPoint,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = RehearsalZoneHit)]
pub struct ZoneHit {
    /// A [`RehearsalZone::id`] the request carried.
    pub zone: String,
    pub at: GeoPoint,
}

/// Why an exchange with Studio gave no usable answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RehearsalError {
    /// No answer came.
    Unreachable,
    /// The listener presented a certificate other than the pinned one. Nothing was sent.
    PeerMismatch,
    /// Studio answered with its error envelope.
    Refused { status: u16, code: String },
    /// The answer was not what the operation returns.
    BadResponse,
}

/// The paired Studio's rehearsal operations.
pub trait RehearsalPort: Send + Sync {
    fn start<'a>(
        &'a self,
        request: &'a RehearsalRequest,
    ) -> BoxFuture<'a, Result<(), RehearsalError>>;

    fn progress<'a>(
        &'a self,
        id: &'a RehearsalId,
    ) -> BoxFuture<'a, Result<RehearsalProgress, RehearsalError>>;
}

#[cfg(test)]
mod tests {
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};

    use super::{RehearsalOutcome, RehearsalProgress, ZoneBound};

    fn strict<T: DeserializeOwned + std::fmt::Debug>(bare: Value, extra: &str) {
        serde_json::from_value::<T>(bare.clone()).unwrap_or_else(|e| panic!("{bare}: {e}"));
        let mut added = bare.clone();
        added[extra] = json!(true);
        let parsed = serde_json::from_value::<T>(added.clone());
        assert!(parsed.is_err(), "{added} parsed as {parsed:?}");
    }

    #[test]
    fn field_less_variants_refuse_unknown_fields() {
        strict::<RehearsalOutcome>(json!({ "kind": "completed" }), "aborted_midway");
        strict::<RehearsalProgress>(json!({ "state": "queued" }), "position");
        strict::<ZoneBound>(json!({ "ref": "ground" }), "m");
        strict::<ZoneBound>(json!({ "ref": "unlimited" }), "m");
    }

    #[test]
    fn field_less_variants_keep_their_wire_shape() {
        let wire = [
            (
                serde_json::to_value(RehearsalOutcome::Completed {}),
                json!({ "kind": "completed" }),
            ),
            (
                serde_json::to_value(RehearsalProgress::Queued {}),
                json!({ "state": "queued" }),
            ),
            (
                serde_json::to_value(ZoneBound::Ground {}),
                json!({ "ref": "ground" }),
            ),
            (
                serde_json::to_value(ZoneBound::Unlimited {}),
                json!({ "ref": "unlimited" }),
            ),
        ];
        for (sent, expected) in wire {
            assert_eq!(sent.unwrap(), expected);
        }
    }
}
