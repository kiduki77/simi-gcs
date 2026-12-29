//! The composition root. Every domain's routes come together here, under
//! one gate, one OpenAPI document, and one `Host` check.

pub mod agents;
pub mod ai_deploy;
pub mod ai_status;
pub mod assistant;
pub mod basemap;
mod deploy_feed;
pub mod detections;
pub mod field_analysis;
mod fleet;
mod held_missions;
mod in_flight;
mod links;
mod missions;
pub mod models;
pub mod ops;
pub mod platform;
pub mod records;
mod rehearsal;
mod reinspect;
mod reshoot;
pub mod roi_preview;
mod safety;
pub mod sim_host;
pub mod software;
mod spatial;
mod stream;
pub mod studio_link;
pub mod terrain;
mod upload;
mod upload_gate;
pub mod video;
pub mod work_profile;

use std::collections::HashSet;
use std::convert::Infallible;
use std::net::Ipv6Addr;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use accounts::Accounts;
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::{Json, http};
use catalog::Catalog;
use fleet_agent::FleetAgent;
use fleet_agent::discovery::Discovery;
use ops::Ops;
use ops_api::SystemClock;
use ops_vehicle::http::Reader;
use serde_json::Value;
use simi_http::{
    Api, ApiContext, ApiError, AssistantClass, Audit, Auth, DomainError, RouteSpec, Routes,
};
use simi_identity::GcsIdentity;
use simi_store::Store;
use studio_link::StudioLink;
use tower::ServiceExt;
use tower::util::service_fn;
use tower_http::services::{ServeDir, ServeFile};
use utoipa::openapi::{Info, OpenApi};

pub const ASSISTANT_API: &str = "/api/assistant/v1";
pub const AUTH_API: &str = "/api/auth/v1";
pub const CATALOG_API: &str = "/api/catalog/v1";
pub const GCS_API: &str = "/api/gcs/v1";
pub const FLEET_API: &str = "/api/fleet/v1";
pub const OPS_API: &str = "/api/ops/v1";
pub const PLATFORM_API: &str = "/api/platform/v1";
pub const APP: &str = "/gcs";

/// Every domain whose routes the server serves.
#[derive(Clone, Copy)]
pub struct Domains<'a> {
    pub accounts: &'a Accounts,
    pub assistant: &'a ::assistant::Assistant,
    pub catalog: &'a Catalog,
    pub models: &'a fleet_models::FleetModels,
    /// The transfer listener vehicles download deploy files from.
    pub transfer: &'a fleet_deploy::Transfer,
    pub profiles: &'a fleet_config::Profiles,
    /// Vehicle companion config previews, approvals, and pushes.
    pub configs: &'a fleet_config::VehicleConfigs,
    /// Runs over many vehicles: profile fan-out and site-wide signing.
    pub runs: &'a fleet_config::Runs,
    /// MAVLink signing per vehicle.
    pub signings: &'a fleet_config::VehicleSignings,
    /// Detection work profiles and each vehicle's assignment.
    pub work_profiles: &'a fleet_config::WorkProfiles,
    /// The deploy engine. Applies work profiles and deploys AI models.
    pub deploy: &'a fleet_deploy::Engine,
    /// The deploy wizard's start, AI models and drone software.
    pub ai_rollouts: &'a fleet_deploy::kinds::ai_model::AiRollouts,
    /// The drone software library, its trusted keys and the compatibility table.
    pub software: &'a fleet_deploy::kinds::software::SoftwareUpdates,
    /// One vehicle's rollback, and each vehicle's AI frame on the stream.
    pub ai_control: &'a ai_deploy::AiControl,
    pub registry: &'a fleet_registry::Registry,
    pub agent: &'a FleetAgent,
    /// Enrollment candidates from identity beacons.
    pub discovery: &'a Arc<Discovery>,
    pub ops: &'a Ops,
    pub studio_link: &'a StudioLink,
    /// The GCS identity. A rehearsal presents its certificate to the paired Studio.
    pub identity: &'a Arc<GcsIdentity>,
    pub health: &'a platform::health::Health,
    /// Retention runs, storage usage and the disk-low notice.
    pub retention: &'a platform::retention::Retention,
    /// Scheduled and immediate backups.
    pub backups: &'a platform::backup::Backups,
    /// Sealed exports of kept backups to a download or a removable drive.
    pub exports: &'a platform::backup::export::Exports,
    /// Restores from a kept backup or an uploaded export.
    pub restores: &'a platform::restore::Restores,
    /// Whether the upgrader may stop the service.
    pub upgrade_check: &'a platform::upgrade_check::UpgradeChecker,
    /// The desktop shell's quit check.
    pub quit_check: &'a platform::quit_check::QuitChecker,
    /// Model file restores from a removable drive.
    pub model_files: &'a platform::model_files::ModelFiles,
    pub host: &'a platform::Host,
    pub first_run: &'a platform::first_run::FirstRun,
    pub terrain: &'a ops_mission::terrain::Terrain,
    pub world_packages: &'a ops_mission::world_import::WorldPackages,
    /// Sortie retrieval from the vehicles into the archive.
    pub retrievals: &'a ops_records::Retrievals,
    /// Why each vehicle's last landing sortie was not auto-retrieved.
    pub landing: &'a tokio::sync::watch::Receiver<ops_records::auto::LandingBook>,
    /// Sortie deletion from the archive.
    pub deletions: &'a ops_records::delete::Deletions,
    /// Archive checks and orphan removal.
    pub archive_checks: &'a ops_records::check::ArchiveChecks,
    /// The derived sortie cache's filler.
    pub sortie_cache: &'a ops_records::cache::FillerHandle,
    /// Sortie export and import.
    pub sortie_archives: &'a ops_records::archive_io::SortieArchives,
    pub video: &'a ops_video::Video,
    pub basemap: &'a ops_mission::basemap::Basemap,
    /// Every user's notices and the stream's notice book.
    pub inbox: &'a platform::inbox::Inbox,
    /// Derived sortie data: the map tracks the sortie queries read.
    pub derived_cache: &'a ops_records::cache::SortieCache,
    /// The capture judgments of sorties and sortie groups.
    pub judgments: &'a ops_records::judgment::service::Judgments,
    /// Each paired companion's capabilities, asked by the mission upload gate.
    pub capability_facts: &'a Arc<models::RegistryFacts>,
    /// The kept V-World layers, the reshoot handles and the field analyser.
    pub field: &'a field_analysis::FieldDomain,
}

/// The router to serve and the OpenAPI document it serves at
/// `/api/gcs/v1/openapi.json`. `web_dir` holds the built GCS app.
pub fn assemble(
    store: Store,
    domains: &Domains<'_>,
    web_dir: &Path,
    hosts: AllowedHosts,
) -> (Router, OpenApi) {
    let Domains {
        accounts,
        assistant,
        catalog,
        models,
        transfer,
        profiles,
        configs,
        runs,
        signings,
        work_profiles,
        deploy,
        ai_rollouts,
        software,
        ai_control,
        registry,
        agent,
        discovery,
        ops,
        studio_link,
        identity,
        health,
        retention,
        backups,
        exports,
        restores,
        upgrade_check,
        quit_check,
        model_files,
        host,
        first_run,
        terrain,
        world_packages,
        retrievals,
        landing,
        deletions,
        archive_checks,
        sortie_cache,
        sortie_archives,
        video,
        basemap,
        inbox,
        derived_cache,
        judgments,
        capability_facts,
        field,
    } = *domains;
    let document = Arc::new(OnceLock::new());
    // One reader, so the stream and the vehicle routes count `mono_ms` from the same zero.
    let reader = Reader::new(Arc::new(SystemClock));
    let vehicles = Arc::clone(&ops.vehicles);
    let records = ops_records::routes(store.clone());
    let sortie_queries = ops_records::query_routes(store.clone(), derived_cache.clone());
    let sortie_review = ops_records::review_routes(
        store.clone(),
        derived_cache.clone(),
        sortie_archives.context(),
        Arc::new(terrain::SortieGround {
            terrain: terrain.clone(),
            packages: world_packages.clone(),
        }),
    );
    let lineage = ops_records::lineage_routes(store.clone(), sortie_archives.context());
    let patrol_runs = ops_records::patrol_routes(
        store.clone(),
        derived_cache.clone(),
        ops_records::index::Archive::new(
            host.system_check.var.join(ops_records::index::ARCHIVE_DIR),
        ),
        sortie_archives.context(),
        Arc::new(records::RoutePatrols(store.clone())),
    );
    let sortie_files = ops_records::files::Files::new(
        store.clone(),
        ops_records::index::Archive::new(
            host.system_check.var.join(ops_records::index::ARCHIVE_DIR),
        ),
        Arc::new(SystemClock),
    );
    let sorties = ops_records::Sorties::new(
        store.clone(),
        Arc::new(records::AgentSorties {
            registry: registry.clone(),
            agent: agent.clone(),
        }),
        landing.clone(),
    );
    let log_yield = Arc::new(records::CompanionYield {
        registry: registry.clone(),
        agent: agent.clone(),
    });
    let library = ops_mission::Library::new(store.clone());
    let templates = ops_mission::templates::Templates::new(store.clone());
    let settings = platform::settings::Settings::new(store.clone());
    let spatial = field.spatial.clone();
    let survey_runs =
        ops_mission::survey::fleet_run::SurveyRuns::new(Arc::new(terrain.clone()), None);
    let roads: Arc<dyn ops_mission::road_zones::RoadData> =
        Arc::new(ops_mission::road_zones::KeptRoads {
            packages: world_packages.clone(),
            spatial: spatial.clone(),
        });
    let buildings: Arc<dyn ops_mission::buildings::BuildingData> =
        Arc::new(ops_mission::buildings::KeptBuildings {
            packages: world_packages.clone(),
            spatial: spatial.clone(),
        });
    let audit = platform::audit::routes(store.clone());
    let history = platform::audit::vehicle_history_routes(store.clone());
    let payloads = fleet_registry::Payloads::new(registry.clone(), Arc::new(catalog.clone()));
    let fleet_readiness = fleet_registry::readiness::spawn(ops.readiness.subscribe(), registry);
    let params = fleet_setup::params::Params::spawn(
        Arc::new(ops.manager.clone()),
        Arc::clone(&vehicles),
        ops.manager.subscribe_frames(),
    );
    let param_writes =
        fleet_setup::params::ParamWrites::new(params.clone(), ops.guard.clone(), store.clone());
    let (safety, safety_vehicle, pass_cache) = safety::routes(
        ops,
        store.clone(),
        library.clone(),
        params.clone(),
        param_writes.clone(),
    );
    let upload_api = upload::api(
        ops,
        upload::UploadParts {
            store: store.clone(),
            library: library.clone(),
            params: params.clone(),
            safety: safety_vehicle,
            cache: pass_cache,
            fences: missions::fence_source(ops.fences.clone()),
            terrain: terrain.clone(),
            spatial_host: spatial::host(host.vworld.clone(), settings.clone()),
            limit: Arc::new(ops::SettingsAltitudeLimit::new(settings.clone())),
            mounts: Arc::new(upload::RegistryMounts {
                payloads: payloads.clone(),
                catalog: Arc::new(catalog.clone()),
            }),
            companions: Arc::new(upload::RegistryCompanions(Arc::clone(capability_facts))),
        },
    );
    let uploads = ops_mission::upload::http::routes(upload_api.clone());
    let reinspections = reinspect::routes(reinspect::ReinspectParts::new(
        store.clone(),
        library.clone(),
        judgments.clone(),
    ));
    let reshoots = reshoot::routes(&field.reshoots);
    let rehearsals = rehearsal::rehearsals(
        upload_api,
        accounts.clone(),
        Arc::clone(identity),
        registry.clone(),
        world_packages.clone(),
    );
    let calibrations = fleet_setup::calibration::Calibrations::new(
        param_writes.clone(),
        ops.guard.clone(),
        Arc::new(SystemClock),
        ops.manager.subscribe_frames(),
    );
    let setup = fleet_setup::Setup::new(
        param_writes.clone(),
        Arc::new(fleet::RegistryDesigns(registry.clone())),
        Arc::new(SystemClock),
    );
    let api = Api::new(ApiContext::new(store, Arc::new(accounts.clone())))
        .nest(ASSISTANT_API, assistant.routes())
        .nest(AUTH_API, accounts.routes())
        .nest(CATALOG_API, catalog.routes())
        .nest(GCS_API, gcs_routes(Arc::clone(&document)))
        .nest(
            GCS_API,
            stream::routes(
                vehicles.as_ref(),
                registry,
                discovery,
                reader.clone(),
                stream::Feeds {
                    fences: ops.fences.subscribe(),
                    alerts: ops.alerts.subscribe(),
                    readiness: ops.readiness.subscribe(),
                    fleet_readiness,
                    config_jobs: configs.subscribe_jobs(),
                    runs: runs.subscribe(),
                    spatial: spatial.subscribe(),
                    video: video.subscribe(),
                    basemap: basemap.subscribe(),
                    survey_runs: survey_runs.subscribe(),
                    param_fetches: params.subscribe(),
                    calibrations: calibrations.subscribe(),
                    retrievals: retrievals.subscribe(),
                    deletions: deletions.book(),
                    archive_check: archive_checks.subscribe(),
                    cache_fill: sortie_cache.progress(),
                    judgment_ready: {
                        let judgments = judgments.clone();
                        Arc::new(move || judgments.ready())
                    },
                    deploy: deploy.subscribe(),
                    vehicle_ai: ai_control.vehicle_ai.clone(),
                    rehearsals: rehearsals.subscribe(),
                    field_analyses: field.analyses.subscribe(),
                    in_flight: field.in_flight.subscribe(),
                    notices: inbox.notices(),
                    accounts: accounts.clone(),
                },
            ),
        )
        .nest(FLEET_API, models.routes())
        .nest(FLEET_API, transfer.routes())
        .nest(FLEET_API, registry.routes())
        .nest(
            FLEET_API,
            registry.readiness_routes(ops.readiness.subscribe()),
        )
        .nest(FLEET_API, payloads.routes())
        .nest(FLEET_API, history)
        .nest(
            FLEET_API,
            registry.enrollment_routes(Arc::new(agents::AgentPairing(agent.clone()))),
        )
        .nest(
            FLEET_API,
            registry.removal_routes(fleet_registry::Removal {
                guard: ops.guard.clone(),
                agents: Arc::new(agents::AgentPairing(agent.clone())),
                release_site: Arc::new(|tx, sysid| {
                    Ok(fleet_config::release_vehicle(tx, sysid)?.map(String::from))
                }),
            }),
        )
        .nest(FLEET_API, profiles.routes())
        .nest(FLEET_API, fleet::routes(profiles))
        .nest(FLEET_API, configs.routes())
        .nest(FLEET_API, runs.routes())
        .nest(FLEET_API, signings.routes())
        .nest(FLEET_API, work_profiles.routes())
        .nest(FLEET_API, ai_rollouts.routes())
        .nest(FLEET_API, software.routes())
        .nest(FLEET_API, deploy.routes())
        .nest(
            FLEET_API,
            ai_control
                .rollbacks
                .clone()
                .with_software(software.clone())
                .routes(),
        )
        .nest(FLEET_API, ai_control.vehicles.routes())
        .nest(
            FLEET_API,
            work_profile::routes(work_profiles.clone(), deploy.clone()),
        )
        .nest(
            FLEET_API,
            roi_preview::routes(
                work_profiles.clone(),
                video.subscribe(),
                Arc::new(roi_preview::AgentStills {
                    registry: registry.clone(),
                    agent: agent.clone(),
                }),
            ),
        )
        .nest(FLEET_API, agent.fleet_routes())
        .nest(FLEET_API, agent.provisioning_routes(ops.guard.clone()))
        .nest(FLEET_API, params.routes())
        .nest(FLEET_API, param_writes.routes())
        .nest(FLEET_API, calibrations.routes())
        .nest(FLEET_API, setup.routes())
        .nest(OPS_API, links::routes(ops))
        .nest(OPS_API, ai_control.detections.routes())
        .nest(
            OPS_API,
            ops_vehicle::fence::http::routes(
                ops.fences.clone(),
                Arc::clone(&vehicles),
                reader.clone(),
            ),
        )
        .nest(
            OPS_API,
            ops_vehicle::fence::onboard_http::routes(ops.onboard.clone()),
        )
        .nest(OPS_API, missions::routes(ops.fences.clone()))
        .nest(OPS_API, missions::endurance_routes(registry.clone()))
        .nest(OPS_API, terrain::routes(terrain))
        .nest(OPS_API, terrain::world_package_routes(world_packages))
        .nest(OPS_API, terrain::follow_routes(terrain))
        .nest(
            OPS_API,
            terrain::world_capture_routes(
                terrain,
                Arc::clone(&buildings),
                Arc::new(ops::SettingsAltitudeLimit::new(settings.clone())),
            ),
        )
        .nest(OPS_API, ops_mission::buildings::routes(buildings))
        .nest(OPS_API, spatial::routes(&spatial))
        .nest(OPS_API, basemap::routes(basemap))
        .nest(OPS_API, ops_mission::survey::fleet_run::routes(survey_runs))
        .nest(OPS_API, ops_mission::road_zones::routes(roads))
        .nest(
            OPS_API,
            missions::library_routes(ops.fences.clone(), library),
        )
        .nest(OPS_API, ops_mission::templates::http::routes(templates))
        .nest(OPS_API, safety)
        .nest(OPS_API, uploads)
        .nest(OPS_API, reshoots)
        .nest(OPS_API, rehearsals.routes())
        .nest(
            OPS_API,
            ops_vehicle::alerts::http::routes(ops.alerts.clone(), reader.clone()),
        )
        .nest(
            OPS_API,
            ops_vehicle::readiness::http::routes(ops.readiness.clone(), reader.clone()),
        )
        .nest(OPS_API, ops_vehicle::http::routes(vehicles, reader))
        .nest(
            OPS_API,
            ops_vehicle::command::http::routes(ops.commander.clone()),
        )
        .nest(
            OPS_API,
            ops_vehicle::sequencer::http::routes(ops.commander.clone()),
        )
        .nest(OPS_API, agent.ops_routes())
        .nest(OPS_API, records)
        .nest(OPS_API, video.routes())
        .nest(OPS_API, video.hook_routes())
        .nest(OPS_API, ops_records::sortie_routes(sorties))
        .nest(OPS_API, sortie_queries)
        .nest(OPS_API, sortie_review)
        .nest(OPS_API, ops_records::judgment_routes(judgments.clone()))
        .nest(OPS_API, reinspections)
        .nest(OPS_API, patrol_runs)
        .nest(OPS_API, ops_records::retrieval_routes(retrievals.clone()))
        .nest(OPS_API, ops_records::release_routes(retrievals.clone()))
        .nest(OPS_API, ops_records::deletion_routes(deletions.clone()))
        .nest(
            OPS_API,
            ops_records::field_analysis_routes(field.analyses.clone()),
        )
        .nest(
            OPS_API,
            ops_records::in_flight_routes(field.in_flight.clone()),
        )
        .nest(
            OPS_API,
            ops_records::archive_check_routes(archive_checks.clone()),
        )
        .nest(OPS_API, ops_records::cache_routes(sortie_cache.clone()))
        .nest(
            OPS_API,
            ops_records::archive_routes(sortie_archives.clone()),
        )
        .nest(OPS_API, lineage)
        .nest(OPS_API, ops_records::file_routes(sortie_files))
        .nest(OPS_API, ops_records::yield_routes(log_yield))
        .nest(PLATFORM_API, platform::settings::routes(settings))
        .nest(PLATFORM_API, platform::retention::routes(retention.clone()))
        .nest(PLATFORM_API, platform::backup::routes(backups.clone()))
        .nest(
            PLATFORM_API,
            platform::backup::export::routes(exports.clone()),
        )
        .nest(PLATFORM_API, platform::restore::routes(restores.clone()))
        .nest(
            PLATFORM_API,
            platform::upgrade_check::routes(upgrade_check.clone()),
        )
        .nest(
            PLATFORM_API,
            platform::quit_check::routes(quit_check.clone()),
        )
        .nest(
            PLATFORM_API,
            platform::model_files::routes(model_files.clone()),
        )
        .nest(
            PLATFORM_API,
            platform::host_routes(platform::Host {
                system_check: platform::system_check::SystemCheck {
                    field_analysis: Some(field.analyses.clone()),
                    ..host.system_check.clone()
                },
                ..host.clone()
            }),
        )
        .nest(PLATFORM_API, platform::first_run::routes(first_run.clone()))
        .nest(PLATFORM_API, accounts.service_token_routes())
        .nest(PLATFORM_API, studio_link.admin_routes())
        .nest(PLATFORM_API, platform::health::routes(health.clone()))
        .nest(PLATFORM_API, audit)
        .nest(PLATFORM_API, inbox.routes())
        .nest(PLATFORM_API, video.platform_routes())
        .static_files(APP, app_files(web_dir));
    let routes: Vec<_> = api.routes().collect();
    let (router, mut openapi) = api.into_parts();
    let tools = ::assistant::ToolRegistry::new(routes, &openapi);
    openapi.info = Info::new("Simi GCS", env!("CARGO_PKG_VERSION"));
    let json = serde_json::to_value(&openapi).expect("an OpenAPI document serializes");
    document
        .set(json)
        .expect("the document is set once, before serving");
    let router = router.route_layer(from_fn_with_state(
        health.clone(),
        platform::health::Health::time_request,
    ));
    // A layer on the whole router, so the check runs before the gate, the
    // static files, and the 404 fallback alike.
    let router = router.layer(from_fn_with_state(Arc::new(hosts), check_host));
    // The assistant's tools go through this same router, Host check and gate included.
    assistant.connect_tools(tools, router.clone());
    // A vehicle token names a vehicle the registry or the live fleet holds, never one a tool
    // answered about. Registered names are withheld in the assistant's prose.
    let (registered, live) = (registry.clone(), Arc::clone(&ops.vehicles));
    assistant.connect_vehicles(Arc::new(move || {
        let live = live.subscribe().borrow().clone();
        let mut fleet: ::assistant::Fleet = live.keys().map(|sysid| (sysid.get(), None)).collect();
        for (sysid, vehicle) in registered.vehicles().iter() {
            fleet.insert(sysid.get(), Some(vehicle.name.as_str().to_owned()));
        }
        fleet
    }));
    (router, openapi)
}

/// The router the studio-link TLS listener serves: pairing and the sim
/// operations. Same store, accounts, and audit table as [`assemble`]'s;
/// none of its routes.
pub fn studio_link_router(
    store: Store,
    accounts: &Accounts,
    studio_link: &StudioLink,
    sim_host: &sim_host::SimHost,
) -> Router {
    studio_link.router(
        ApiContext::new(store, Arc::new(accounts.clone())),
        sim_host.routes(),
    )
}

type Document = Arc<OnceLock<Value>>;

fn gcs_routes(document: Document) -> Routes {
    Routes::new()
        .route(
            simi_http::handler!(openapi_json),
            RouteSpec {
                auth: Auth::Public,
                audit: Audit::NotAudited("read only"),
                assistant: AssistantClass::Forbidden,
            },
        )
        .with_state(document)
}

/// The OpenAPI document of every route this server serves.
#[utoipa::path(get, path = "/openapi.json", responses((status = 200, description = "The document", body = Object)))]
async fn openapi_json(State(document): State<Document>) -> Json<Value> {
    Json(
        document
            .get()
            .cloned()
            .expect("set before the server starts"),
    )
}

/// Files under `web_dir`. A path with no file falls back to `index.html`,
/// since the app routes on the client (`/gcs/ops`), except a missing asset
/// (`/gcs/assets/..` or a name with a dot), which is 404. Hashed assets
/// found are cached for good; everything else is revalidated.
fn app_files(
    web_dir: &Path,
) -> impl tower::Service<Request, Response = Response, Error = Infallible, Future: Send>
+ Clone
+ Send
+ Sync
+ 'static {
    let index = ServeFile::new(web_dir.join("index.html"));
    let spa = service_fn(move |request: Request| {
        let index = index.clone();
        async move {
            let path = request.uri().path();
            let is_file = path.starts_with("/assets/")
                || path
                    .rsplit('/')
                    .next()
                    .is_some_and(|name| name.contains('.'));
            if is_file {
                return Ok::<_, Infallible>(StatusCode::NOT_FOUND.into_response());
            }
            Ok(index.oneshot(request).await?.map(Body::new))
        }
    });
    let files = ServeDir::new(web_dir).fallback(spa);
    service_fn(move |request: Request| {
        let files = files.clone();
        async move {
            let hashed = request.uri().path().starts_with("/assets/");
            let mut response = files.oneshot(request).await?.map(Body::new);
            let immutable = hashed && response.status().is_success();
            let headers = response.headers_mut();
            headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static(if immutable {
                    "public, max-age=31536000, immutable"
                } else {
                    "no-cache"
                }),
            );
            headers.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
            Ok(response)
        }
    })
}

/// The `Host` names the server answers: loopback plus the configured
/// names, lowercased, IPv6 addresses in brackets.
#[derive(Debug, Clone)]
pub struct AllowedHosts(HashSet<String>);

impl AllowedHosts {
    pub fn new(configured: &[String]) -> AllowedHosts {
        let names = ["localhost", "127.0.0.1", "[::1]"]
            .into_iter()
            .map(str::to_owned)
            .chain(
                configured
                    .iter()
                    .map(|name| match name.parse::<Ipv6Addr>() {
                        Ok(ip) => format!("[{ip}]"),
                        Err(_) => name.to_ascii_lowercase(),
                    }),
            )
            .collect();
        AllowedHosts(names)
    }

    fn allows(&self, authority: &str) -> bool {
        let name = match authority.strip_prefix('[') {
            Some(rest) => match rest.split_once(']') {
                Some((ip, _)) => match ip.parse::<Ipv6Addr>() {
                    Ok(ip) => format!("[{ip}]"),
                    Err(_) => return false,
                },
                None => return false,
            },
            None => authority
                .split(':')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase(),
        };
        self.0.contains(&name)
    }
}

/// A request whose `Host` this server does not answer to.
struct HostNotAllowed;

impl DomainError for HostNotAllowed {
    fn code(&self) -> &'static str {
        "host_not_allowed"
    }

    fn status(&self) -> StatusCode {
        StatusCode::MISDIRECTED_REQUEST
    }

    fn situations() -> &'static [&'static str] {
        &[]
    }
}

/// DNS rebinding defense. A foreign page that points its own name at this
/// PC is same-origin with itself, so the Origin check passes it; its
/// requests still carry its own name in `Host`. The `Host` header wins over
/// the URI authority, as in the Origin check.
async fn check_host(
    State(hosts): State<Arc<AllowedHosts>>,
    request: Request,
    next: Next,
) -> Response {
    let authority = match request.headers().get(header::HOST) {
        Some(host) => host.to_str().ok(),
        None => request.uri().authority().map(http::uri::Authority::as_str),
    };
    if authority.is_some_and(|authority| hosts.allows(authority)) {
        next.run(request).await
    } else {
        ApiError::from(HostNotAllowed).into_response()
    }
}

/// Every error type the binary answers with, each with its `parity/error_semantics/table.tsv`
/// claims. `simi-gcs error-situations` prints them.
pub(crate) fn error_situations() -> Vec<simi_http::ErrorSituations> {
    let crates = [
        accounts::error_situations(),
        ::assistant::error_situations(),
        catalog::error_situations(),
        fleet_agent::error_situations(),
        fleet_config::error_situations(),
        fleet_deploy::error_situations(),
        fleet_models::error_situations(),
        fleet_registry::error_situations(),
        fleet_setup::error_situations(),
        ops_mission::error_situations(),
        ops_records::error_situations(),
        ops_vehicle::error_situations(),
        ops_video::error_situations(),
        simi_http::error_situations(),
    ];
    let own = vec![
        simi_http::situations_of::<HostNotAllowed>(),
        simi_http::situations_of::<detections::InvalidSysid>(),
        simi_http::situations_of::<links::LinksError>(),
        simi_http::situations_of::<platform::AdaptersUnavailable>(),
        simi_http::situations_of::<platform::audit::AuditError>(),
        simi_http::situations_of::<platform::backup::BackupError>(),
        simi_http::situations_of::<platform::backup::export::ExportError>(),
        simi_http::situations_of::<platform::first_run::FirstRunError>(),
        simi_http::situations_of::<platform::health::NotReady>(),
        simi_http::situations_of::<platform::inbox::InboxError>(),
        simi_http::situations_of::<platform::model_files::RestoreError>(),
        simi_http::situations_of::<platform::quit_check::LocalOnly>(),
        simi_http::situations_of::<platform::restore::RestoreError>(),
        simi_http::situations_of::<platform::retention::RetentionError>(),
        simi_http::situations_of::<platform::settings::SettingsError>(),
        simi_http::situations_of::<platform::upgrade_check::LocalOnly>(),
        simi_http::situations_of::<platform::vworld::VworldError>(),
        simi_http::situations_of::<reinspect::ReinspectError>(),
        simi_http::situations_of::<sim_host::SimHostError>(),
        simi_http::situations_of::<studio_link::StudioLinkError>(),
    ];
    crates.into_iter().flatten().chain(own).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_names_match_without_port_or_case() {
        let hosts = AllowedHosts::new(&["GCS-PC".to_owned(), "fe80::1".to_owned()]);
        for allowed in [
            "localhost",
            "localhost:8000",
            "127.0.0.1:8000",
            "[::1]:8000",
            "gcs-pc:8000",
            "[fe80:0::1]",
        ] {
            assert!(hosts.allows(allowed), "{allowed}");
        }
        for refused in [
            "evil.example",
            "localhost.evil.example:8000",
            "[::2]",
            "[::1",
            "",
        ] {
            assert!(!hosts.allows(refused), "{refused}");
        }
    }
}
