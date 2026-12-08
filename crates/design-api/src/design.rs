//! The design itself and the rules a design must keep, whoever wrote it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;

use catalog_api::{PartEntry, PartKind, PartRef};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use utoipa::ToSchema;

use crate::file::DesignProblem;
use crate::{DesignId, StationId};

pub const MAX_DESIGN_NAME_CHARS: usize = 100;
pub const MAX_PARTS: usize = 64;
pub const MAX_STATIONS: usize = 16;
const MAX_VALUE_NAME_CHARS: usize = 64;
const MAX_VERSION_CHARS: usize = 64;
/// The evidence grades a Studio spec value carries, weakest first.
const BASES: [&str; 4] = ["estimated", "datasheet", "log_calibrated", "test_verified"];

/// One revision of one vehicle design. Lengths are metres, masses kilograms, angles radians,
/// and positions are in the body frame from the frame's geometric centre: forward, right, down.
/// A value the design does not know is `None`; nothing is filled with a default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VehicleDesign {
    pub id: DesignId,
    /// Counts from 1. A new spec revision is a new design.
    pub revision: u32,
    /// What screens call it.
    pub name: String,
    pub airframe: Airframe,
    pub summary: DesignSummary,
    /// The bill of materials, each part revision once.
    pub parts: Vec<BomLine>,
    /// In the firmware's motor order. As many as the airframe has motors.
    pub rotors: Vec<Rotor>,
    /// A battery line of `parts`.
    pub battery: Option<PartRef>,
    /// Where payloads mount. A vehicle linked to this design offers these stations.
    pub stations: Vec<Station>,
    /// Parameter values the design expects the flight controller to hold.
    pub params: ParamBaseline,
    /// Studio's spec values as `{ value, basis }` by name, where `basis` is one of
    /// `estimated`, `datasheet`, `log_calibrated`, `test_verified`. Open, like a part's items.
    pub values: Map<String, Value>,
    /// The air the summary was computed for.
    pub environment_baseline: Environment,
    /// The code that computed the design.
    pub code: CodeVersion,
    /// The digest of the catalog the parts came from, 64 lowercase hex digits.
    pub catalog: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "class", rename_all = "snake_case")]
pub enum Airframe {
    Multicopter { layout: MultirotorLayout },
}

/// PX4's reference airframes: quad 4001, hexa 6001, octo 8001.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MultirotorLayout {
    QuadX,
    HexaX,
    OctoX,
}

impl Airframe {
    pub fn rotor_count(self) -> usize {
        match self {
            Airframe::Multicopter { layout } => match layout {
                MultirotorLayout::QuadX => 4,
                MultirotorLayout::HexaX => 6,
                MultirotorLayout::OctoX => 8,
            },
        }
    }
}

/// What the design computed for the whole vehicle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesignSummary {
    /// Everything that flies, battery and payload included.
    pub takeoff_mass_kg: f64,
    pub center_of_mass: Option<BodyPosition>,
    /// About the centre of mass.
    pub inertia_kg_m2: Option<Inertia>,
    /// Battery current in a hover at takeoff mass.
    pub hover_current_a: Option<f64>,
    /// Hover time on a full battery.
    pub hover_flight_time_s: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BodyPosition {
    pub forward_m: f64,
    pub right_m: f64,
    pub down_m: f64,
}

/// The inertia tensor on the forward, right, down axes. Products of inertia are
/// `-Σ m·a·b` and may be negative.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inertia {
    pub xx: f64,
    pub yy: f64,
    pub zz: f64,
    pub xy: f64,
    pub xz: f64,
    pub yz: f64,
}

/// One part revision, the values it had when the design was made, and how many the vehicle
/// carries. `part.revision` counts in the writer's catalog; the copy is what the design
/// means, so a reader whose catalog numbers revisions differently still has the values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BomLine {
    pub part: PartRef,
    pub entry: PartEntry,
    pub quantity: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rotor {
    pub position: BodyPosition,
    pub spin: Spin,
    /// A motor line of `parts`.
    pub motor: Option<PartRef>,
    /// A propeller line of `parts`.
    pub propeller: Option<PartRef>,
    /// Thrust = constant x rotor speed squared.
    pub thrust_constant_n_s2_per_rad2: Option<f64>,
    /// Drag torque / thrust.
    pub moment_constant_m: Option<f64>,
    pub max_rotor_speed_rad_s: Option<f64>,
    pub time_constant_up_s: Option<f64>,
    pub time_constant_down_s: Option<f64>,
    /// This rotor's share of a hover at takeoff mass.
    pub hover: Option<OperatingPoint>,
}

/// Seen from above.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Spin {
    Clockwise,
    CounterClockwise,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingPoint {
    pub thrust_n: f64,
    pub current_a: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Station {
    pub id: StationId,
    /// What screens call it.
    pub label: String,
    pub position: BodyPosition,
    /// The payload the design puts here: a camera, gimbal, gimbal camera, or misc payload
    /// line of `parts`.
    pub part: Option<PartRef>,
}

/// Values by parameter name for each firmware. A firmware the design has no values for has
/// an empty map.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParamBaseline {
    pub px4: BTreeMap<ParamName, f64>,
    pub ardupilot: BTreeMap<ParamName, f64>,
}

/// A MAVLink parameter id: 1 to 16 characters of `A-Z`, `0-9`, and `_`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ParamName(String);

impl ParamName {
    pub const MAX_CHARS: usize = 16;

    pub fn parse(text: &str) -> Option<ParamName> {
        let valid = (1..=Self::MAX_CHARS).contains(&text.len())
            && text
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        valid.then(|| ParamName(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ParamName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for ParamName {
    type Error = String;

    fn try_from(text: String) -> Result<ParamName, String> {
        ParamName::parse(&text).ok_or_else(|| format!("{text:?} is not a MAVLink parameter id"))
    }
}

impl From<ParamName> for String {
    fn from(name: ParamName) -> String {
        name.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Environment {
    pub air_density_kg_m3: f64,
    pub temperature_k: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodeVersion {
    pub crate_version: String,
    /// 40 lowercase hex digits.
    pub git_sha: String,
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

fn label_ok(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.chars().count() <= max && !text.chars().any(char::is_control)
}

impl VehicleDesign {
    /// Every rule `FORMAT.md` lists under 설계, in that order.
    pub fn check(&self) -> Result<(), DesignProblem> {
        if self.revision == 0 {
            return Err(DesignProblem::Revision);
        }
        if !label_ok(&self.name, MAX_DESIGN_NAME_CHARS) {
            return Err(DesignProblem::Name);
        }
        self.check_summary()?;
        let kinds = self.check_parts()?;
        let line_of = |part: &PartRef, allowed: &[PartKind]| match kinds.get(part) {
            None => Err(DesignProblem::PartMissing(part.clone())),
            Some(kind) if !allowed.contains(kind) => Err(DesignProblem::PartKind(part.clone())),
            Some(_) => Ok(()),
        };
        let expected = self.airframe.rotor_count();
        if self.rotors.len() != expected {
            return Err(DesignProblem::RotorCount {
                expected,
                found: self.rotors.len(),
            });
        }
        for (index, rotor) in self.rotors.iter().enumerate() {
            if let Some(motor) = &rotor.motor {
                line_of(motor, &[PartKind::Motor])?;
            }
            if let Some(propeller) = &rotor.propeller {
                line_of(propeller, &[PartKind::Propeller])?;
            }
            if !rotor_values_ok(rotor) {
                return Err(DesignProblem::Rotor(index));
            }
        }
        if let Some(battery) = &self.battery {
            line_of(battery, &[PartKind::Battery])?;
        }
        if self.stations.len() > MAX_STATIONS {
            return Err(DesignProblem::TooManyStations);
        }
        let mut stations = BTreeSet::new();
        for station in &self.stations {
            if !stations.insert(&station.id) {
                return Err(DesignProblem::StationDuplicate(station.id.clone()));
            }
            if !label_ok(&station.label, MAX_DESIGN_NAME_CHARS) {
                return Err(DesignProblem::StationLabel(station.id.clone()));
            }
            if let Some(part) = &station.part {
                line_of(
                    part,
                    &[
                        PartKind::Camera,
                        PartKind::Gimbal,
                        PartKind::GimbalCamera,
                        PartKind::MiscPayload,
                    ],
                )?;
            }
        }
        for (name, item) in &self.values {
            let basis_ok = item
                .get("basis")
                .and_then(Value::as_str)
                .is_some_and(|basis| BASES.contains(&basis));
            let name_ok = !name.is_empty() && name.chars().count() <= MAX_VALUE_NAME_CHARS;
            if !name_ok || !basis_ok || item.get("value").is_none() {
                return Err(DesignProblem::Value(name.clone()));
            }
        }
        let air = &self.environment_baseline;
        if !positive(air.air_density_kg_m3) || !positive(air.temperature_k) {
            return Err(DesignProblem::Environment);
        }
        let version = &self.code.crate_version;
        if !label_ok(version, MAX_VERSION_CHARS) || !is_hex(&self.code.git_sha, 40) {
            return Err(DesignProblem::Code);
        }
        if self
            .catalog
            .as_deref()
            .is_some_and(|hash| !is_hex(hash, 64))
        {
            return Err(DesignProblem::Catalog);
        }
        Ok(())
    }

    fn check_summary(&self) -> Result<(), DesignProblem> {
        let summary = &self.summary;
        let optional_positive = [summary.hover_current_a, summary.hover_flight_time_s];
        let ok = positive(summary.takeoff_mass_kg)
            && summary.takeoff_mass_kg <= 1000.0
            && optional_positive.into_iter().flatten().all(positive)
            && summary.inertia_kg_m2.is_none_or(|inertia| {
                [inertia.xx, inertia.yy, inertia.zz]
                    .into_iter()
                    .all(positive)
            });
        if ok {
            Ok(())
        } else {
            Err(DesignProblem::Summary)
        }
    }

    /// The kind of every part line, by part.
    fn check_parts(&self) -> Result<HashMap<PartRef, PartKind>, DesignProblem> {
        if self.parts.len() > MAX_PARTS {
            return Err(DesignProblem::TooManyParts);
        }
        let mut kinds = HashMap::new();
        for line in &self.parts {
            let part = &line.part;
            if line.entry.id != part.id || part.revision == 0 {
                return Err(DesignProblem::PartRef(part.clone()));
            }
            if line.quantity == 0 {
                return Err(DesignProblem::PartQuantity(part.clone()));
            }
            line.entry
                .check()
                .map_err(|problem| DesignProblem::PartInvalid(part.clone(), problem))?;
            if kinds.insert(part.clone(), line.entry.kind).is_some() {
                return Err(DesignProblem::PartDuplicate(part.clone()));
            }
        }
        Ok(kinds)
    }
}

fn rotor_values_ok(rotor: &Rotor) -> bool {
    let constants = [
        rotor.thrust_constant_n_s2_per_rad2,
        rotor.moment_constant_m,
        rotor.max_rotor_speed_rad_s,
        rotor.time_constant_up_s,
        rotor.time_constant_down_s,
    ];
    constants.into_iter().flatten().all(positive)
        && rotor
            .hover
            .is_none_or(|hover| positive(hover.thrust_n) && positive(hover.current_a))
}
