//! Mission planning (spec MIS): the plan document, its expansion to the items one vehicle stores,
//! and the plan check.
//!
//! - [`airspace`]: the path against the kept airspace zones, and the upload policy that passes a
//!   blocking zone with an approval number and unchecked airspace with an acknowledgement.
//! - [`altitude`]: the flown path and its returns against the altitude limit, and the upload
//!   policy that passes a mission above it with an approval number.
//! - [`plan`]: `MissionPlan` v1, the document the screen edits and the library stores.
//! - [`safety`]: the mission safety settings written to a vehicle and checked before a mission
//!   entry, under `/api/ops/v1/vehicles/{sysid}/mission/safety`.
//! - [`endurance`]: how long a lane flies and the battery left at touchdown, from the vehicle's
//!   design, under `/api/ops/v1/missions/endurance`.
//! - [`expand`]: one lane of a plan to logical MAVLink items for one firmware.
//! - [`patrol`]: patrol routes, their expansion lap by lap or as a loop, and the map from the items
//!   sent to each point and lap.
//! - [`validate`]: every issue of a plan, as data.
//! - [`support`]: which mission commands each firmware accepts.
//! - [`survey`]: the area, split and corridor survey planners.
//! - [`separation`]: how close the legs of plans come.
//! - [`separation_4d`]: when the legs of several vehicles come close at the same time, and the
//!   start delays and altitude layers that clear them, under `/api/ops/v1/missions/separation-4d`.
//! - [`library`]: saved plans and their revisions.
//! - [`templates`]: runs of commands saved with a reference point and inserted into a plan at
//!   another, under `/api/ops/v1/mission-templates`.
//! - [`file`] and [`qgc`]: mission files, Simi JSON v1 and QGroundControl `.plan`.
//! - [`http`] and [`library_http`]: the routes under `/api/ops/v1/missions`.
//! - [`shapes`]: boundary and line files (KML, KMZ, shapefiles, GeoJSON, DXF) read into shapes,
//!   under `/api/ops/v1/shapes/import`.
//! - [`terrain`]: ground elevation for points, paths and grids, under `/api/ops/v1/terrain`.
//! - [`terrain_follow`]: altitudes above sea level or the ground made relative to home, with
//!   points added where the ground rises.
//! - [`upload`]: one lane of a saved plan uploaded to one vehicle, and the uploads recorded, under
//!   `/api/ops/v1/vehicles/{sysid}/mission`.
//! - [`rehearsal`]: the same lane flown by the paired Studio in simulation before the upload,
//!   under `/api/ops/v1/missions/{key}/rehearsals`.
//! - [`reshoot`]: reshoot requests checked target by target and approved by an operator into
//!   the library, under `/api/ops/v1/reshoot-requests`.
//! - [`basemap`]: background map tiles kept for offline use and place search, under
//!   `/api/ops/v1/basemap`.
//! - [`vworld`]: V-World airspace, building and road layers kept for offline use, under
//!   `/api/ops/v1/spatial`.
//! - [`buildings`]: building outlines and heights from world packages and V-World layers, for
//!   world capture rings, under `/api/ops/v1/missions/world-capture/buildings`.
//! - [`world_import`] and [`world_import_http`]: imported world packages, under
//!   `/api/ops/v1/world-packages`. Terrain reads their layers first.

pub mod airspace;
pub mod altitude;
pub mod basemap;
pub mod buildings;
pub mod endurance;
pub mod expand;
pub mod file;
mod flight;
pub mod http;
pub mod library;
pub mod library_http;
pub mod patrol;
pub mod plan;
pub mod qgc;
pub mod rehearsal;
pub mod reshoot;
pub mod road_zones;
pub mod safety;
pub mod separation;
pub mod separation_4d;
pub mod shapes;
pub mod support;
pub mod survey;
pub mod templates;
pub mod terrain;
pub mod terrain_follow;
pub mod upload;
pub mod validate;
pub mod vworld;
pub mod world_import;
pub mod world_import_http;

pub use expand::{Expanded, OrderedMission, expand};
pub use library::{Library, MIGRATIONS};
pub use plan::MissionPlan;
pub use validate::{Checks, PlanFence, PlanFences, PlanIssue, PlanIssueCode, validate};

/// Every error type of this crate with its `parity/error_semantics/table.tsv` claims.
pub fn error_situations() -> Vec<simi_http::ErrorSituations> {
    vec![
        simi_http::situations_of::<crate::airspace::AirspaceRefusal>(),
        simi_http::situations_of::<crate::altitude::AltitudeRefusal>(),
        simi_http::situations_of::<crate::basemap::BasemapError>(),
        simi_http::situations_of::<crate::buildings::BuildingsError>(),
        simi_http::situations_of::<crate::library::LibraryError>(),
        simi_http::situations_of::<crate::rehearsal::RequestError>(),
        simi_http::situations_of::<crate::reshoot::ReshootError>(),
        simi_http::situations_of::<crate::road_zones::RoadZonesError>(),
        simi_http::situations_of::<crate::safety::SafetyError>(),
        simi_http::situations_of::<crate::safety::push::SafetyFailure>(),
        simi_http::situations_of::<crate::shapes::ImportRefusal>(),
        simi_http::situations_of::<crate::survey::fleet_run::SurveyRunError>(),
        simi_http::situations_of::<crate::templates::TemplateError>(),
        simi_http::situations_of::<crate::terrain::http::TerrainError>(),
        simi_http::situations_of::<crate::upload::UploadError>(),
        simi_http::situations_of::<crate::upload::resume::ResumeError>(),
        simi_http::situations_of::<crate::upload::verify::VerifyError>(),
        simi_http::situations_of::<crate::vworld::SpatialError>(),
        simi_http::situations_of::<crate::world_import::WorldImportError>(),
    ]
}
