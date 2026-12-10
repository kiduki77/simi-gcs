//! The fleet-config GCS over HTTP with fake companions, vehicles and links.

#![allow(dead_code)]

pub use std::collections::{BTreeMap, BTreeSet, VecDeque};
pub use std::sync::{Arc, Mutex};
pub use std::time::Duration;

pub use axum::Router;
pub use axum::body::Body;
pub use axum::http::{HeaderMap, Request, StatusCode, header};
pub use fleet_config::{
    AgentAnswer, Companion, Companions, LinkRefused, ModelLabels, ModelsUnavailable, OutgoingJob,
    Profiles, Provisioners, ProvisioningFailure, ProvisioningJobState, ProvisioningOrder,
    ProvisioningTiming, RunState, Runs, SendFailure, SigningLinks, SigningRoute, SigningTiming,
    Timing, Unreachable, VehicleConfigs, VehicleSignings, WorkProfiles,
};
pub use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, FleetSnapshot, Fresh,
    IdentityState, LinkEndpoint, LinkId, LinkState, Priority, RouteSummary, SigningObservations,
    SigningTable, Stamp, Sysid, SystemClock, VehicleKeys, VehicleOrigin, VehicleSnapshot,
    VehicleStates, VersionedKey,
};
pub use serde_json::{Value, json};
pub use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
pub use simi_secrets::{Secret, Secrets};
pub use simi_store::Store;
pub use simi_wire::config_digest::{ConfigDigest, DesiredConfig};
pub use tempfile::TempDir;
pub use tokio::sync::watch;
pub use tower::ServiceExt;

pub const PREFIX: &str = "/api/fleet/v1";
pub const ADMIN: &str = "admin";
pub const OPERATOR: &str = "operator";

pub fn document(sysid: u8) -> Value {
    json!({
        "schema_version": 1,
        "revision": 1,
        "digest": "edb839e32bbea3691237e00aad8eed36c0061ea48207836a19664bdb6fea6692",
        "vehicle": { "sysid": sysid, "name": format!("SIM-{sysid}"), "autopilot": "px4" },
        "fc": { "device": null, "baud": 921600 },
        "network": { "kind": "lan", "interface": null },
        "gcs": { "mode": "manual", "host": "127.0.0.1", "link_port": 14550, "discovery_port": 14549 },
        "video": { "enabled": false, "camera": "none", "camera_host": null, "rtsp_ingest_base": null },
        "rtk": { "enabled": false, "ntrip": null, "profile_name": null },
        "agent": { "port": 8765, "bind": "127.0.0.1" },
        "setup": { "mode": "simple", "completed_steps": [], "completed_at": null }
    })
}

pub fn digest_of(document: &Value) -> String {
    ConfigDigest::of(&DesiredConfig::from_json(document).unwrap())
        .unwrap()
        .to_string()
}

pub fn answer(status: u16, body: &Value) -> AgentAnswer {
    AgentAnswer {
        status,
        body: body.to_string().into_bytes(),
    }
}

pub fn job_status(status: &str) -> Value {
    json!({ "job_id": "agent-job", "status": status, "result": null, "error": null })
}

/// One companion: its document, the jobs it took, and whether it refuses pushes.
pub struct Agent {
    document: Value,
    jobs: BTreeMap<String, Value>,
    received: usize,
    refuse: bool,
    /// Installed secrets by reference: their versions, and every reference it was ever sent.
    installed: BTreeMap<String, (u64, String)>,
    pub sent_secrets: Vec<String>,
    /// The capability words it reports.
    pub capabilities: Vec<&'static str>,
    /// Its AI runtime runs the task profile its document holds. When false it keeps reporting no
    /// profile, as a runtime that never picked the change up.
    pub runs_profile: bool,
}

/// Paired companions by sysid, each applying pushes as the drone does. A MAVLink key a push
/// delivers goes to the vehicle's flight controller, which signs with it on the links. The third
/// field holds back the next `GET` of one path until the test lets it answer. A vehicle paired
/// once stays registered after it is unpaired.
#[derive(Default)]
pub struct Agents(
    pub Mutex<BTreeMap<u8, Agent>>,
    pub Arc<Links>,
    pub Mutex<Option<Hold>>,
    pub Mutex<BTreeSet<u8>>,
);

/// The next `GET` of `path` says it arrived on `reached` and answers once `release` fires.
pub struct Hold {
    pub path: &'static str,
    pub reached: tokio::sync::oneshot::Sender<()>,
    pub release: tokio::sync::oneshot::Receiver<()>,
}

impl Agents {
    pub fn pair(&self, sysid: u8) {
        self.3.lock().unwrap().insert(sysid);
        self.0.lock().unwrap().insert(
            sysid,
            Agent {
                document: document(sysid),
                jobs: BTreeMap::new(),
                received: 0,
                refuse: false,
                installed: BTreeMap::new(),
                sent_secrets: Vec::new(),
                capabilities: vec!["ai_task_profile", "ai_task_regions"],
                runs_profile: true,
            },
        );
    }

    pub fn with<T>(&self, sysid: u8, edit: impl FnOnce(&mut Agent) -> T) -> T {
        edit(self.0.lock().unwrap().get_mut(&sysid).unwrap())
    }

    /// Changes the vehicle's own document, as a local edit on the vehicle does.
    pub fn edit_document(&self, sysid: u8, edit: impl FnOnce(&mut Value)) {
        self.with(sysid, |agent| edit(&mut agent.document));
    }

    pub fn refuse(&self, sysid: u8) {
        self.0.lock().unwrap().get_mut(&sysid).unwrap().refuse = true;
    }

    pub fn received(&self, sysid: u8) -> usize {
        self.0.lock().unwrap()[&sysid].received
    }

    /// Holds back the next `GET` of `path`. Await the first receiver to know it arrived; send on
    /// the second to let it answer.
    pub fn hold(
        &self,
        path: &'static str,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (reached, arrived) = tokio::sync::oneshot::channel();
        let (go, release) = tokio::sync::oneshot::channel();
        *self.2.lock().unwrap() = Some(Hold {
            path,
            reached,
            release,
        });
        (arrived, go)
    }

    fn answer(&self, sysid: Sysid, path: &str) -> Result<AgentAnswer, Unreachable> {
        let agents = self.0.lock().unwrap();
        let agent = &agents[&sysid.get()];
        if path == "/api/v1/capabilities" {
            // As dxsky_ai/runtime.py reports it: revision 0 and no id without a profile.
            let profile = &agent.document["ai"]["task_profile"];
            let runtime = if agent.runs_profile && profile.is_object() {
                json!({ "state": "running", "profile_revision": profile["revision"],
                        "profile_id": profile["profile_id"] })
            } else {
                json!({ "state": "running", "profile_revision": 0, "profile_id": null })
            };
            Ok(answer(
                200,
                &json!({
                    "capabilities": agent.capabilities,
                    "ai": { "schema_version": 1,
                            "workloads": { "camera.detection": { "runtime": runtime } } },
                }),
            ))
        } else if path == "/api/v1/config" {
            Ok(answer(
                200,
                &json!({
                    "digest": digest_of(&agent.document),
                    "document": agent.document,
                    "document_error": null,
                    "secrets_meta": agent.installed.iter().map(|(reference, (version, digest))| {
                        (reference.clone(), json!({
                            "version": version,
                            "installed_digest": digest,
                        }))
                    }).collect::<serde_json::Map<_, _>>(),
                    "push_enabled": true,
                    "runtime": null,
                }),
            ))
        } else {
            let request = path.strip_prefix("/api/v1/config/requests/").unwrap();
            Ok(match agent.jobs.get(request) {
                Some(status) => answer(200, status),
                None => answer(404, &json!({ "detail": { "code": "job_not_found" } })),
            })
        }
    }

    pub fn unpair(&self, sysid: u8) {
        self.0.lock().unwrap().remove(&sysid);
    }

    pub fn sent_secrets(&self, sysid: u8) -> Vec<String> {
        self.0.lock().unwrap()[&sysid].sent_secrets.clone()
    }

    pub fn document_of(&self, sysid: u8) -> Value {
        self.0.lock().unwrap()[&sysid].document.clone()
    }

    pub fn name(&self, sysid: u8) -> String {
        self.0.lock().unwrap()[&sysid].document["vehicle"]["name"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

impl Companions for Agents {
    fn companion(&self, sysid: Sysid) -> BoxFuture<'_, Option<Companion>> {
        let found = self
            .0
            .lock()
            .unwrap()
            .contains_key(&sysid.get())
            .then(|| Companion {
                device_id: format!("dev-{}", sysid.get()),
                keys: "pk/ek/1".to_owned(),
                name: format!("drone-{}", sysid.get()),
            });
        Box::pin(async move { found })
    }

    fn registered(&self, sysid: Sysid) -> bool {
        self.3.lock().unwrap().contains(&sysid.get())
    }

    fn get(&self, sysid: Sysid, path: String) -> BoxFuture<'_, Result<AgentAnswer, Unreachable>> {
        let held = {
            let mut hold = self.2.lock().unwrap();
            match hold.take() {
                Some(held) if held.path == path => Some(held),
                other => {
                    *hold = other;
                    None
                }
            }
        };
        if let Some(Hold {
            reached, release, ..
        }) = held
        {
            let _ = reached.send(());
            return Box::pin(async move {
                let _ = release.await;
                self.answer(sysid, &path)
            });
        }
        let answered = self.answer(sysid, &path);
        Box::pin(async move { answered })
    }

    fn create_job(
        &self,
        sysid: Sysid,
        job: OutgoingJob,
    ) -> BoxFuture<'_, Result<AgentAnswer, SendFailure>> {
        let mut agents = self.0.lock().unwrap();
        let agent = agents.get_mut(&sysid.get()).unwrap();
        agent.received += 1;
        let answered = if agent.refuse {
            Ok(answer(409, &json!({ "detail": { "code": "not_allowed" } })))
        } else {
            agent.document = job.document.clone();
            for (reference, value, version) in &job.secrets {
                agent.sent_secrets.push(reference.clone());
                let digest = self.secret_digest(reference, value);
                agent
                    .installed
                    .insert(reference.clone(), (*version, digest));
                if reference.starts_with("secret://mavlink/") {
                    self.1.fc_signs(sysid.get(), *version as u32);
                }
            }
            let succeeded = job_status("succeeded");
            agent.jobs.insert(job.request_id.clone(), succeeded.clone());
            Ok(answer(202, &succeeded))
        };
        Box::pin(async move { answered })
    }

    fn secret_digest(&self, reference: &str, value: &Secret) -> String {
        let value = value.expose();
        format!("sha:{reference}:{}", &value[..value.len().min(6)])
    }
}

/// The fleet as appendix B reads it. Every vehicle heartbeats twice a second, as over a live
/// link, so its armed sample stays fresh however slow the machine running the test is.
pub struct Vehicles {
    fleet: watch::Sender<FleetSnapshot>,
    armed: Mutex<BTreeMap<u8, Armed>>,
}

impl Vehicles {
    pub fn new() -> Arc<Vehicles> {
        let vehicles = Arc::new(Vehicles {
            fleet: watch::channel(FleetSnapshot::default()).0,
            armed: Mutex::new(BTreeMap::new()),
        });
        let heartbeat = Arc::downgrade(&vehicles);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                let Some(vehicles) = heartbeat.upgrade() else {
                    return;
                };
                vehicles.publish();
            }
        });
        vehicles
    }

    pub fn set(&self, id: u8, armed: Armed) {
        self.armed.lock().unwrap().insert(id, armed);
        self.publish();
    }

    pub fn forget(&self, id: u8) {
        self.armed.lock().unwrap().remove(&id);
        self.publish();
    }

    fn publish(&self) {
        let now = Stamp::now();
        let armed = self.armed.lock().unwrap().clone();
        let fleet: BTreeMap<_, _> = armed
            .into_iter()
            .map(|(id, armed)| {
                let sysid = Sysid::new(id).unwrap();
                let vehicle = VehicleSnapshot {
                    armed: Fresh::observed((armed, ArmedBasis::Telemetry), now),
                    ..VehicleSnapshot::unobserved(
                        sysid,
                        VehicleOrigin::Real,
                        LinkState::Alive {
                            route: RouteSummary {
                                link: LinkId::new(1),
                                autopilot_component: 1,
                                priority: Priority(10),
                                signed: false,
                            },
                            last_heartbeat: now,
                        },
                        IdentityState::Ok,
                        Availabilities::from_fn(|_| Availability::Allowed),
                        now,
                    )
                };
                (sysid, Arc::new(vehicle))
            })
            .collect();
        self.fleet.send_replace(Arc::new(fleet));
    }
}

impl VehicleStates for Vehicles {
    fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
        self.fleet.borrow().get(&sysid).cloned()
    }

    fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
        self.fleet.subscribe()
    }
}

pub struct FakeAuth;

impl Authenticator for FakeAuth {
    fn identify<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
        let actor = headers
            .get("x-test-actor")
            .and_then(|value| value.to_str().ok())
            .map(|name| Actor::User {
                id: 1,
                username: name.to_owned(),
                role: if name == ADMIN {
                    Role::Admin
                } else {
                    Role::Operator
                },
            });
        Box::pin(async move { Ok(actor) })
    }

    fn session_ended(&self, _: &Actor, _: &HeaderMap) -> BoxFuture<'static, ()> {
        Box::pin(std::future::pending())
    }
}

/// The links as signing sees them: the table they verify with and what they saw each vehicle's
/// flight controller sign with.
#[derive(Default)]
pub struct Links {
    pub table: Mutex<SigningTable>,
    seen: watch::Sender<SigningObservations>,
    /// SETUP_SIGNING sent: `(sysid, key version)`.
    pub setups: Mutex<Vec<(u8, u32)>>,
    /// Flight controllers that never sign with a key they get.
    pub deaf: Mutex<BTreeSet<u8>>,
    /// The links refuse SETUP_SIGNING.
    pub refuse: Mutex<bool>,
    /// Every route runs over a network link, not a cable.
    pub network: Mutex<bool>,
    /// Keys retired at once: `(sysid, through version)`.
    pub retired: Mutex<Vec<(u8, u32)>>,
}

impl Links {
    pub fn fc_signs(&self, sysid: u8, version: u32) {
        if self.deaf.lock().unwrap().contains(&sysid) {
            return;
        }
        let sysid = Sysid::new(sysid).unwrap();
        self.seen.send_modify(|seen| {
            let entry = seen.entry(sysid).or_default();
            entry.signed_with = Some((version, Stamp::now()));
            entry.counts.verified += 1;
        });
    }

    /// The vehicle's keys in the table, `None` when it is not there or its key is missing.
    pub fn entry(&self, sysid: u8) -> Option<VehicleKeys> {
        self.signing(sysid)?.keys().cloned()
    }

    pub fn signing(&self, sysid: u8) -> Option<ops_api::VehicleSigning> {
        self.table
            .lock()
            .unwrap()
            .get(&Sysid::new(sysid).unwrap())
            .cloned()
    }

    fn endpoint(&self) -> LinkEndpoint {
        if *self.network.lock().unwrap() {
            LinkEndpoint::UdpClient {
                host: ops_api::Host::new("10.0.0.5").unwrap(),
                port: std::num::NonZeroU16::new(14550).unwrap(),
            }
        } else {
            LinkEndpoint::Serial {
                device: ops_api::SerialDevice::new("COM3").unwrap(),
                baud: ops_api::Baud::new(57_600).unwrap(),
            }
        }
    }
}

impl SigningLinks for Links {
    fn set_signing(&self, table: SigningTable) -> BoxFuture<'_, Result<(), LinkRefused>> {
        *self.table.lock().unwrap() = table;
        Box::pin(async { Ok(()) })
    }

    fn observations(&self) -> watch::Receiver<SigningObservations> {
        self.seen.subscribe()
    }

    fn route(&self, _: Sysid) -> BoxFuture<'_, Option<SigningRoute>> {
        let route = SigningRoute {
            link: LinkId::new(1),
            endpoint: self.endpoint(),
        };
        Box::pin(async move { Some(route) })
    }

    fn retire(&self, sysid: Sysid, version: u32) -> BoxFuture<'_, Result<(), LinkRefused>> {
        self.retired.lock().unwrap().push((sysid.get(), version));
        Box::pin(async { Ok(()) })
    }

    fn setup_signing(
        &self,
        sysid: Sysid,
        key: VersionedKey,
        _: LinkId,
    ) -> BoxFuture<'_, Result<(), LinkRefused>> {
        let refused = *self.refuse.lock().unwrap();
        if !refused {
            self.setups.lock().unwrap().push((sysid.get(), key.version));
            self.fc_signs(sysid.get(), key.version);
        }
        Box::pin(async move { if refused { Err(LinkRefused) } else { Ok(()) } })
    }
}

pub const SIGNING_FAST: SigningTiming = SigningTiming {
    fc_within: Duration::from_millis(500),
    resume_every: Duration::from_millis(50),
};

pub const FAST: Timing = Timing {
    follow_for: Duration::from_millis(600),
    poll_every: Duration::from_millis(20),
    received_within: Duration::from_millis(100),
};

/// Companion provisioning as the agents do it: each offers `link` and `ntrip` and the
/// `wifi_profile` `field-wifi` and the `vpn` `field-vpn`, runs one job per `request_id`, and runs each job to `succeeded`
/// unless told to fail it.
pub struct FakeProvisioning {
    agents: Arc<Agents>,
    /// `(sysid, request_id, order)` of every job started.
    pub started: Mutex<Vec<(u8, String, ProvisioningOrder)>>,
    pub fail_with: Mutex<Option<String>>,
    /// The `request_id` of every start asked for, the repeated ones too.
    pub asked: Mutex<Vec<String>>,
    /// Failures that replace the next start answers, in order, after the job has started.
    pub start_faults: Mutex<VecDeque<ProvisioningFailure>>,
    /// Failures that replace the next job status answers, in order.
    pub job_faults: Mutex<VecDeque<ProvisioningFailure>>,
    pub job_asks: Mutex<u32>,
}

impl FakeProvisioning {
    fn paired(&self, sysid: Sysid) -> Result<(), ProvisioningFailure> {
        if self.agents.0.lock().unwrap().contains_key(&sysid.get()) {
            Ok(())
        } else {
            Err(ProvisioningFailure::DeviceNotPaired)
        }
    }

    fn offers(order: &ProvisioningOrder) -> Result<(), ProvisioningFailure> {
        let missing = order
            .profile_refs
            .iter()
            .find(|(kind, reference)| {
                ![
                    ("wifi_profile", "field-wifi"),
                    ("lte_apn", "field-lte"),
                    ("vpn", "field-vpn"),
                ]
                .contains(&(kind.as_str(), reference.as_str()))
            })
            .map(|(kind, _)| kind.clone())
            .or_else(|| {
                order
                    .services
                    .iter()
                    .find(|service| !["link", "ntrip"].contains(&service.as_str()))
                    .cloned()
            });
        match missing {
            Some(capability) => Err(ProvisioningFailure::CapabilityMissing { capability }),
            None => Ok(()),
        }
    }
}

impl Provisioners for FakeProvisioning {
    fn preview(
        &self,
        sysid: Sysid,
        order: ProvisioningOrder,
    ) -> BoxFuture<'_, Result<Vec<String>, ProvisioningFailure>> {
        let answer = self
            .paired(sysid)
            .and_then(|()| Self::offers(&order))
            .map(|()| {
                order
                    .profile_refs
                    .iter()
                    .map(|(kind, reference)| format!("{kind}:{reference}"))
                    .chain(order.services.iter().map(|service| format!("{service}:")))
                    .collect()
            });
        Box::pin(async move { answer })
    }

    fn start(
        &self,
        sysid: Sysid,
        request_id: String,
        order: ProvisioningOrder,
    ) -> BoxFuture<'_, Result<String, ProvisioningFailure>> {
        self.asked.lock().unwrap().push(request_id.clone());
        let answer = self
            .paired(sysid)
            .and_then(|()| Self::offers(&order))
            .map(|()| {
                let mut started = self.started.lock().unwrap();
                let index = match started.iter().position(|(_, id, _)| *id == request_id) {
                    Some(index) => index,
                    None => {
                        started.push((sysid.get(), request_id, order));
                        started.len() - 1
                    }
                };
                format!("job{}", index + 1)
            })
            .and_then(|job| match self.start_faults.lock().unwrap().pop_front() {
                Some(fault) => Err(fault),
                None => Ok(job),
            });
        Box::pin(async move { answer })
    }

    fn job(
        &self,
        sysid: Sysid,
        _: String,
    ) -> BoxFuture<'_, Result<ProvisioningJobState, ProvisioningFailure>> {
        *self.job_asks.lock().unwrap() += 1;
        if let Some(fault) = self.job_faults.lock().unwrap().pop_front() {
            return Box::pin(async { Err(fault) });
        }
        let answer = self
            .paired(sysid)
            .map(|()| match self.fail_with.lock().unwrap().clone() {
                Some(code) => ProvisioningJobState::Failed { code },
                None => ProvisioningJobState::Succeeded,
            });
        Box::pin(async move { answer })
    }
}

/// Registered models by sha256 and their labels.
#[derive(Default)]
pub struct FakeModels(pub Mutex<BTreeMap<String, Vec<String>>>);

impl ModelLabels for FakeModels {
    fn labels(
        &self,
        sha256: String,
    ) -> BoxFuture<'_, Result<Option<Vec<String>>, ModelsUnavailable>> {
        let labels = self.0.lock().unwrap().get(&sha256).cloned();
        Box::pin(async move { Ok(labels) })
    }
}

pub struct Gcs {
    pub router: Router,
    pub store: Store,
    pub runs: Runs,
    pub configs: VehicleConfigs,
    pub work_profiles: WorkProfiles,
    pub models: Arc<FakeModels>,
    pub signings: VehicleSignings,
    pub links: Arc<Links>,
    pub agents: Arc<Agents>,
    pub provisioning: Arc<FakeProvisioning>,
    pub vehicles: Arc<Vehicles>,
    pub dir: TempDir,
}

impl Gcs {
    pub async fn open(dir: TempDir, agents: Arc<Agents>, vehicles: Arc<Vehicles>) -> Gcs {
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store
            .migrate(&[simi_http::MIGRATIONS, fleet_config::MIGRATIONS])
            .await
            .unwrap();
        let secrets = Secrets::open(dir.path().join("gcs-secrets.json")).unwrap();
        let profiles = Profiles::open(store.clone(), secrets).await.unwrap();
        let guard = ArmedGuard::new(vehicles.clone(), Arc::new(SystemClock));
        let configs =
            VehicleConfigs::open(store.clone(), profiles.clone(), agents.clone(), guard, FAST)
                .await
                .unwrap();
        let links = agents.1.clone();
        let signings = VehicleSignings::open(
            store.clone(),
            profiles.clone(),
            configs.clone(),
            links.clone(),
            SIGNING_FAST,
        )
        .await
        .unwrap();
        let provisioning = Arc::new(FakeProvisioning {
            agents: agents.clone(),
            started: Mutex::new(Vec::new()),
            fail_with: Mutex::new(None),
            asked: Mutex::new(Vec::new()),
            start_faults: Mutex::new(VecDeque::new()),
            job_faults: Mutex::new(VecDeque::new()),
            job_asks: Mutex::new(0),
        });
        let runs = Runs::open(
            store.clone(),
            configs.clone(),
            profiles.clone(),
            signings.clone(),
            provisioning.clone(),
            ProvisioningTiming {
                follow_for: Duration::from_millis(500),
                poll_every: Duration::from_millis(20),
            },
        )
        .await
        .unwrap();
        let models = Arc::new(FakeModels::default());
        let work_profiles = WorkProfiles::new(store.clone(), configs.clone(), models.clone());
        let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
            .nest(PREFIX, profiles.routes())
            .nest(PREFIX, work_profiles.routes())
            .nest(PREFIX, configs.routes())
            .nest(PREFIX, runs.routes())
            .nest(PREFIX, signings.routes())
            .into_parts();
        Gcs {
            router,
            store,
            runs,
            configs,
            work_profiles,
            models,
            signings,
            links,
            agents,
            provisioning,
            vehicles,
            dir,
        }
    }

    /// The same GCS after a restart.
    pub async fn restart(self) -> Gcs {
        self.store.clone().close().await.unwrap();
        let Gcs {
            router,
            store,
            runs,
            configs,
            work_profiles,
            models,
            signings,
            links,
            agents,
            provisioning,
            vehicles,
            dir,
        } = self;
        drop((router, store, runs, signings, links, provisioning));
        drop((configs, work_profiles, models));
        Gcs::open(dir, agents, vehicles).await
    }

    /// Vehicles 1, 2 and 3 paired at one site, disarmed and fresh. Returns the site id.
    pub async fn with_site() -> (Gcs, Value) {
        let agents = Arc::new(Agents::default());
        let vehicles = Vehicles::new();
        for sysid in [1, 2, 3] {
            agents.pair(sysid);
            vehicles.set(sysid, Armed::Disarmed);
        }
        let gcs = Gcs::open(TempDir::new().unwrap(), agents, vehicles).await;
        let (status, site) = gcs
            .call(
                ADMIN,
                "POST",
                "/site-profiles",
                Some(json!({ "name": "Field", "video_enabled": false })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{site}");
        for sysid in [1, 2, 3] {
            let (status, body) = gcs
                .call(
                    ADMIN,
                    "PUT",
                    &format!("/vehicles/{sysid}/site-profile"),
                    Some(json!({ "site_profile": site["id"] })),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        (gcs, site["id"].clone())
    }

    pub async fn call(
        &self,
        actor: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!("{PREFIX}{path}"))
            .header(header::HOST, "localhost")
            .header("x-test-actor", actor);
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        }
        .unwrap();
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    pub async fn preview(&self, site: &Value) -> Value {
        let (status, preview) = self
            .call(
                OPERATOR,
                "POST",
                "/runs/preview",
                Some(json!({ "kind": "site_profile_push", "site_profile": site })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{preview}");
        preview
    }

    pub async fn start(&self, plan: &Value) -> (StatusCode, Value) {
        self.start_acknowledging(plan, &[]).await
    }

    /// Starts the plan, letting these vehicles' keys cross a network link in the clear.
    pub async fn start_acknowledging(&self, plan: &Value, sysids: &[u8]) -> (StatusCode, Value) {
        self.call(
            ADMIN,
            "POST",
            "/runs",
            Some(json!({ "plan_id": plan["plan_id"], "acknowledge_plaintext_key": sysids })),
        )
        .await
    }

    /// Starts the plan, confirming that it may cut the link the GCS reaches a vehicle over.
    pub async fn start_confirming_link_change(&self, plan: &Value) -> (StatusCode, Value) {
        self.call(
            ADMIN,
            "POST",
            "/runs",
            Some(json!({ "plan_id": plan["plan_id"], "confirm_link_change": true })),
        )
        .await
    }

    /// The run once it ends, as `GET /runs/{id}` shows it.
    pub async fn ended(&self, run: &Value) -> Value {
        let mut latest = self.runs.subscribe();
        let id = run["run_id"].as_str().unwrap().to_owned();
        tokio::time::timeout(
            Duration::from_secs(10),
            latest.wait_for(|run| {
                run.as_ref()
                    .is_some_and(|run| run.run_id == id && run.state != RunState::Running)
            }),
        )
        .await
        .expect("the run ends")
        .unwrap();
        let (status, run) = self
            .call(OPERATOR, "GET", &format!("/runs/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{run}");
        run
    }

    pub async fn audit_params(&self, kind: &'static str) -> Vec<Value> {
        self.store
            .read(move |conn| {
                let mut statement =
                    conn.prepare("SELECT params_json FROM audit_events WHERE kind = ?1")?;
                let rows = statement
                    .query_map([kind], |row| row.get::<_, String>(0))?
                    .map(|text| serde_json::from_str(&text.unwrap()).unwrap())
                    .collect();
                Ok::<_, simi_store::StoreError>(rows)
            })
            .await
            .unwrap()
    }
}

pub fn verdicts(preview: &Value) -> Vec<(u64, String)> {
    preview["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|target| {
            let verdict = match target["verdict"].as_str().unwrap() {
                "included" => "included".to_owned(),
                _ => target["reason"].as_str().unwrap().to_owned(),
            };
            (target["sysid"].as_u64().unwrap(), verdict)
        })
        .collect()
}

pub fn outcomes(run: &Value) -> Vec<(u64, String)> {
    run["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| {
            let outcome = step["outcome"].as_str().unwrap();
            let shown = match step["code"].as_str() {
                Some(code) => format!("{outcome}:{code}"),
                None => outcome.to_owned(),
            };
            (step["sysid"].as_u64().unwrap(), shown)
        })
        .collect()
}
