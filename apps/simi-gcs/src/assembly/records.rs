//! Flight records joined with the fleet: the companion's sortie listing and file reads that
//! `ops-records` reaches through its ports, over the paired agent's signed client and put in the
//! index's terms.

use std::num::{NonZeroU32, NonZeroU64};
use std::path::Path;
use std::sync::Arc;

use catalog::Catalog;
use catalog_api::{CatalogRead, PartKind};
use fleet_agent::sorties::{
    Chunk, ChunkError as WireChunkError, FlightLogYieldError, ListingError as WireError,
    RejectedSortie, ReleaseAnswer as WireReleaseAnswer, ReleaseReason, SortieFile,
    SortieId as WireSortieId, SortieListing, SortieListingError, SortieOffer, SortieReleaseError,
    SortieState, Stamp, fetch_chunk, list_sorties, release_sortie, yield_flight_log,
};
use fleet_agent::{AgentError, FleetAgent, PairedAgent};
use fleet_registry::Payloads;
use fleet_registry::{Registry, Tristate};
use ops_api::lineage::{self, LineageNode};
use ops_api::{AnchorFeed, ClockAnchor, Sysid, VehicleOrigin, VehicleStates};
use ops_mission::library::MissionKey;
use ops_mission::patrol::PatrolLap;
use ops_mission::plan::PlanPoint;
use ops_mission::safety::FirmwareName;
use ops_mission::survey::{AreaSurvey, SurveyPattern, plan_area_survey};
use ops_mission::upload::{HeldUpload, MissionAtArm, mission_at_arm, patrol_uploads, uploads_of};
use ops_records::archive_io::{
    ArchiveParts, ArchiveSigner, ArchivedCamera, ContextPort, Firmware, FlownPlan, FlownPlanAnswer,
    FlownUpload, MissionItem, PlanSource, STAGING_DIR, SortieArchives, TransferLimits,
};
use ops_records::auto::{ArmedSignal, AutoParts, AutoRetrieval};
use ops_records::cache::{
    CACHE_FILE, DEFER_RECHECK, DerivedStep, Filler, FillerTask, Registered, SortieCache,
};
use ops_records::capture_join::AnchorLog;
use ops_records::check::{ArchiveChecks, CheckParts, HASH_GUARD_EVERY};
use ops_records::clearance::{ClearanceStep, SortieTerrain};
use ops_records::delete::{DeletionParts, Deletions, ReleaseReaders};
use ops_records::field_analysis::FieldAnalyses;
use ops_records::index::{self, ARCHIVE_DIR, Archive, DeviceId, EndReason, SortieId, SortieKey};
use ops_records::judgment::inputs::{
    FleetAnswer, FleetFlight, FleetPiece, FleetRequest, FleetZone, ReinspectionPlanner,
    ReshootFlight,
};
use ops_records::judgment::service::{
    JudgmentParts, JudgmentPlanner, JudgmentPorts, Judgments, PortFailed, REFLIGHTS_JUDGED,
    REFLIGHTS_READ, ReflightKeys, ReflightsPort,
};
use ops_records::judgment::vocabulary::ReinspectionPlanReason;
use ops_records::listing::{
    CompanionListing, CompanionSortiesPort, ListingError, OfferRejection, OfferState,
    OfferedSortie, OfferedSorties, RejectedOffer,
};
use ops_records::patrol_runs::{MapEntry, MapLap, PatrolUpload, PatrolUploads, RouteKey};
use ops_records::release::{
    CompanionReleasePort, ReleaseAnswer, ReleaseCallError, SortieReleaseVehicleReason,
};
use ops_records::retrieval::{
    CHUNK_BYTES, ChunkError, ChunkRequest, CompanionFilesPort, RetrievalParts, Retrievals,
};
use ops_records::series::SeriesStep;
use ops_records::tracks::MapTrackStep;
use ops_records::yield_port::{FlightLogYieldPort, YieldAnswer, YieldError};
use ops_records::{EventKind, GcsEvent, RecordOrigin, Recorder};
use ops_vehicle::{Delivery, Fleet, LogYield, VehicleEvent, VehicleEventKind};
use simi_http::BoxFuture;
use simi_identity::{GcsIdentity, RecordDomain};
use simi_store::lineage::NodeKey;
use simi_store::{Store, StoreError};
use tokio::sync::{broadcast, mpsc};

use super::ops::Ops;

/// The paired companion of each sysid, as the sortie listing and retrieval reach it.
pub struct AgentSorties {
    pub registry: Registry,
    pub agent: FleetAgent,
}

impl AgentSorties {
    fn paired(&self, sysid: Sysid) -> Option<(PairedAgent, DeviceId)> {
        self.registry.paired_device(sysid).and_then(|device| {
            let agent = PairedAgent::parse(&device.address, &device.public_key);
            let id = DeviceId::parse(&device.device_id);
            if agent.is_none() || id.is_none() {
                tracing::error!(device_id = device.device_id, "stored device does not parse");
            }
            agent.zip(id)
        })
    }
}

/// Sortie retrieval into `var/sorties/`, over the paired agents. `on_indexed` runs after each
/// sortie is indexed.
pub async fn retrievals(
    store: &Store,
    var: &Path,
    registry: &Registry,
    agent: &FleetAgent,
    ops: &Ops,
    on_indexed: Arc<dyn Fn() + Send + Sync>,
) -> Result<Retrievals, StoreError> {
    let port = Arc::new(AgentSorties {
        registry: registry.clone(),
        agent: agent.clone(),
    });
    Retrievals::open(RetrievalParts {
        store: store.clone(),
        archive: Archive::new(var.join(ARCHIVE_DIR)),
        guard: ops.guard.clone(),
        vehicles: Arc::clone(&ops.vehicles),
        listings: port.clone(),
        files: port.clone(),
        releases: port,
        on_deleted: Arc::clone(&on_indexed),
        on_indexed,
        chunk_bytes: CHUNK_BYTES,
    })
    .await
}

/// The derived sortie cache at `path` and the steps it is made for. The filler must run exactly
/// these steps, so the tables it writes are the tables the cache has.
pub async fn sortie_cache(
    path: &Path,
) -> Result<(SortieCache, Vec<Arc<dyn DerivedStep>>), StoreError> {
    let steps: Vec<Arc<dyn DerivedStep>> = vec![
        Arc::new(MapTrackStep),
        Arc::new(SeriesStep),
        Arc::new(ClearanceStep),
    ];
    let cache = SortieCache::open(path, &steps).await?;
    Ok((cache, steps))
}

/// The derived sortie cache under `var` and its running filler over the steps of
/// [`sortie_cache`]. The cache holds derived data only, outside the backup: deleting it rebuilds
/// it from the archive.
pub async fn start_sortie_cache(
    store: &Store,
    var: &Path,
    registry: &Registry,
    ops: &Ops,
) -> Result<(SortieCache, FillerTask), StoreError> {
    let (cache, steps) = sortie_cache(&var.join(CACHE_FILE)).await?;
    let filler = Filler {
        cache: cache.clone(),
        index: store.clone(),
        archive: Archive::new(var.join(ARCHIVE_DIR)),
        guard: ops.guard.clone(),
        registered: registered(registry),
        steps,
    }
    .spawn();
    Ok((cache, filler))
}

/// Sortie deletion, over the retrievals' slots. A deletion releases the field analyser's COLMAP
/// readers of the sortie before it moves the files (G6-20 I9).
pub fn deletions(retrievals: &Retrievals, analyses: Option<&FieldAnalyses>) -> Deletions {
    let release_readers = analyses.cloned().map(|readers| -> ReleaseReaders {
        Arc::new(move |key: index::SortieKey| {
            let readers = readers.clone();
            Box::pin(async move { readers.release(&key).await })
        })
    });
    Deletions::new(DeletionParts {
        retrievals: retrievals.clone(),
        release_readers,
        after_commit: None,
    })
}

/// Archive checks and orphan removal. Problems found go to the GCS event log.
pub fn archive_checks(retrievals: &Retrievals, registry: &Registry, ops: &Ops) -> ArchiveChecks {
    ArchiveChecks::new(CheckParts {
        retrievals: retrievals.clone(),
        guard: ops.guard.clone(),
        registered: registered(registry),
        recorder: ops.recorder.clone(),
        hash_guard_every: HASH_GUARD_EVERY,
        defer_recheck: DEFER_RECHECK,
    })
}

/// Sortie export and import, staged under `var/sortie-imports/` and committed through the
/// retrievals' slots, signed with the GCS key. Opening empties what an import that died left.
/// The flown plan of a sortie is read from the mission uploads in `store`.
pub async fn sortie_archives(
    store: &Store,
    retrievals: &Retrievals,
    var: &Path,
    registry: &Registry,
    catalog: &Catalog,
) -> std::io::Result<SortieArchives> {
    let (identity, _) = GcsIdentity::load_or_create(&var.join("gcs-identity.key"))
        .map_err(std::io::Error::other)?;
    SortieArchives::open(ArchiveParts {
        retrievals: retrievals.clone(),
        signer: Arc::new(GcsSigner(identity)),
        context: sortie_context(store, registry, catalog),
        staging: var.join(STAGING_DIR),
        software_version: env!("CARGO_PKG_VERSION").to_owned(),
        limits: TransferLimits::default(),
        free_space: None,
        hooks: None,
    })
    .await
}

/// What this GCS knows of its own vehicles' sorties, from the registry's mounts and the mission
/// uploads in `store`.
pub fn sortie_context(
    store: &Store,
    registry: &Registry,
    catalog: &Catalog,
) -> Arc<dyn ContextPort> {
    Arc::new(GcsContext {
        payloads: Payloads::new(registry.clone(), Arc::new(catalog.clone())),
        catalog: catalog.clone(),
        uploads: store.clone(),
    })
}

/// The GCS key as the archive signs with it.
struct GcsSigner(GcsIdentity);

impl ArchiveSigner for GcsSigner {
    fn gcs_id(&self) -> String {
        self.0.gcs_id().to_owned()
    }

    fn certificate_der(&self) -> Vec<u8> {
        self.0.tls_certificate().as_ref().to_vec()
    }

    fn sign_manifest(&self, manifest: &[u8]) -> [u8; 64] {
        self.0.sign_record(RecordDomain::SortieArchiveV1, manifest)
    }
}

/// What this GCS knows of its own vehicles' sorties: the cameras mounted on a vehicle now, each
/// with its catalog revision, and the mission it was last sent before it armed.
struct GcsContext {
    payloads: Payloads,
    catalog: Catalog,
    uploads: Store,
}

impl ContextPort for GcsContext {
    fn cameras(&self, sysid: Sysid) -> BoxFuture<'_, Option<Vec<ArchivedCamera>>> {
        Box::pin(async move {
            let mounts = self.payloads.vehicle_mounts(sysid, None).await.ok()?.mounts;
            let mut cameras = Vec::new();
            for mount in mounts {
                let detail = self.catalog.resolve(mount.part.clone()).await.ok()??;
                if !matches!(
                    detail.summary.spec.kind(),
                    PartKind::Camera | PartKind::GimbalCamera
                ) {
                    continue;
                }
                cameras.push(ArchivedCamera {
                    station: mount.station.as_str().to_owned(),
                    component: mount.component.get(),
                    part_id: mount.part.id.as_str().to_owned(),
                    revision: mount.part.revision,
                    spec: serde_json::to_value(&detail).ok()?,
                });
            }
            Some(cameras)
        })
    }

    fn flown_plan(
        &self,
        sysid: Sysid,
        armed_at_ms: i64,
        disarmed_at_ms: i64,
    ) -> BoxFuture<'_, FlownPlanAnswer> {
        Box::pin(async move {
            self.flown_upload(sysid, armed_at_ms, disarmed_at_ms)
                .await
                .plan
        })
    }

    fn flown_upload(&self, sysid: Sysid, armed_at_ms: i64, _: i64) -> BoxFuture<'_, FlownUpload> {
        Box::pin(async move {
            let unavailable = FlownUpload {
                plan: FlownPlanAnswer::Unavailable,
                upload_id: None,
            };
            match mission_at_arm(&self.uploads, sysid, armed_at_ms).await {
                Ok(MissionAtArm::Uploaded(held)) => {
                    let id = held.id;
                    match flown_plan(held) {
                        Some(plan) => FlownUpload {
                            plan: FlownPlanAnswer::Flown(plan),
                            upload_id: Some(id),
                        },
                        None => {
                            tracing::error!(upload_id = id, "an upload's wire items do not fit");
                            unavailable
                        }
                    }
                }
                Ok(MissionAtArm::NoUpload) => FlownUpload {
                    plan: FlownPlanAnswer::NoPlan,
                    upload_id: None,
                },
                Ok(MissionAtArm::Unknown) => unavailable,
                Err(error) => {
                    tracing::error!(%error, "the mission uploads are unreadable");
                    unavailable
                }
            }
        })
    }
}

/// The upload as the plan a sortie flew: what the vehicle was sent, and the library revision it
/// came from. `None` when an item's numbers do not fit `MISSION_ITEM_INT`.
fn flown_plan(held: HeldUpload) -> Option<FlownPlan> {
    let number = |value: Option<f64>| value.unwrap_or(f64::NAN);
    let items = held
        .wire
        .into_iter()
        .map(|item| {
            Some(MissionItem {
                seq: u16::try_from(item.seq).ok()?,
                frame: u8::try_from(item.frame).ok()?,
                command: u16::try_from(item.command).ok()?,
                current: item.current,
                autocontinue: item.autocontinue,
                param1: number(item.param1),
                param2: number(item.param2),
                param3: number(item.param3),
                param4: number(item.param4),
                x: item.x,
                y: item.y,
                z: number(item.z),
                mission_type: MAV_MISSION_TYPE_MISSION,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(FlownPlan {
        firmware: match held.firmware {
            FirmwareName::ArduPilot => Firmware::Ardupilot,
            FirmwareName::Px4 => Firmware::Px4,
        },
        uploaded_at_ms: held.finished_at_ms,
        source: Some(PlanSource {
            library_key: held.library_key,
            revision: held.revision,
        }),
        items,
    })
}

/// An upload sends the mission list only; fences and rally points are not in `wire`.
const MAV_MISSION_TYPE_MISSION: u8 = 0;

/// The patrol routes' upload records, as the patrol runs read them.
pub struct RoutePatrols(pub Store);

impl PatrolUploads for RoutePatrols {
    fn of_route(&self, key: RouteKey) -> BoxFuture<'_, Option<Vec<PatrolUpload>>> {
        Box::pin(async move {
            let key = MissionKey::parse(key.as_str())?;
            let uploads = patrol_uploads(&self.0, &key)
                .await
                .inspect_err(|error| tracing::error!(%error, "the patrol uploads are unreadable"))
                .ok()?;
            Some(
                uploads
                    .into_iter()
                    .map(|upload| PatrolUpload {
                        id: upload.id,
                        sysid: upload.sysid,
                        revision: upload.revision,
                        finished_at_ms: upload.finished_at_ms,
                        until_ms: upload.until_ms,
                        map: upload
                            .map
                            .entries
                            .into_iter()
                            .map(|entry| MapEntry {
                                seq: entry.seq,
                                point_id: entry.point_id.as_str().to_owned(),
                                lap: match entry.lap {
                                    PatrolLap::Lap { n } => MapLap::Lap { n },
                                    PatrolLap::EveryLap => MapLap::EveryLap,
                                },
                            })
                            .collect(),
                    })
                    .collect(),
            )
        })
    }
}

/// The capture judgment service over the archive, the derived cache and this GCS's mission
/// records. Its prefetch waits while the background guard blocks.
pub async fn start_judgments(
    store: &Store,
    var: &Path,
    registry: &Registry,
    catalog: &Catalog,
    ops: &Ops,
    cache: &SortieCache,
    terrain: Arc<dyn SortieTerrain>,
) -> Result<Judgments, StoreError> {
    let mut parts = JudgmentParts::new(JudgmentPorts {
        index: store.clone(),
        cache: cache.clone(),
        archive: Archive::new(var.join(ARCHIVE_DIR)),
        context: sortie_context(store, registry, catalog),
        terrain,
        reflights: Arc::new(GcsReflights(store.clone())),
        planner: Arc::new(ReshootPlanner),
        guard: ops.guard.clone(),
        registered: registered(registry),
    });
    let roster = registry.subscribe();
    parts.rtk_registered = Arc::new(move |sysid| {
        roster
            .borrow()
            .get(&sysid)
            .is_some_and(|vehicle| vehicle.hardware.rtk == Tristate::Yes)
    });
    Judgments::start(parts).await
}

/// Both wakes, the filler's first.
pub fn chained(
    first: Arc<dyn Fn() + Send + Sync>,
    second: Arc<dyn Fn() + Send + Sync>,
) -> Arc<dyn Fn() + Send + Sync> {
    Arc::new(move || {
        first();
        second();
    })
}

/// Reinspection flights as `gcs.db` holds them (design G6-09 §5): the root of a flight through
/// the `reinspects` edge on revision 1 of the mission key it flew, and the flights of a root
/// through the uploads of each mission key that edge names, at any revision.
pub struct GcsReflights(pub Store);

impl GcsReflights {
    /// The mission key the held sortie flew, as its upload records tell it.
    async fn flown_key(&self, flight: &SortieKey) -> Result<Option<String>, PortFailed> {
        let wanted = flight.clone();
        let row = self
            .0
            .read(move |conn| index::get(conn, &wanted))
            .await
            .map_err(|error| {
                tracing::warn!(%error, "the sortie index is unreadable");
                PortFailed
            })?;
        let Some((sysid, armed_at_ms)) =
            row.and_then(|held| held.row.sysid.zip(held.row.armed_at_ms))
        else {
            return Ok(None);
        };
        match mission_at_arm(&self.0, sysid, armed_at_ms).await {
            Ok(MissionAtArm::Uploaded(held)) => Ok(Some(held.library_key)),
            Ok(MissionAtArm::NoUpload | MissionAtArm::Unknown) => Ok(None),
            Err(error) => {
                tracing::warn!(%error, "the mission uploads are unreadable");
                Err(PortFailed)
            }
        }
    }
}

fn sortie_node(key: &SortieKey) -> Option<NodeKey> {
    let sortie = lineage::Sortie::new(key.device.as_str(), key.sortie.as_str())?;
    NodeKey::parse(&LineageNode::Sortie(sortie).key())
}

fn revision_node(key: &str, revision: u32) -> Option<NodeKey> {
    let revision = lineage::MissionRevision::new(key, NonZeroU32::new(revision)?)?;
    NodeKey::parse(&LineageNode::MissionRevision(revision).key())
}

/// The sortie a `sortie:<device>.<sortie>` node names.
fn node_sortie(node: &str) -> Option<SortieKey> {
    let (kind, id) = node.split_once(':')?;
    let (device, sortie) = id.split_once('.')?;
    (kind == "sortie").then_some(())?;
    Some(SortieKey {
        device: DeviceId::parse(device)?,
        sortie: SortieId::parse(sortie)?,
    })
}

/// The mission key of a `mission_revision:<key>.<revision>` node.
fn node_mission_key(node: &str) -> Option<&str> {
    let (kind, id) = node.split_once(':')?;
    (kind == "mission_revision").then_some(())?;
    id.split_once('.').map(|(key, _)| key)
}

const REINSPECTS: &str = "reinspects";

impl ReflightsPort for GcsReflights {
    fn root_of(&self, flight: &SortieKey) -> BoxFuture<'_, Result<Option<SortieKey>, PortFailed>> {
        let flight = flight.clone();
        Box::pin(async move {
            let Some(key) = self.flown_key(&flight).await? else {
                return Ok(None);
            };
            let Some(first) = revision_node(&key, 1) else {
                return Ok(None);
            };
            let edges = self
                .0
                .read(move |conn| simi_store::lineage::ancestors(conn, &[(first.clone(), 0)], 0))
                .await
                .map_err(|error| {
                    tracing::warn!(%error, "the lineage is unreadable");
                    PortFailed
                })?;
            Ok(edges
                .iter()
                .filter(|edge| edge.relation == REINSPECTS)
                .find_map(|edge| node_sortie(&edge.parent)))
        })
    }

    fn flights_of(&self, root: &SortieKey) -> BoxFuture<'_, Result<ReflightKeys, PortFailed>> {
        let root = root.clone();
        Box::pin(async move {
            let Some(node) = sortie_node(&root) else {
                return Ok(ReflightKeys::default());
            };
            let found = self
                .0
                .read(move |conn| {
                    let mut keys = Vec::new();
                    for edge in simi_store::lineage::children(conn, &node, REFLIGHTS_READ)? {
                        let key = node_mission_key(&edge.child).and_then(MissionKey::parse);
                        if edge.relation == REINSPECTS
                            && let Some(key) = key
                            && !keys.contains(&key)
                        {
                            keys.push(key);
                        }
                    }
                    let mut windows = Vec::new();
                    for key in &keys {
                        windows.extend(uploads_of(conn, key)?);
                    }
                    let mut flights: Vec<(i64, SortieKey)> = index::rows(conn)?
                        .into_iter()
                        .filter(|row| row.key != root)
                        .filter_map(|row| {
                            let (sysid, armed) = row.sysid.zip(row.armed_at_ms)?;
                            windows
                                .iter()
                                .any(|window| {
                                    window.sysid == sysid
                                        && window.finished_at_ms <= armed
                                        && window.until_ms.is_none_or(|until| armed < until)
                                })
                                .then_some((armed, row.key))
                        })
                        .collect();
                    flights.sort_by(|a, b| b.cmp(a));
                    flights.truncate(REFLIGHTS_READ);
                    Ok::<_, StoreError>(flights)
                })
                .await
                .map_err(|error| {
                    tracing::warn!(%error, "the reinspection flights are unreadable");
                    PortFailed
                })?;
            Ok(ReflightKeys {
                total: found.len(),
                judged: found
                    .into_iter()
                    .take(REFLIGHTS_JUDGED)
                    .map(|(_, key)| key)
                    .collect(),
            })
        })
    }
}

/// The reshoot route of one vehicle: the survey planner's lines over each zone, nearest zone
/// first from home, flown at the cruise speed from home and back. Several vehicles sharing the
/// zones are not planned here: multi-vehicle reinspection is a follow-up (design G6-09 §8).
pub struct ReshootPlanner;

/// The cruise, climb and descent speeds the old multirotor estimate assumes.
const CRUISE_M_S: f64 = 10.0;
const CLIMB_M_S: f64 = 3.0;
const DESCENT_M_S: f64 = 1.5;

/// The survey lines over a `(lon, lat)` ring, as `(lon, lat)` points in flight order.
fn reshoot_lines(
    ring: &[(f64, f64)],
    altitude_m: f64,
    line_spacing_m: f64,
    angle_deg: f64,
    photo_distance_m: f64,
) -> Option<Vec<(f64, f64)>> {
    let planned = plan_area_survey(&AreaSurvey {
        survey_id: "reshoot".to_owned(),
        area: ring
            .iter()
            .map(|&(lon, lat)| PlanPoint {
                lat_deg: lat,
                lon_deg: lon,
            })
            .collect(),
        angle_deg,
        pattern: SurveyPattern::Spacing {
            alt_m: altitude_m,
            line_spacing_m,
            photo_distance_m: Some(photo_distance_m),
        },
    })
    .ok()?;
    let points: Vec<(f64, f64)> = planned
        .lines
        .segments
        .iter()
        .flat_map(|segment| segment.points.iter().map(|p| (p.lon_deg, p.lat_deg)))
        .collect();
    (!points.is_empty()).then_some(points)
}

/// Metres between two `(lon, lat)` points on the local plane.
fn ground_m(a: (f64, f64), b: (f64, f64)) -> f64 {
    let scale = 111_320.0 * ((a.1 + b.1) / 2.0).to_radians().cos();
    ((b.0 - a.0) * scale).hypot((b.1 - a.1) * 111_320.0)
}

fn route_minutes(path: &[(f64, f64)], altitude_m: f64, speed_m_s: f64) -> f64 {
    let length: f64 = path.windows(2).map(|leg| ground_m(leg[0], leg[1])).sum();
    (length / speed_m_s + altitude_m / CLIMB_M_S + altitude_m / DESCENT_M_S) / 60.0
}

impl ReinspectionPlanner for ReshootPlanner {
    fn route_minutes(&self, ring: &[(f64, f64)], flight: &ReshootFlight) -> Option<f64> {
        let lines = reshoot_lines(
            ring,
            flight.altitude_m,
            flight.line_spacing_m,
            flight.angle_deg,
            flight.photo_distance_m,
        )?;
        let path: Vec<(f64, f64)> = std::iter::once(flight.home)
            .chain(lines)
            .chain(std::iter::once(flight.home))
            .collect();
        let speed = flight.speed_m_s.unwrap_or(CRUISE_M_S);
        Some(route_minutes(&path, flight.altitude_m, speed))
    }

    fn plan_fleet(&self, request: &FleetRequest<'_>) -> FleetAnswer {
        let ([home], false) = (request.homes.as_slice(), request.zones.is_empty()) else {
            return FleetAnswer::Rejected(ReinspectionPlanReason::PlannerRejected);
        };
        let mut left: Vec<(&FleetZone, Vec<(f64, f64)>)> = Vec::new();
        for zone in &request.zones {
            let Some(lines) = reshoot_lines(
                &zone.ring,
                zone.altitude_m,
                zone.line_spacing_m,
                zone.angle_deg,
                zone.photo_distance_m,
            ) else {
                return FleetAnswer::Rejected(ReinspectionPlanReason::PlannerRejected);
            };
            left.push((zone, lines));
        }
        let mut at = *home;
        let mut path = vec![*home];
        let mut pieces = Vec::with_capacity(left.len());
        let mut altitude_m: f64 = 0.0;
        while !left.is_empty() {
            let nearest = (0..left.len())
                .min_by(|&a, &b| ground_m(at, left[a].1[0]).total_cmp(&ground_m(at, left[b].1[0])))
                .unwrap_or(0);
            let (zone, lines) = left.remove(nearest);
            let (entry, exit) = (lines[0], lines[lines.len() - 1]);
            path.extend(&lines);
            at = exit;
            altitude_m = altitude_m.max(zone.altitude_m);
            pieces.push(FleetPiece {
                number: zone.number,
                ring: zone.ring.clone(),
                entry,
                exit,
                approach: true,
                depart: true,
                altitude_m: zone.altitude_m,
            });
        }
        path.push(*home);
        let speed_m_s = request.speed_m_s.unwrap_or(CRUISE_M_S);
        FleetAnswer::Planned(vec![FleetFlight {
            vehicle: 0,
            layer_m: None,
            pieces,
            minutes: route_minutes(&path, altitude_m, speed_m_s),
            return_to: None,
            speed_m_s,
            launch_rank: 1,
            landing_rank: 1,
        }])
    }
}

impl JudgmentPlanner for ReshootPlanner {
    fn version(&self) -> String {
        "reshoot-one-vehicle/1".to_owned()
    }
}

/// The registered sysids, read at each check.
pub(crate) fn registered(registry: &Registry) -> Registered {
    let roster = registry.subscribe();
    Arc::new(move || roster.borrow().keys().copied().collect())
}

/// The records tasks that outlive a request, stopped together at shutdown.
pub struct RecordsTasks {
    pub auto: AutoRetrieval,
    pub retrievals: Retrievals,
    pub deletions: Deletions,
    pub checks: ArchiveChecks,
}

impl RecordsTasks {
    /// Starts the auto watcher over the fleet's armed changes, binds the A-23 arm hook to the
    /// paired companion's yield, and starts the quick archive check every start runs.
    pub fn start(
        retrievals: Retrievals,
        field_analyses: &FieldAnalyses,
        registry: &Registry,
        agent: &FleetAgent,
        ops: &Ops,
    ) -> RecordsTasks {
        let hook: Arc<dyn LogYield> = Arc::new(CompanionYield {
            registry: registry.clone(),
            agent: agent.clone(),
        });
        if ops.log_yield.set(hook).is_err() {
            tracing::error!("the arm hook was already bound");
        }
        let (signals, receiver) = mpsc::channel(SIGNALS);
        tokio::spawn(forward_armed(ops.fleet.clone(), signals));
        tokio::spawn(log_clock_anchors(
            ops.manager.clock_anchors(),
            ops.fleet.clone(),
            ops.recorder.clone(),
        ));
        let auto = AutoRetrieval::spawn(AutoParts {
            retrievals: retrievals.clone(),
            vehicles: Arc::clone(&ops.vehicles),
            guard: ops.guard.clone(),
            listings: Arc::new(AgentSorties {
                registry: registry.clone(),
                agent: agent.clone(),
            }),
            signals: receiver,
        });
        let deletions = deletions(&retrievals, Some(field_analyses));
        let checks = archive_checks(&retrievals, registry, ops);
        checks.spawn_startup();
        RecordsTasks {
            auto,
            retrievals,
            deletions,
            checks,
        }
    }

    /// Stops the auto watcher first, so no landing start races the retrievals' drain, then the
    /// archive check, then the retrieval, release and deletion tasks, and last the deletion
    /// batches, which end once every slot is refused. The field analyser stops before this.
    pub async fn stop(&self) {
        self.auto.stop().await;
        self.checks.stop().await;
        self.retrievals.stop().await;
        self.deletions.stop().await;
    }
}

/// The watcher's signal queue. A full queue becomes a `Missed`, which resyncs from the snapshot.
const SIGNALS: usize = 256;

/// Forwards the fleet's armed changes to the auto watcher, and a lag on either side as `Missed`.
async fn forward_armed(fleet: Fleet, signals: mpsc::Sender<ArmedSignal>) {
    let mut events = fleet.events();
    drop(fleet);
    let mut missed = 0;
    while let Some(delivery) = events.recv().await {
        let signal = match delivery {
            Delivery::Event(VehicleEvent {
                sysid,
                kind: VehicleEventKind::ArmedChanged(armed),
                ..
            }) => ArmedSignal::Changed { sysid, armed },
            Delivery::Event(_) => continue,
            Delivery::Missed(count) => {
                missed += count;
                continue;
            }
        };
        if missed > 0 {
            match signals.try_send(ArmedSignal::Missed(missed)) {
                Ok(()) => missed = 0,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    missed += 1;
                    continue;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return,
            }
        }
        match signals.try_send(signal) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => missed += 1,
            Err(mpsc::error::TrySendError::Closed(_)) => return,
        }
    }
}

/// Records the best TIMESYNC anchor of each vehicle and minute as a `clock_anchor` event at its
/// receipt, so an export can place FC boot times (design G6-18). A lag in the feed may have hidden
/// a reset, so it drops every open window.
async fn log_clock_anchors(
    mut feed: broadcast::Receiver<AnchorFeed>,
    fleet: Fleet,
    recorder: Recorder,
) {
    let snapshots = fleet.subscribe();
    drop(fleet);
    let record = |anchors: Vec<ClockAnchor>| {
        for anchor in anchors {
            let origin = match snapshots
                .borrow()
                .get(&anchor.sysid)
                .map(|vehicle| &vehicle.origin)
            {
                Some(VehicleOrigin::Sim { .. }) => RecordOrigin::Sim,
                Some(VehicleOrigin::Real) | None => RecordOrigin::Real,
            };
            recorder.record(GcsEvent {
                at: anchor.received,
                sysid: Some(anchor.sysid),
                origin,
                kind: EventKind::ClockAnchor {
                    fc_boot_ns: anchor.fc_boot_ns,
                    utc_ns: anchor.utc_ns,
                    sigma_ns: anchor.sigma_ns,
                },
            });
        }
    };
    let mut log = AnchorLog::new();
    loop {
        let due = log.next_due();
        let wake = async {
            match due {
                Some(due) => tokio::time::sleep_until(due.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            item = feed.recv() => match item {
                Ok(item) => record(log.push(item)),
                Err(broadcast::error::RecvError::Lagged(_)) => log.reset_all(),
                Err(broadcast::error::RecvError::Closed) => {
                    record(log.close_all());
                    return;
                }
            },
            () = wake => record(log.close_due(tokio::time::Instant::now().into_std())),
        }
    }
}

/// The paired companion's FC log pull yield, for the yield route and the A-23 arm wait alike.
pub struct CompanionYield {
    pub registry: Registry,
    pub agent: FleetAgent,
}

impl CompanionYield {
    fn paired(&self, sysid: Sysid) -> Option<PairedAgent> {
        let device = self.registry.paired_device(sysid)?;
        let agent = PairedAgent::parse(&device.address, &device.public_key);
        if agent.is_none() {
            tracing::error!(device_id = device.device_id, "stored device does not parse");
        }
        agent
    }
}

impl FlightLogYieldPort for CompanionYield {
    fn yield_log_pull(&self, sysid: Sysid) -> BoxFuture<'_, Result<YieldAnswer, YieldError>> {
        let paired = self.paired(sysid);
        Box::pin(async move {
            let agent = paired.ok_or(YieldError::NotPaired)?;
            let answer = yield_flight_log(&self.agent.client(agent))
                .await
                .map_err(|error| {
                    tracing::warn!(%error, sysid = sysid.get(), "flight log yield not answered");
                    yield_error(&error)
                })?;
            Ok(YieldAnswer {
                answered: answer.answered,
                was_pulling: answer.was_pulling,
                sortie_id: answer.sortie_id,
                attempts: answer.attempts,
            })
        })
    }
}

/// True only when the companion's recorder answered that it paused a running pull. Without a
/// paired companion it answers at once, so the arm is not delayed.
impl LogYield for CompanionYield {
    fn pause_log_download(&self, sysid: Sysid) -> BoxFuture<'_, bool> {
        if self.paired(sysid).is_none() {
            return Box::pin(async { false });
        }
        Box::pin(async move {
            self.yield_log_pull(sysid)
                .await
                .is_ok_and(|answer| answer.answered && answer.was_pulling)
        })
    }
}

fn yield_error(error: &FlightLogYieldError) -> YieldError {
    match error {
        FlightLogYieldError::Agent(
            AgentError::TlsPinMismatch(_) | AgentError::ResponseSignatureInvalid(_),
        ) => YieldError::ResponseForged,
        FlightLogYieldError::Agent(
            AgentError::Unreachable(_) | AgentError::Tls(_) | AgentError::Protocol(_),
        ) => YieldError::Unreachable,
        FlightLogYieldError::Agent(
            AgentError::Unsignable(_) | AgentError::ResponseTooLarge { .. },
        )
        | FlightLogYieldError::Invalid => YieldError::Invalid,
        FlightLogYieldError::Status(404 | 405) => YieldError::Unsupported,
        FlightLogYieldError::Status(status) => YieldError::Status(*status),
    }
}

impl CompanionReleasePort for AgentSorties {
    fn paired_sysid(&self, device: &DeviceId) -> Option<Sysid> {
        self.registry
            .devices()
            .values()
            .find(|paired| {
                paired.released_at.is_none()
                    && DeviceId::parse(&paired.device_id).as_ref() == Some(device)
            })
            .map(|paired| paired.sysid)
    }

    /// Reads the pairing when called, as `fetch` does: the DELETE goes only to `device`, and only
    /// while it is still paired to the sysid the guard checked.
    fn release(
        &self,
        sysid: Sysid,
        device: &DeviceId,
        sortie: &SortieId,
        generation: NonZeroU64,
    ) -> BoxFuture<'_, Result<ReleaseAnswer, ReleaseCallError>> {
        let paired = self
            .paired(sysid)
            .filter(|(_, paired)| paired == device)
            .map(|(agent, _)| agent);
        let wire_id = sortie.as_str().parse::<WireSortieId>().ok();
        let sortie = sortie.clone();
        Box::pin(async move {
            let agent = paired.ok_or(ReleaseCallError::NotPaired)?;
            let Some(wire_id) = wire_id else {
                tracing::error!(sortie = %sortie, "archive sortie id is no wire sortie id");
                return Err(ReleaseCallError::NotPaired);
            };
            let answer = release_sortie(&self.agent.client(agent), &wire_id, generation)
                .await
                .map_err(|error| {
                    tracing::warn!(%error, sysid = sysid.get(), sortie = %sortie, "sortie release not answered");
                    match error {
                        SortieReleaseError::Invalid => ReleaseCallError::Invalid,
                        SortieReleaseError::Agent(_) | SortieReleaseError::Status(_) => {
                            ReleaseCallError::Lost
                        }
                    }
                })?;
            Ok(match answer {
                WireReleaseAnswer::Released {
                    generation,
                    already,
                    reason,
                    ..
                } => ReleaseAnswer::Released {
                    generation,
                    already,
                    reason: match reason {
                        ReleaseReason::ReleasedByGcs => SortieReleaseVehicleReason::ReleasedByGcs,
                        ReleaseReason::DiskFloor => SortieReleaseVehicleReason::DiskFloor,
                        ReleaseReason::Unknown => SortieReleaseVehicleReason::Unknown,
                    },
                },
                WireReleaseAnswer::GenerationMismatch { generation } => {
                    ReleaseAnswer::GenerationMismatch {
                        vehicle_generation: generation,
                    }
                }
                WireReleaseAnswer::LogPending => ReleaseAnswer::LogPending,
                WireReleaseAnswer::NotFound => ReleaseAnswer::NotFound,
            })
        })
    }
}

impl CompanionFilesPort for AgentSorties {
    fn fetch(
        &self,
        sysid: Sysid,
        chunk: ChunkRequest,
    ) -> BoxFuture<'_, Result<Vec<u8>, ChunkError>> {
        let paired = self.paired(sysid);
        Box::pin(async move {
            let Some((agent, device)) = paired.filter(|(_, device)| *device == chunk.device) else {
                return Err(ChunkError::DeviceChanged);
            };
            let read = Chunk {
                sortie_id: chunk.sortie.as_str(),
                path: &chunk.path,
                offset: chunk.offset,
                len: chunk.len,
                sha256: &chunk.sha256,
                size: chunk.size,
            };
            fetch_chunk(&self.agent.client(agent), &read)
                .await
                .map_err(|error| {
                    tracing::warn!(%error, sysid = sysid.get(), device = %device, "sortie chunk not read");
                    chunk_error(&error)
                })
        })
    }
}

fn chunk_error(error: &WireChunkError) -> ChunkError {
    match error {
        WireChunkError::Agent(AgentError::TlsPinMismatch(_)) => ChunkError::ResponseForged,
        WireChunkError::Agent(
            AgentError::Unreachable(_) | AgentError::Tls(_) | AgentError::Protocol(_),
        ) => ChunkError::Unreachable,
        WireChunkError::Agent(_) | WireChunkError::RangeNotHonored | WireChunkError::BadLength => {
            ChunkError::Invalid
        }
        WireChunkError::Status(status) => ChunkError::CompanionFailed { status: *status },
        WireChunkError::ContentRangeMismatch | WireChunkError::HashHeaderMismatch => {
            ChunkError::SortieChanged
        }
    }
}

impl CompanionSortiesPort for AgentSorties {
    fn list(&self, sysid: Sysid) -> BoxFuture<'_, CompanionListing> {
        let paired = self.paired(sysid);
        Box::pin(async move {
            let Some((agent, device)) = paired else {
                return CompanionListing::NotPaired;
            };
            let listing = list_sorties(&self.agent.client(agent))
                .await
                .map(offered)
                .map_err(|error| {
                    tracing::warn!(%error, sysid = sysid.get(), "sortie listing not read");
                    listing_error(&error)
                });
            CompanionListing::Paired { device, listing }
        })
    }
}

fn listing_error(error: &SortieListingError) -> ListingError {
    match error {
        SortieListingError::Agent(error) => match error {
            AgentError::TlsPinMismatch(_) | AgentError::ResponseSignatureInvalid(_) => {
                ListingError::ResponseForged
            }
            AgentError::ResponseTooLarge { .. } => ListingError::ListingTooLarge,
            AgentError::Unreachable(_)
            | AgentError::Tls(_)
            | AgentError::Protocol(_)
            | AgentError::Unsignable(_) => ListingError::Unreachable,
        },
        SortieListingError::Status(status) => ListingError::CompanionFailed { status: *status },
        SortieListingError::Listing(WireError::TooLarge { .. }) => ListingError::ListingTooLarge,
        SortieListingError::Listing(WireError::SchemaUnsupported(_)) => {
            ListingError::SchemaUnsupported
        }
        SortieListingError::Listing(_) => ListingError::ListingInvalid,
    }
}

fn offered(listing: SortieListing) -> OfferedSorties {
    let mut rejected: Vec<RejectedOffer> = listing.rejected.iter().map(rejection).collect();
    let mut sorties = Vec::with_capacity(listing.sorties.len());
    for offer in listing.sorties {
        match SortieId::parse(offer.sortie_id.as_str()) {
            Some(sortie) => sorties.push(sortie_of(sortie, &offer)),
            // The wire contract's ids are always directory names; this would be a contract change.
            None => tracing::error!(sortie_id = %offer.sortie_id, "sortie id is no archive name"),
        }
    }
    rejected.sort_by_key(|rejected| rejected.index);
    OfferedSorties { sorties, rejected }
}

fn sortie_of(sortie: SortieId, offer: &SortieOffer) -> OfferedSortie {
    OfferedSortie {
        sortie,
        generation: offer.generation,
        state: match offer.state {
            SortieState::Closed => OfferState::Closed,
            SortieState::Complete => OfferState::Complete,
            SortieState::Incomplete => OfferState::Incomplete,
        },
        end: EndReason::from_close_reason(offer.close_reason.as_deref()),
        armed_at_ms: gps_utc_ms(offer.armed_at.as_ref()),
        disarmed_at_ms: gps_utc_ms(offer.disarmed_at.as_ref()),
        files: offer.files.iter().map(file).collect(),
    }
}

fn file(file: &SortieFile) -> index::SortieFile {
    index::SortieFile {
        path: file.path.as_str().to_owned(),
        role: file.role.clone(),
        sha256: file.sha256.to_string(),
        bytes: file.bytes,
    }
}

/// A vehicle time in UTC milliseconds, only when it was stamped on GPS UTC. Another clock's time
/// says nothing about the calendar (old GCS `companion_retrieval.gps_utc`).
fn gps_utc_ms(stamp: Option<&Stamp>) -> Option<i64> {
    let stamp = stamp.filter(|stamp| stamp.domain.as_str() == "gps_utc")?;
    i64::try_from(stamp.t_ns / 1_000_000).ok()
}

fn rejection(rejected: &RejectedSortie) -> RejectedOffer {
    RejectedOffer {
        index: u32::try_from(rejected.index).unwrap_or(u32::MAX),
        reason: match rejected.error {
            WireError::DuplicateSortieId(_) => OfferRejection::DuplicateSortieId,
            WireError::DuplicateFile(_) => OfferRejection::DuplicateFile,
            WireError::FileUnderFile(_) => OfferRejection::FileUnderFile,
            _ => OfferRejection::Invalid,
        },
        detail: rejected.error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::net::SocketAddr;
    use std::sync::{Mutex, OnceLock};

    use axum::body::Body;
    use axum::http::{HeaderMap, Request, StatusCode};
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use fleet_agent::sorties::parse_listing;
    use futures_util::FutureExt as _;
    use ops_api::{
        Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, FleetSnapshot, Fresh,
        IdentityState, LinkId, LinkState, Priority, RouteSummary, Stamp, SystemClock,
        VehicleOrigin, VehicleSnapshot, VehicleStates,
    };
    use ops_records::auto::{ArmedSignal, AutoParts};
    use rustls::SignatureScheme;
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use serde_json::{Value, json};
    use sha2::{Digest as _, Sha256};
    use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, Role};
    use simi_identity::GcsIdentity;
    use simi_store::Durability;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::sync::{Notify, mpsc, watch};
    use tower::ServiceExt as _;

    use super::*;
    use crate::assembly::agents::RegistryAgents;
    use crate::assembly::ops::LateLogYield;

    fn listing(body: &serde_json::Value) -> SortieListing {
        parse_listing(body.to_string().as_bytes()).unwrap()
    }

    #[test]
    fn a_listing_reads_in_the_index_terms() {
        let sha = "ab".repeat(32);
        let read = offered(listing(&json!({
            "schema_version": 2,
            "sorties": [
                {
                    "sortie_id": "3-20261208T101500Z",
                    "generation": 4,
                    "state": "closed",
                    "close_reason": "disarm",
                    "armed_at": {"t_ns": 1_765_000_000_123_456_789u64, "domain": "gps_utc", "method": "fix", "sigma_ns": null},
                    "disarmed_at": {"t_ns": 5_000_000_000u64, "domain": "fc_boot", "method": "fix", "sigma_ns": null},
                    "files": [{
                        "role": "channel",
                        "path": "channels/position.jsonl",
                        "sha256": sha,
                        "bytes": 12,
                        "url": "/api/v1/sorties/3-20261208T101500Z/files/channels/position.jsonl",
                    }],
                },
                {"sortie_id": "not an id", "files": []},
            ],
        })));
        assert_eq!(read.sorties.len(), 1);
        let sortie = &read.sorties[0];
        assert_eq!(sortie.sortie.as_str(), "3-20261208T101500Z");
        assert_eq!(sortie.generation.get(), 4);
        assert_eq!(sortie.state, OfferState::Closed);
        assert_eq!(sortie.end, EndReason::Disarm);
        assert_eq!(sortie.armed_at_ms, Some(1_765_000_000_123));
        assert_eq!(
            sortie.disarmed_at_ms, None,
            "a boot-clock time has no calendar date"
        );
        assert_eq!(sortie.files[0].sha256, sha);
        assert_eq!(
            read.rejected,
            vec![RejectedOffer {
                index: 1,
                reason: OfferRejection::Invalid,
                detail: "sortie listing has an invalid sortie_id".to_owned(),
            }]
        );
    }

    #[test]
    fn each_failure_keeps_its_own_code() {
        let unsigned = SortieListingError::Agent(AgentError::ResponseTooLarge { limit: 1 });
        assert_eq!(listing_error(&unsigned), ListingError::ListingTooLarge);
        assert_eq!(
            listing_error(&SortieListingError::Status(503)),
            ListingError::CompanionFailed { status: 503 }
        );
        assert_eq!(
            listing_error(&SortieListingError::Listing(WireError::SchemaUnsupported(
                Some(9)
            ))),
            ListingError::SchemaUnsupported
        );
        assert_eq!(
            listing_error(&SortieListingError::Listing(WireError::NotAnObject)),
            ListingError::ListingInvalid
        );
        assert_eq!(
            listing_error(&SortieListingError::Agent(AgentError::Unreachable(
                std::io::ErrorKind::TimedOut.into()
            ))),
            ListingError::Unreachable
        );
    }

    const SYSID: u8 = 3;
    const PULLED: &str = "6f0c2a4e-8d1b-4c3a-9e2f-0a1b2c3d4e5f";

    fn sysid() -> Sysid {
        Sysid::new(SYSID).unwrap()
    }

    /// A drone agent on 127.0.0.1 that answers each request with the next of its answers, the last
    /// one again once they run out, signed with its own key as `dxsky_agent.response_signing`
    /// signs.
    struct Drone {
        address: SocketAddr,
        public_key: String,
        device_id: String,
        received: Arc<Mutex<Vec<(String, String)>>>,
        _dir: TempDir,
    }

    impl Drone {
        async fn serve(answers: Vec<(u16, Value)>) -> Drone {
            let seed = [7u8; 32];
            let dir = TempDir::new().unwrap();
            let path = dir.path().join("drone.key");
            std::fs::write(&path, format!("{}\n", URL_SAFE_NO_PAD.encode(seed))).unwrap();
            let (identity, _) = GcsIdentity::load_or_create(&path).unwrap();
            let public_key = identity.public_key().to_owned();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let device_id = PairedAgent::parse(&address.to_string(), &public_key)
                .unwrap()
                .device
                .device_id()
                .to_owned();
            // PKCS#8 v1 of an Ed25519 seed: the fixed header, then the 32 seed bytes.
            let mut pkcs8 = vec![
                0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
                0x04, 0x20,
            ];
            pkcs8.extend_from_slice(&seed);
            let key =
                rustls::crypto::aws_lc_rs::sign::any_eddsa_type(&PrivatePkcs8KeyDer::from(pkcs8))
                    .unwrap();
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(identity.tls_server_config()));
            let answers = Arc::new(Mutex::new(VecDeque::from(answers)));
            let received = Arc::new(Mutex::new(Vec::new()));
            let (log, signer_id) = (Arc::clone(&received), device_id.clone());
            tokio::spawn(async move {
                loop {
                    let (socket, _) = listener.accept().await.unwrap();
                    let (acceptor, answers, log, key, signer_id) = (
                        acceptor.clone(),
                        Arc::clone(&answers),
                        Arc::clone(&log),
                        Arc::clone(&key),
                        signer_id.clone(),
                    );
                    tokio::spawn(async move {
                        let Ok(mut stream) = acceptor.accept(socket).await else {
                            return;
                        };
                        let Some((method, target, signature)) = read_request(&mut stream).await
                        else {
                            return;
                        };
                        let (status, body) = {
                            let mut answers = answers.lock().unwrap();
                            if answers.len() > 1 {
                                answers.pop_front().unwrap()
                            } else {
                                answers.front().cloned().unwrap()
                            }
                        };
                        let body = body.to_string().into_bytes();
                        let message = [
                            "dxsky-resp-v2",
                            &signer_id,
                            &signature,
                            &status.to_string(),
                            &hex::encode(Sha256::digest(&body)),
                        ]
                        .join("\n");
                        let signer = key.choose_scheme(&[SignatureScheme::ED25519]).unwrap();
                        let signed =
                            URL_SAFE_NO_PAD.encode(signer.sign(message.as_bytes()).unwrap());
                        log.lock().unwrap().push((method, target));
                        let head = format!(
                            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-DXSky-Device-Signature: {signed}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(&body).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });
            Drone {
                address,
                public_key,
                device_id,
                received,
                _dir: dir,
            }
        }

        fn received(&self) -> Vec<(String, String)> {
            self.received.lock().unwrap().clone()
        }
    }

    /// Method, target and the GCS's request signature of one HTTP/1.1 request.
    async fn read_request(
        stream: &mut (impl tokio::io::AsyncRead + Unpin),
    ) -> Option<(String, String, String)> {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break end + 4;
            }
            let read = stream.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
        };
        let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
        let header = |name: &str| {
            head.split("\r\n").skip(1).find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.trim()
                    .eq_ignore_ascii_case(name)
                    .then(|| value.trim().to_owned())
            })
        };
        let length: usize = header("content-length").map_or(0, |value| value.parse().unwrap());
        while buffer.len() < head_end + length {
            let read = stream.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        let mut line = head.split("\r\n").next()?.split(' ');
        let (method, target) = (line.next()?.to_owned(), line.next()?.to_owned());
        Some((
            method,
            target,
            header("x-dxsky-signature").unwrap_or_default(),
        ))
    }

    /// The yield type over a registry where `drone`, if any, is paired as sysid 3.
    async fn companion(drone: Option<&Drone>) -> (CompanionYield, TempDir) {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, fleet_registry::MIGRATIONS])
            .await
            .unwrap();
        if let Some(drone) = drone {
            let sql = format!(
                "INSERT INTO devices (device_id, public_key, address, sysid, encryption_key, \
                 encryption_key_epoch, paired_at) VALUES ('{}', '{}', '{}', {SYSID}, 'x', 0, 1)",
                drone.device_id, drone.public_key, drone.address
            );
            store
                .write(Durability::Normal, move |tx| {
                    tx.execute_batch(&sql).map_err(StoreError::from)
                })
                .await
                .unwrap();
        }
        let registry = Registry::open(store).await.unwrap();
        let agent = FleetAgent::open(
            &dir.path().join("gcs-identity.key"),
            Arc::new(RegistryAgents(registry.clone())),
        )
        .unwrap();
        (CompanionYield { registry, agent }, dir)
    }

    fn pull(answered: bool, was_pulling: bool) -> Value {
        if was_pulling {
            json!({"answered": answered, "was_pulling": true, "sortie_id": PULLED, "attempts": 0})
        } else {
            json!({"answered": answered, "was_pulling": false, "sortie_id": null, "attempts": null})
        }
    }

    #[tokio::test]
    async fn the_arm_hook_is_true_only_for_a_paused_pull() {
        let answers = vec![
            (200, pull(true, true), true),
            (200, pull(true, false), false),
            (200, pull(false, false), false),
            (200, pull(false, true), false),
            (200, json!({"answered": true}), false),
            (404, json!({"detail": "Not Found"}), false),
            (503, json!({"detail": {"code": "nonce_pressure"}}), false),
        ];
        let drone = Drone::serve(answers.iter().map(|(s, b, _)| (*s, b.clone())).collect()).await;
        let (companion, _dir) = companion(Some(&drone)).await;
        for (status, body, paused) in &answers {
            assert_eq!(
                companion.pause_log_download(sysid()).await,
                *paused,
                "companion answered {status} {body}"
            );
        }
        assert_eq!(
            drone.received().len(),
            answers.len(),
            "every arm asked the companion"
        );
    }

    #[tokio::test]
    async fn the_arm_hook_answers_at_once_without_a_companion() {
        let (companion, _dir) = companion(None).await;
        assert_eq!(
            companion.pause_log_download(sysid()).now_or_never(),
            Some(false),
            "no paired companion: false on the first poll, no network"
        );
        assert_eq!(
            companion.yield_log_pull(sysid()).now_or_never(),
            Some(Err(YieldError::NotPaired)),
            "the yield route's port says why"
        );
    }

    #[tokio::test]
    async fn the_route_and_the_arm_hook_share_one_companion_call() {
        let drone = Drone::serve(vec![(200, pull(true, true))]).await;
        let (companion, _dir) = companion(Some(&drone)).await;
        assert_eq!(
            companion.yield_log_pull(sysid()).await,
            Ok(YieldAnswer {
                answered: true,
                was_pulling: true,
                sortie_id: Some(PULLED.to_owned()),
                attempts: Some(0),
            })
        );
        assert!(companion.pause_log_download(sysid()).await);
        let call = ("POST".to_owned(), "/api/v1/flight-log/yield".to_owned());
        assert_eq!(
            drone.received(),
            vec![call.clone(), call],
            "the route and the arm hook send the one companion call"
        );
    }

    /// A bound hook that says the pull paused, and records whom it asked.
    struct Paused(Arc<Mutex<Vec<Sysid>>>);

    impl LogYield for Paused {
        fn pause_log_download(&self, sysid: Sysid) -> BoxFuture<'_, bool> {
            self.0.lock().unwrap().push(sysid);
            Box::pin(async { true })
        }
    }

    #[tokio::test]
    async fn the_arm_hook_answers_false_until_bound() {
        let cell: Arc<OnceLock<Arc<dyn LogYield>>> = Arc::default();
        let late = LateLogYield(Arc::clone(&cell));
        assert_eq!(
            late.pause_log_download(sysid()).now_or_never(),
            Some(false),
            "an arm before the binding is answered at once"
        );
        let asked = Arc::new(Mutex::new(Vec::new()));
        let bound: Arc<dyn LogYield> = Arc::new(Paused(Arc::clone(&asked)));
        assert!(cell.set(bound).is_ok());
        assert!(
            late.pause_log_download(sysid()).await,
            "once bound, the companion's answer"
        );
        assert_eq!(*asked.lock().unwrap(), vec![sysid()]);
    }

    struct Operator;

    impl Authenticator for Operator {
        fn identify<'a>(
            &'a self,
            _: &'a HeaderMap,
        ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
            Box::pin(async {
                Ok(Some(Actor::User {
                    id: 1,
                    username: "operator".to_owned(),
                    role: Role::Operator,
                }))
            })
        }

        fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
            Box::pin(std::future::pending())
        }
    }

    /// Vehicle 3 on the ground on a live link.
    struct Fleet(watch::Sender<FleetSnapshot>);

    impl Fleet {
        fn on_the_ground() -> Arc<Fleet> {
            let now = Stamp::now();
            let link = LinkState::Alive {
                route: RouteSummary {
                    link: LinkId::new(1),
                    autopilot_component: 1,
                    priority: Priority(10),
                    signed: false,
                },
                last_heartbeat: now,
            };
            let snapshot = VehicleSnapshot {
                armed: Fresh::observed((Armed::Disarmed, ArmedBasis::Telemetry), now),
                ..VehicleSnapshot::unobserved(
                    sysid(),
                    VehicleOrigin::Real,
                    link,
                    IdentityState::Ok,
                    Availabilities::from_fn(|_| Availability::Allowed),
                    now,
                )
            };
            let fleet = BTreeMap::from([(sysid(), Arc::new(snapshot))]);
            Arc::new(Fleet(watch::channel(Arc::new(fleet)).0))
        }
    }

    impl VehicleStates for Fleet {
        fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
            self.0.borrow().get(&sysid).cloned()
        }

        fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
            self.0.subscribe()
        }
    }

    const DEVICE: &str = "dx-0123456789ABCDEF";
    const SORTIE: &str = "3-20261208T101500Z";

    /// A companion whose file reads never answer. When a read is dropped it records whether the
    /// watcher's signal channel was already closed then.
    struct HeldCompanion {
        fetching: Notify,
        signals: mpsc::Sender<ArmedSignal>,
        watcher_stopped_at_abort: Mutex<Option<bool>>,
    }

    struct AbortProbe<'a>(&'a HeldCompanion);

    impl Drop for AbortProbe<'_> {
        fn drop(&mut self) {
            *self.0.watcher_stopped_at_abort.lock().unwrap() = Some(self.0.signals.is_closed());
        }
    }

    impl CompanionSortiesPort for HeldCompanion {
        fn list(&self, _: Sysid) -> BoxFuture<'_, CompanionListing> {
            Box::pin(async {
                let file = index::SortieFile {
                    path: "channels/position.jsonl".to_owned(),
                    role: "channel".to_owned(),
                    sha256: "ab".repeat(32),
                    bytes: 64,
                };
                CompanionListing::Paired {
                    device: DeviceId::parse(DEVICE).unwrap(),
                    listing: Ok(OfferedSorties {
                        sorties: vec![OfferedSortie {
                            sortie: SortieId::parse(SORTIE).unwrap(),
                            generation: NonZeroU64::MIN,
                            state: OfferState::Complete,
                            end: EndReason::Disarm,
                            armed_at_ms: None,
                            disarmed_at_ms: None,
                            files: vec![file],
                        }],
                        rejected: Vec::new(),
                    }),
                }
            })
        }
    }

    impl CompanionFilesPort for HeldCompanion {
        fn fetch(&self, _: Sysid, _: ChunkRequest) -> BoxFuture<'_, Result<Vec<u8>, ChunkError>> {
            Box::pin(async move {
                let _probe = AbortProbe(self);
                self.fetching.notify_one();
                std::future::pending().await
            })
        }
    }

    impl CompanionReleasePort for HeldCompanion {
        fn paired_sysid(&self, _: &DeviceId) -> Option<Sysid> {
            None
        }

        fn release(
            &self,
            _: Sysid,
            _: &DeviceId,
            _: &SortieId,
            _: NonZeroU64,
        ) -> BoxFuture<'_, Result<ReleaseAnswer, ReleaseCallError>> {
            Box::pin(async { Err(ReleaseCallError::NotPaired) })
        }
    }

    struct Unpaired;

    impl CompanionSortiesPort for Unpaired {
        fn list(&self, _: Sysid) -> BoxFuture<'_, CompanionListing> {
            Box::pin(async { CompanionListing::NotPaired })
        }
    }

    #[tokio::test]
    async fn shutdown_stops_the_watcher_before_the_retrievals() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, ops_records::MIGRATIONS])
            .await
            .unwrap();
        let fleet = Fleet::on_the_ground();
        let (signals, receiver) = mpsc::channel(256);
        let companion = Arc::new(HeldCompanion {
            fetching: Notify::new(),
            signals: signals.clone(),
            watcher_stopped_at_abort: Mutex::new(None),
        });
        let retrievals = Retrievals::open(RetrievalParts {
            store: store.clone(),
            archive: Archive::new(dir.path().join(ARCHIVE_DIR)),
            guard: ArmedGuard::new(fleet.clone(), Arc::new(SystemClock)),
            vehicles: fleet.clone(),
            listings: companion.clone(),
            files: companion.clone(),
            releases: companion.clone(),
            on_indexed: Arc::new(|| {}),
            on_deleted: Arc::new(|| {}),
            chunk_bytes: CHUNK_BYTES,
        })
        .await
        .unwrap();
        let deletions = deletions(&retrievals, None);
        let checks = ArchiveChecks::new(CheckParts {
            retrievals: retrievals.clone(),
            guard: ArmedGuard::new(fleet.clone(), Arc::new(SystemClock)),
            registered: Arc::new(Vec::new),
            recorder: ops_records::Recorder::spawn(store.clone()),
            hash_guard_every: HASH_GUARD_EVERY,
            defer_recheck: DEFER_RECHECK,
        });
        let (router, _) = Api::new(ApiContext::new(store, Arc::new(Operator)))
            .nest(
                "/api/ops/v1",
                ops_records::retrieval_routes(retrievals.clone()),
            )
            .into_parts();
        let started = router
            .oneshot(
                Request::post("/api/ops/v1/vehicles/3/retrievals")
                    .header("host", "localhost")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"sortie_id": SORTIE}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            started.status(),
            StatusCode::ACCEPTED,
            "a manual job starts"
        );
        companion.fetching.notified().await;

        let auto = AutoRetrieval::spawn(AutoParts {
            retrievals: retrievals.clone(),
            vehicles: fleet.clone(),
            guard: ArmedGuard::new(fleet, Arc::new(SystemClock)),
            listings: Arc::new(Unpaired),
            signals: receiver,
        });
        RecordsTasks {
            auto,
            retrievals,
            deletions,
            checks,
        }
        .stop()
        .await;

        assert!(signals.is_closed(), "the watcher stopped");
        assert_eq!(
            *companion.watcher_stopped_at_abort.lock().unwrap(),
            Some(true),
            "the running job was aborted, and only after the watcher had stopped"
        );
    }

    #[tokio::test]
    async fn the_app_cache_makes_tracks_ready() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, ops_records::MIGRATIONS])
            .await
            .unwrap();
        let archive = Archive::new(dir.path().join(ARCHIVE_DIR));
        let key = index::SortieKey {
            device: DeviceId::parse(DEVICE).unwrap(),
            sortie: SortieId::parse(SORTIE).unwrap(),
        };
        let generation = NonZeroU64::new(1).unwrap();
        let position = "{\"t\":1,\"fc_boot_ns\":1,\"v\":{\"lat\":37.1,\"lon\":127.1,\"alt_amsl_m\":40,\"alt_rel_m\":10}}\n\
                        {\"t\":2,\"fc_boot_ns\":2,\"v\":{\"lat\":37.2,\"lon\":127.2,\"alt_amsl_m\":50,\"alt_rel_m\":20}}\n";
        let path = archive
            .generation_dir(&key, generation)
            .join("channels/vehicle.position.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, position).unwrap();
        let sortie = index::IndexedSortie {
            row: index::SortieIndexRow {
                key,
                generation,
                origin: ops_records::RecordOrigin::Real,
                sysid: Some(sysid()),
                armed_at_ms: None,
                disarmed_at_ms: None,
                end: EndReason::Disarm,
                holding: index::Holding::All,
                archive: index::ArchiveState::Ok,
            },
            files: vec![index::SortieFile {
                path: "channels/vehicle.position.jsonl".to_owned(),
                role: "channel".to_owned(),
                sha256: Sha256::digest(position.as_bytes())
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect(),
                bytes: position.len() as u64,
            }],
        };
        store
            .write(Durability::Normal, move |tx| index::put(tx, &sortie, 0))
            .await
            .unwrap();

        let (cache, steps) = sortie_cache(&dir.path().join(ops_records::cache::CACHE_FILE))
            .await
            .unwrap();
        let filler = ops_records::cache::Filler {
            cache: cache.clone(),
            index: store.clone(),
            archive,
            guard: ArmedGuard::new(Fleet::on_the_ground(), Arc::new(SystemClock)),
            registered: Arc::new(Vec::new),
            steps,
        };
        assert_eq!(
            filler.fill().await.unwrap(),
            ops_records::cache::Fill::Done {
                derived: 3,
                failed: 0
            },
            "the filler builds what the app's cache has tables for"
        );

        let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(Operator)))
            .nest("/api/ops/v1", ops_records::query_routes(store, cache))
            .into_parts();
        let response = router
            .oneshot(
                Request::get(format!(
                    "/api/ops/v1/sorties/tracks?keys={DEVICE}%2F{SORTIE}"
                ))
                .header("host", "localhost")
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["storage"], "ok", "{body}");
        let track = &body["tracks"][0];
        assert_eq!(track["key"], format!("{DEVICE}/{SORTIE}"));
        assert_eq!(track["state"], "ready", "{body}");
        assert_eq!(
            track["track"]["points"],
            json!([[37.1, 127.1], [37.2, 127.2]])
        );
    }

    /// Ground the flown plan never reads.
    struct NoGround;

    impl ops_records::clearance::SortieTerrain for NoGround {
        fn sources_key(&self) -> BoxFuture<'_, String> {
            Box::pin(std::future::pending())
        }

        fn surface(
            &self,
            _: Vec<(f64, f64)>,
        ) -> BoxFuture<
            '_,
            Result<Vec<ops_records::clearance::Ground>, ops_records::clearance::TerrainTooLarge>,
        > {
            Box::pin(std::future::pending())
        }

        fn standing(
            &self,
            _: (f64, f64),
        ) -> BoxFuture<
            '_,
            Result<ops_records::clearance::Ground, ops_records::clearance::TerrainTooLarge>,
        > {
            Box::pin(std::future::pending())
        }

        fn grid(
            &self,
            _: ops_records::clearance::TrackBox,
            _: u32,
        ) -> BoxFuture<
            '_,
            Result<ops_records::clearance::GroundGrid, ops_records::clearance::TerrainTooLarge>,
        > {
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test]
    async fn a_sortie_flew_the_mission_uploaded_before_it_armed() {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[
                simi_http::MIGRATIONS,
                catalog::MIGRATIONS,
                fleet_registry::MIGRATIONS,
                ops_mission::MIGRATIONS,
                ops_records::MIGRATIONS,
            ])
            .await
            .unwrap();
        let armed_at_ms = 1_765_188_900_000;
        let wire = json!([
            {"seq": 0, "frame": 0, "command": 16, "current": 0, "autocontinue": 1,
             "param1": 0.0, "param2": 0.0, "param3": 0.0, "param4": 0.0,
             "x": 375_000_000, "y": 1_274_400_000, "z": 100.0},
            {"seq": 1, "frame": 3, "command": 16, "current": 0, "autocontinue": 1,
             "param1": 0.0, "param2": 2.0, "param3": 0.0, "param4": null,
             "x": 375_010_000, "y": 1_274_400_000, "z": 30.0},
        ]);
        let uploads = [
            (armed_at_ms - 60_000, "uploaded", 4),
            (armed_at_ms + 60_000, "uploaded", 5),
        ];
        store
            .write(Durability::Normal, move |tx| {
                for (finished, outcome, revision) in uploads {
                    tx.execute(
                        "INSERT INTO mission_uploads (sysid, library_key, revision, actor, \
                         started_at_ms, finished_at_ms, outcome, record_json, wire_json) \
                         VALUES (3, 'north-line', ?1, 'operator', ?2, ?3, ?4, ?5, ?6)",
                        simi_store::rusqlite::params![
                            revision,
                            finished - 2_000,
                            finished,
                            outcome,
                            json!({"firmware": "ardupilot"}).to_string(),
                            wire.to_string(),
                        ],
                    )?;
                }
                let sortie = index::IndexedSortie {
                    row: index::SortieIndexRow {
                        key: index::SortieKey {
                            device: DeviceId::parse(DEVICE).unwrap(),
                            sortie: SortieId::parse(SORTIE).unwrap(),
                        },
                        generation: NonZeroU64::MIN,
                        origin: ops_records::RecordOrigin::Real,
                        sysid: Some(sysid()),
                        armed_at_ms: Some(armed_at_ms),
                        disarmed_at_ms: Some(armed_at_ms + 600_000),
                        end: EndReason::Disarm,
                        holding: index::Holding::All,
                        archive: index::ArchiveState::Ok,
                    },
                    files: Vec::new(),
                };
                index::put(tx, &sortie, 0)
            })
            .await
            .unwrap();
        let registry = Registry::open(store.clone()).await.unwrap();
        let catalog = Catalog::new(store.clone());
        let context = Arc::new(GcsContext {
            payloads: Payloads::new(registry, Arc::new(catalog.clone())),
            catalog,
            uploads: store.clone(),
        });
        let (cache, _) = sortie_cache(&dir.path().join(ops_records::cache::CACHE_FILE))
            .await
            .unwrap();

        let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(Operator)))
            .nest(
                "/api/ops/v1",
                ops_records::review_routes(store, cache, context, Arc::new(NoGround)),
            )
            .into_parts();
        let response = router
            .oneshot(
                Request::get(format!("/api/ops/v1/sorties/{DEVICE}/{SORTIE}/flown-plan"))
                    .header("host", "localhost")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let card: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(card["state"], "flown", "{card}");
        assert_eq!(
            card["source"],
            json!({"mission_key": "north-line", "revision": 4}),
            "the upload before the arm, not the one after"
        );
        assert_eq!(card["upload_id"], 1, "{card}");
        assert_eq!(card["firmware"], "ardupilot");
        assert_eq!(card["uploaded_at_ms"], armed_at_ms - 60_000);
        assert_eq!(card["in_library"], true);
        let items = card["items"].as_array().unwrap();
        assert_eq!(items.len(), 2, "{card}");
        assert_eq!(items[1]["param2"], 2.0);
        assert!(items[1]["param4"].is_null(), "leave as is: {card}");
        assert_eq!(items[1]["x"], 375_010_000);
    }

    fn held_sortie(sortie: &str, sysid: u8, armed_at_ms: i64) -> index::IndexedSortie {
        index::IndexedSortie {
            row: index::SortieIndexRow {
                key: index::SortieKey {
                    device: DeviceId::parse(DEVICE).unwrap(),
                    sortie: SortieId::parse(sortie).unwrap(),
                },
                generation: NonZeroU64::MIN,
                origin: ops_records::RecordOrigin::Real,
                sysid: Some(Sysid::new(sysid).unwrap()),
                armed_at_ms: Some(armed_at_ms),
                disarmed_at_ms: Some(armed_at_ms + 600_000),
                end: EndReason::Disarm,
                holding: index::Holding::All,
                archive: index::ArchiveState::Ok,
            },
            files: Vec::new(),
        }
    }

    /// Design G6-09 S7b: the edge sits on revision 1 of the mission key, the operator saved
    /// revision 2, and the flight of revision 2 still finds its root and is found from it.
    #[tokio::test]
    async fn a_reflight_of_an_edited_revision_attaches_to_its_root() {
        const KEY: &str = "0123456789abcdef0123456789abcdef";
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[
                simi_http::MIGRATIONS,
                catalog::MIGRATIONS,
                fleet_registry::MIGRATIONS,
                ops_mission::MIGRATIONS,
                ops_records::MIGRATIONS,
                simi_store::lineage::MIGRATIONS,
            ])
            .await
            .unwrap();
        let root_armed = 1_765_188_900_000;
        let uploaded = root_armed + 3_600_000;
        let root = held_sortie(SORTIE, 3, root_armed);
        let before = held_sortie("4-20261208T104500Z", 4, uploaded - 60_000);
        let flight = held_sortie("4-20261208T111500Z", 4, uploaded + 60_000);
        let (root_key, flight_key) = (root.row.key.clone(), flight.row.key.clone());
        let edge = (
            revision_node(KEY, 1).unwrap(),
            sortie_node(&root_key).unwrap(),
        );
        let wire = json!([
            {"seq": 0, "frame": 0, "command": 16, "current": 0, "autocontinue": 1,
             "param1": 0.0, "param2": 0.0, "param3": 0.0, "param4": 0.0,
             "x": 375_000_000, "y": 1_274_400_000, "z": 100.0},
        ]);
        store
            .write(Durability::Normal, move |tx| {
                tx.execute(
                    "INSERT INTO mission_uploads (sysid, library_key, revision, actor, \
                     started_at_ms, finished_at_ms, outcome, record_json, wire_json) \
                     VALUES (4, ?1, 2, 'operator', ?2, ?3, 'uploaded', ?4, ?5)",
                    simi_store::rusqlite::params![
                        KEY,
                        uploaded - 2_000,
                        uploaded,
                        json!({"firmware": "ardupilot"}).to_string(),
                        wire.to_string(),
                    ],
                )?;
                for sortie in [&root, &before, &flight] {
                    index::put(tx, sortie, 0)?;
                }
                simi_store::lineage::link(tx, &edge.0, &edge.1, REINSPECTS, 0)?;
                Ok::<_, index::PutError>(())
            })
            .await
            .unwrap();

        let reflights = GcsReflights(store);
        assert_eq!(
            reflights.root_of(&flight_key).await,
            Ok(Some(root_key.clone())),
            "a flight of revision 2 reaches the root through the edge on revision 1"
        );
        assert_eq!(
            reflights.root_of(&root_key).await,
            Ok(None),
            "the root flew no reinspection mission"
        );
        assert_eq!(
            reflights.flights_of(&root_key).await,
            Ok(ReflightKeys {
                judged: vec![flight_key],
                total: 1,
            }),
            "the root's flights are found by key at any revision; the sortie armed before the \
             upload is not one"
        );
    }
}
