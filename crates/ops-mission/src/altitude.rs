//! The mission altitude limit (spec appendix C-9, plan decision 27): every point, leg sample and
//! straight return of a flown mission judged by its height above the ground, and the upload
//! policy that passes a mission above the limit only with an approval number.

use axum::http::StatusCode;
use ops_api::{AglLimit, Permit};
use serde_json::{Map, Value};
use simi_http::{Actor, DomainError, Params};
use simi_store::rusqlite::{self, Transaction};

use crate::plan::PlanPoint;
use crate::safety::EffectiveSafety;
use crate::terrain::Terrain;
use crate::terrain_follow::Followed;
use crate::validate::PlanIssue;

/// The limit one upload is judged by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AltitudePolicy {
    pub limit: AglLimit,
}

/// What the check found.
#[derive(Debug, Clone, PartialEq)]
pub struct AltitudeVerdict {
    pub limit: AglLimit,
    /// The highest height above the ground anywhere judged.
    pub max_agl_m: f64,
    /// One `AboveAltitudeLimit` per step and return target, the highest.
    pub issues: Vec<PlanIssue>,
}

/// What upload keeps of the altitude judgement for one vehicle.
#[derive(Debug, Clone, PartialEq)]
pub struct AltitudeRecord {
    pub sysid: u8,
    pub actor: Actor,
    pub max_agl_m: f64,
    pub limit_m: AglLimit,
    /// Given and needed: the mission is above the limit.
    pub permit: Option<Permit>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AltitudeRefusal {
    /// The highest point above the limit, and no permit was given.
    AboveLimit {
        point: PlanPoint,
        agl_m: f64,
        limit_m: AglLimit,
    },
    /// The ground under a judged point is unknown: the first such point in path order.
    TerrainUnknown {
        reason: String,
        point: PlanPoint,
        /// The return target, when the point starts a straight return.
        target: Option<String>,
        extra: Map<String, Value>,
    },
}

impl AltitudePolicy {
    /// Judges `followed` and every straight return `effective` allows. `default_loiter_radius_m`
    /// is the radius a loiter of radius 0 circles at, `None` when not read.
    pub async fn judge(
        &self,
        followed: &Followed,
        effective: &EffectiveSafety,
        default_loiter_radius_m: Option<f64>,
        terrain: &Terrain,
    ) -> Result<AltitudeVerdict, AltitudeRefusal> {
        let _ = (followed, effective, default_loiter_radius_m, terrain);
        todo!("G4-36: judge the heights above the ground")
    }

    /// Lets the upload go on, or refuses it. A mission above the limit needs `permit`.
    pub fn decide(
        &self,
        verdict: &AltitudeVerdict,
        permit: Option<&Permit>,
        actor: &Actor,
        sysid: u8,
    ) -> Result<AltitudeRecord, AltitudeRefusal> {
        let _ = (verdict, permit, actor, sysid);
        todo!("G4-36: the altitude upload policy")
    }
}

impl AltitudeRecord {
    /// The record as the upload record and the audit row keep it.
    pub fn to_json(&self) -> Value {
        todo!("G4-36: the altitude record")
    }

    /// Writes the override audit row in the upload's transaction when a permit let it through.
    pub fn audit(&self, tx: &Transaction<'_>) -> rusqlite::Result<()> {
        let _ = tx;
        todo!("G4-36: audit an altitude override")
    }
}

impl DomainError for AltitudeRefusal {
    fn code(&self) -> &'static str {
        todo!("G4-36: altitude refusal code")
    }

    fn status(&self) -> StatusCode {
        todo!("G4-36: altitude refusal status")
    }

    fn params(&self) -> Params {
        todo!("G4-36: altitude refusal params")
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}
