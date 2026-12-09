#![allow(dead_code)]

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fleet_deploy::{
    Artifact, Dispatch, DispatchError, Engine, EngineParts, Finish, Gate, Job, JobKindSpec,
    ObserveError, Progress, RolloutId, RolloutStatus, RolloutView, Transfer, TransferConfig,
    TransferRoute,
};
use ops_api::{
    Armed, ArmedBasis, ArmedGuard, Availabilities, Availability, FleetSnapshot, Fresh, GuardSite,
    IdentityState, LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid, SystemClock,
    VehicleOrigin, VehicleSnapshot, VehicleStates,
};
use rustls::pki_types::ServerName;
use sha2::{Digest, Sha256};
use simi_identity::{GcsIdentity, PinVerifier};
use simi_store::Store;
use simi_wire::signing::DeviceKey;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio_rustls::TlsConnector;

pub fn sysid(id: u8) -> Sysid {
    Sysid::new(id).unwrap()
}

/// The fleet as the armed guard sees it. A vehicle not set is unknown.
pub struct Vehicles {
    armed: Mutex<BTreeMap<u8, Armed>>,
    fleet: watch::Sender<FleetSnapshot>,
}

impl Vehicles {
    pub fn disarmed(ids: &[u8]) -> Arc<Vehicles> {
        let vehicles = Arc::new(Vehicles {
            armed: Mutex::new(BTreeMap::new()),
            fleet: watch::channel(FleetSnapshot::default()).0,
        });
        for &id in ids {
            vehicles.set(id, Armed::Disarmed);
        }
        vehicles
    }

    pub fn set(&self, id: u8, armed: Armed) {
        self.armed.lock().unwrap().insert(id, armed);
        self.publish();
    }

    fn publish(&self) {
        let now = Stamp::now();
        let armed = self.armed.lock().unwrap().clone();
        let fleet: BTreeMap<_, _> = armed
            .into_iter()
            .map(|(id, armed)| {
                let vehicle = VehicleSnapshot {
                    armed: Fresh::observed((armed, ArmedBasis::Telemetry), now),
                    ..VehicleSnapshot::unobserved(
                        sysid(id),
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
                (sysid(id), Arc::new(vehicle))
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

/// What a fake vehicle does with a job it gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Behavior {
    /// Downloads every artifact, checks its sha256, then succeeds.
    Succeed,
    /// Downloads, then fails.
    Fail,
    /// Takes the job and never finishes it.
    Hang,
    /// Takes the job and succeeds, but the answer to the send is lost.
    LoseReply,
}

#[derive(Debug, Clone)]
pub struct Sent {
    pub sysid: u8,
    pub ticket: Option<String>,
    pub base_url: Option<String>,
}

#[derive(Default)]
struct Vehicle {
    progress: Option<Progress>,
}

/// A job kind whose vehicles are in-process tasks that download over the
/// real TLS listener, pinned to the GCS key as a drone pins it.
pub struct FakeKind {
    pub pin: String,
    pub behavior: Mutex<HashMap<u8, Behavior>>,
    pub sent: Mutex<Vec<Sent>>,
    /// Bytes each vehicle downloaded, by artifact name, after its sha256
    /// matched.
    pub downloaded: Mutex<HashMap<(u8, String), Vec<u8>>>,
    vehicles: Arc<Mutex<HashMap<u8, Vehicle>>>,
}

impl FakeKind {
    pub fn new(pin: &str) -> Arc<FakeKind> {
        Arc::new(FakeKind {
            pin: pin.to_owned(),
            behavior: Mutex::new(HashMap::new()),
            sent: Mutex::new(Vec::new()),
            downloaded: Mutex::new(HashMap::new()),
            vehicles: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn behave(&self, id: u8, behavior: Behavior) {
        self.behavior.lock().unwrap().insert(id, behavior);
    }

    pub fn sent_to(&self) -> Vec<u8> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .map(|sent| sent.sysid)
            .collect()
    }

    fn set(vehicles: &Mutex<HashMap<u8, Vehicle>>, id: u8, progress: Progress) {
        vehicles.lock().unwrap().entry(id).or_default().progress = Some(progress);
    }
}

fn done(finish: Finish, word: &str, reason: Option<&str>) -> Progress {
    Progress::Done {
        finish,
        word: word.into(),
        reason: reason.map(Into::into),
        detail: String::new(),
    }
}

impl JobKindSpec for FakeKind {
    fn name(&self) -> &'static str {
        "fake"
    }

    fn gate(&self, _: &Job) -> Gate {
        Gate::Site(GuardSite::Ota)
    }

    fn dispatch<'a>(
        &'a self,
        send: Dispatch<'a>,
    ) -> fleet_deploy::BoxFuture<'a, Result<Progress, DispatchError>> {
        Box::pin(async move {
            let id = send.job.sysid.get();
            let ticket = send
                .ticket
                .as_ref()
                .map(|ticket| ticket.expose().to_owned());
            let base_url = send.base_url.map(str::to_owned);
            self.sent.lock().unwrap().push(Sent {
                sysid: id,
                ticket: ticket.clone(),
                base_url: base_url.clone(),
            });
            let behavior = self
                .behavior
                .lock()
                .unwrap()
                .get(&id)
                .copied()
                .unwrap_or(Behavior::Succeed);
            let working = Progress::Working {
                word: "downloading".into(),
                holds_slot: true,
            };
            Self::set(&self.vehicles, id, working.clone());
            if behavior == Behavior::Hang {
                return Ok(working);
            }
            let artifacts = send.job.artifacts.clone();
            let pin = self.pin.clone();
            let vehicles = Arc::clone(&self.vehicles);
            let mut fetched = Vec::new();
            let mut verdict = Ok(());
            for artifact in &artifacts {
                let (base, ticket) = (base_url.as_deref().unwrap(), ticket.as_deref().unwrap());
                match download(&pin, base, &artifact.url_path(), ticket, &[]).await {
                    Ok(reply) if reply.status == 200 => {
                        let sha256 = hex::encode(Sha256::digest(&reply.body));
                        if sha256 == artifact.sha256 {
                            fetched.push((artifact.name.clone(), reply.body));
                        } else {
                            verdict = Err("blob_hash_mismatch");
                        }
                    }
                    _ => verdict = Err("transfer_unreachable"),
                }
            }
            for (name, bytes) in fetched {
                self.downloaded.lock().unwrap().insert((id, name), bytes);
            }
            let end = match (verdict, behavior) {
                (Ok(()), Behavior::Succeed | Behavior::LoseReply) => {
                    done(Finish::Succeeded, "committed", None)
                }
                (Ok(()), _) => done(Finish::Failed, "failed", Some("test_failed")),
                (Err(reason), _) => done(Finish::Failed, "failed", Some(reason)),
            };
            Self::set(&vehicles, id, end);
            if behavior == Behavior::LoseReply {
                return Err(DispatchError::Unreachable);
            }
            Ok(working)
        })
    }

    fn observe<'a>(
        &'a self,
        job: &'a Job,
    ) -> fleet_deploy::BoxFuture<'a, Result<Progress, ObserveError>> {
        Box::pin(async move {
            self.vehicles
                .lock()
                .unwrap()
                .get(&job.sysid.get())
                .and_then(|vehicle| vehicle.progress.clone())
                .ok_or(ObserveError::NotFound)
        })
    }

    fn poll_interval(&self) -> Duration {
        Duration::from_millis(20)
    }
}

pub struct Reply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// One GET over TLS pinned to the GCS key `pin`, as a drone downloads.
pub async fn download(
    pin: &str,
    base_url: &str,
    path: &str,
    ticket: &str,
    extra: &[(&str, &str)],
) -> std::io::Result<Reply> {
    let addr: SocketAddr = base_url
        .strip_prefix("https://")
        .expect("https base url")
        .parse()
        .expect("ip:port base url");
    let config = PinVerifier::new(DeviceKey::parse(pin).unwrap()).client_config();
    let connector = TlsConnector::from(Arc::new(config));
    let tcp = TcpStream::connect(addr).await?;
    let mut tls = connector
        .connect(ServerName::try_from("gcs").unwrap(), tcp)
        .await?;
    let mut request = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {ticket}\r\nConnection: close\r\n"
    );
    for (name, value) in extra {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    tls.write_all(request.as_bytes()).await?;
    let mut raw = Vec::new();
    match tls.read_to_end(&mut raw).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof && !raw.is_empty() => {}
        Err(error) => return Err(error),
    }
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("a complete response head");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let body = raw[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .collect();
    Ok(Reply {
        status,
        headers,
        body,
    })
}

pub struct World {
    pub dir: tempfile::TempDir,
    pub store: Store,
    pub vehicles: Arc<Vehicles>,
    pub kind: Arc<FakeKind>,
    pub transfer: Transfer,
    pub engine: Engine,
    pub base_url: String,
    pub pin: String,
}

impl World {
    /// A listener on 127.0.0.1 only, and an engine with the fake kind.
    pub async fn new(disarmed: &[u8]) -> World {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("gcs.db")).unwrap();
        store.migrate(&[fleet_deploy::MIGRATIONS]).await.unwrap();
        let (identity, _) =
            GcsIdentity::load_or_create(&dir.path().join("gcs-identity.key")).unwrap();
        let transfer = Transfer::new(
            store.clone(),
            Arc::new(SystemClock),
            TransferConfig {
                binds: vec!["127.0.0.1:0".parse().unwrap()],
                advertised: Some("127.0.0.1".parse().unwrap()),
            },
        );
        transfer.serve(Arc::new(identity.tls_server_config()));
        let base_url = wait_for(|| transfer.base_url_for(fleet_deploy::TransferTarget::Real)).await;
        let vehicles = Vehicles::disarmed(disarmed);
        let kind = FakeKind::new(identity.public_key());
        let engine = Engine::open(EngineParts {
            store: store.clone(),
            guard: ArmedGuard::new(vehicles.clone(), Arc::new(SystemClock)),
            clock: Arc::new(SystemClock),
            transfer: transfer.clone(),
            kinds: vec![kind.clone()],
        })
        .await
        .unwrap();
        World {
            pin: identity.public_key().to_owned(),
            dir,
            store,
            vehicles,
            kind,
            transfer,
            engine,
            base_url,
        }
    }

    /// Writes `bytes` to a file and names it on `route`.
    pub fn artifact(&self, route: TransferRoute, name: &str, bytes: &[u8]) -> Artifact {
        let path: PathBuf = self.dir.path().join(format!("artifact-{name}"));
        std::fs::write(&path, bytes).unwrap();
        Artifact {
            route,
            name: name.into(),
            sha256: hex::encode(Sha256::digest(bytes)),
            size: bytes.len() as u64,
            path,
        }
    }

    pub async fn view(&self, id: &RolloutId) -> RolloutView {
        self.engine.rollout(id).await.unwrap().unwrap()
    }

    pub async fn until(&self, id: &RolloutId, done: impl Fn(&RolloutView) -> bool) -> RolloutView {
        for _ in 0..500 {
            let view = self.view(id).await;
            if done(&view) {
                return view;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "rollout never reached the expected state: {:?}",
            self.view(id).await
        );
    }

    pub async fn finished(&self, id: &RolloutId) -> RolloutView {
        self.until(id, |view| view.status == RolloutStatus::Finished)
            .await
    }

    pub fn db_files(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("gcs.db"))
            })
            .collect()
    }
}

pub async fn wait_for<T>(probe: impl Fn() -> Option<T>) -> T {
    for _ in 0..500 {
        if let Some(value) = probe() {
            return value;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out");
}

pub fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

pub fn read_all(paths: &[PathBuf]) -> Vec<u8> {
    paths.iter().flat_map(|path: &PathBuf| read(path)).collect()
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_default()
}
