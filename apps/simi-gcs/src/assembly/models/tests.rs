use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use accounts::service_token::{NewServiceToken, TokenScope};
use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signer as _, SigningKey};
use fleet_models::{
    Asked, CertificateFingerprint, Observed, RecordSigners, Refreshed, SignerTrust, Target,
    VehicleAi, VehicleFacts, VehicleKind,
};
use fleet_registry::{ClaimedDevice, Device, DevicePairing, EnrollRequest, RegistryError};
use ops_api::Sysid;
use record_api::model_validation::{
    Condition, CriteriaRef, FidelityAxis, ModelSubject, ModelValidation, RecordStatus, StudioRun,
    ValidationEntry,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use simi_http::{Actor, Api, ApiContext, AssistantClass, Audit, Auth, Role};
use tempfile::TempDir;
use tokio::time::Instant;
use tower::ServiceExt;

use super::*;
use crate::assembly::stream::tests::{Served, call, fleet_of, login, serve_with};

const PER_VEHICLE: Duration = Duration::from_secs(2);
const OVERALL: Duration = Duration::from_secs(5);
const FROM: &str = "127.0.0.1:50000";

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

pub(crate) fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn admin() -> Actor {
    Actor::User {
        id: 1,
        username: "admin".to_owned(),
        role: Role::Admin,
    }
}

/// A capability body as an agent sends it, told apart by its runtime version.
fn report_body(runtime: &str) -> Vec<u8> {
    json!({
        "capabilities": ["ai_deploy"],
        "compute": { "board": "orin-nx", "memory_mb": 15872 },
        "ai": {
            "schema_version": 1,
            "runtime_version": runtime,
            "simulated": false,
            "backends": [{ "name": "onnxruntime", "version": "1.20.1" }],
            "storage": { "free_mb": 40960, "used_mb": 118 }
        }
    })
    .to_string()
    .into_bytes()
}

fn answered(runtime: &str) -> CapabilityAnswer {
    CapabilityAnswer::Answered {
        status: 200,
        body: report_body(runtime),
    }
}

/// The runtime version of a `Seen` report, `None` for anything else.
fn runtime_of(observed: &Observed) -> Option<String> {
    match observed {
        Observed::Seen { report, .. } => {
            report.ai.as_ref().and_then(|ai| ai.runtime_version.clone())
        }
        _ => None,
    }
}

fn seen_at(observed: &Observed) -> (i64, Duration) {
    match observed {
        Observed::Seen { at_ms, age, .. } => (*at_ms, *age),
        other => panic!("expected a seen report, got {other:?}"),
    }
}

fn wall_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

#[derive(Clone)]
struct Script {
    answer: CapabilityAnswer,
    delay: Duration,
}

/// Agents that answer per address as scripted, after the scripted delay on the tokio clock.
#[derive(Default)]
pub(crate) struct FakeAgents {
    scripts: Mutex<HashMap<SocketAddr, Script>>,
    calls: Mutex<Vec<SocketAddr>>,
    in_flight: AtomicUsize,
    peak: AtomicUsize,
}

struct InFlight<'a>(&'a AtomicUsize);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl FakeAgents {
    pub(crate) fn script(&self, companion: &Companion, answer: CapabilityAnswer, delay: Duration) {
        self.scripts
            .lock()
            .unwrap()
            .insert(companion.address, Script { answer, delay });
    }

    pub(crate) fn calls_to(&self, address: SocketAddr) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|called| **called == address)
            .count()
    }

    fn total_calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn forget_calls(&self) {
        self.calls.lock().unwrap().clear();
    }

    fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }

    /// What a refresh must report for `address` from what this fake saw: never asked, cut at the
    /// per-vehicle limit, or the scripted answer.
    fn expected(&self, address: SocketAddr) -> Asked {
        if self.calls_to(address) == 0 {
            return Asked::NotAsked;
        }
        let script = self.scripts.lock().unwrap()[&address].clone();
        if script.delay >= PER_VEHICLE {
            return Asked::TimedOut;
        }
        match script.answer {
            CapabilityAnswer::Answered { .. } => Asked::Reached,
            CapabilityAnswer::Unreachable => Asked::Unreachable,
        }
    }
}

impl CapabilityAgents for FakeAgents {
    fn capabilities(&self, agent: PairedAgent) -> BoxFuture<'_, CapabilityAnswer> {
        Box::pin(async move {
            let script = self
                .scripts
                .lock()
                .unwrap()
                .get(&agent.address)
                .cloned()
                .unwrap_or_else(|| panic!("no agent scripted at {}", agent.address));
            self.calls.lock().unwrap().push(agent.address);
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            let _in_flight = InFlight(&self.in_flight);
            tokio::time::sleep(script.delay).await;
            script.answer
        })
    }
}

/// A companion as the registry stores it after pairing.
pub(crate) struct Companion {
    device_id: String,
    pub(crate) address: SocketAddr,
    public_key: String,
}

pub(crate) fn companion(n: u16) -> Companion {
    let mut seed = [7u8; 32];
    seed[..2].copy_from_slice(&n.to_le_bytes());
    let public_key =
        URL_SAFE_NO_PAD.encode(SigningKey::from_bytes(&seed).verifying_key().to_bytes());
    let address: SocketAddr = format!("127.0.0.1:{}", 40_000 + n).parse().unwrap();
    let device_id = PairedAgent::parse(&address.to_string(), &public_key)
        .expect("a valid companion key")
        .device
        .device_id()
        .to_owned();
    Companion {
        device_id,
        address,
        public_key,
    }
}

/// A drone that accepts the claim and answers with `claimed`.
struct Claim(ClaimedDevice);

impl DevicePairing for Claim {
    fn code_digest(&self, _: &str) -> Option<[u8; 32]> {
        Some([1; 32])
    }

    fn pair<'a>(
        &'a self,
        _: SocketAddr,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<ClaimedDevice, RegistryError>> {
        let claimed = self.0.clone();
        Box::pin(async move { Ok(claimed) })
    }

    fn paired_with_us<'a>(&'a self, _: SocketAddr, _: &'a Device) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
}

/// A real registry on its own store, and the facts adapter over it with fake agents.
pub(crate) struct Fleet {
    pub(crate) registry: Registry,
    pub(crate) agents: Arc<FakeAgents>,
    facts: RegistryFacts,
    _store: Store,
    _dir: TempDir,
}

pub(crate) async fn fleet() -> Fleet {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, fleet_registry::MIGRATIONS])
        .await
        .unwrap();
    let registry = Registry::open(store.clone()).await.unwrap();
    let agents = Arc::new(FakeAgents::default());
    let facts = RegistryFacts::new(registry.clone(), agents.clone());
    Fleet {
        registry,
        agents,
        facts,
        _store: store,
        _dir: dir,
    }
}

fn enroll_request(sysid: u8, device_id: &str, address: SocketAddr) -> EnrollRequest {
    EnrollRequest {
        device_id: device_id.to_owned(),
        address: address.to_string(),
        pairing_code: "ABCDE-FGHJK".to_owned(),
        sysid: Some(sysid),
        name: Some(format!("drone-{sysid}")),
        hardware: None,
    }
}

fn claim(public_key: &str, sysid: u8) -> Claim {
    Claim(ClaimedDevice {
        public_key: public_key.to_owned(),
        encryption_key: format!("enc-{sysid}"),
        encryption_key_epoch: 1,
        declared_sysid: Some(sysid),
    })
}

impl Fleet {
    async fn enroll_device(&self, sysid: u8, device_id: &str, address: SocketAddr, key: &str) {
        self.registry
            .enroll(
                enroll_request(sysid, device_id, address),
                &claim(key, sysid),
                admin(),
            )
            .await
            .unwrap_or_else(|error| panic!("enroll {sysid}: {error:?}"));
    }

    pub(crate) async fn enroll(&self, sysid: u8, companion: &Companion) {
        self.enroll_device(
            sysid,
            &companion.device_id,
            companion.address,
            &companion.public_key,
        )
        .await;
    }

    async fn enroll_sim(&self, sysid: u8, companion: &Companion) {
        self.registry
            .enroll_sim(
                enroll_request(sysid, &companion.device_id, companion.address),
                "lab studio".to_owned(),
                "run-1".to_owned(),
                &claim(&companion.public_key, sysid),
                Actor::Service {
                    name: "lab studio".to_owned(),
                    scope: simi_http::Scope::SimAttach,
                },
            )
            .await
            .unwrap_or_else(|error| panic!("enroll sim {sysid}: {error:?}"));
    }

    async fn without_companion(&self, sysid: u8) {
        self.registry
            .patch(
                Sysid::new(sysid).unwrap(),
                fleet_registry::RegistryPatch {
                    name: Some(format!("drone-{sysid}")),
                    ..fleet_registry::RegistryPatch::default()
                },
                admin(),
            )
            .await
            .unwrap();
    }

    async fn refresh(&self) -> Refreshed {
        self.facts
            .refresh(PER_VEHICLE, OVERALL)
            .await
            .expect("the registry answers")
    }

    async fn known(&self) -> Vec<VehicleAi> {
        self.facts.known().await.expect("the registry answers")
    }
}

fn row(rows: &Refreshed, sysid: u8) -> &(VehicleAi, Option<Asked>) {
    rows.iter()
        .find(|(vehicle, _)| vehicle.sysid == sysid)
        .unwrap_or_else(|| panic!("no row for {sysid}"))
}

fn known_row(rows: &[VehicleAi], sysid: u8) -> &VehicleAi {
    rows.iter()
        .find(|vehicle| vehicle.sysid == sysid)
        .unwrap_or_else(|| panic!("no row for {sysid}"))
}

#[tokio::test]
async fn refresh_reports_each_vehicle_outcome() {
    let fleet = fleet().await;
    let (reached, unreachable, slow) = (companion(1), companion(2), companion(3));
    fleet.enroll(1, &reached).await;
    fleet.enroll(2, &unreachable).await;
    fleet.enroll(3, &slow).await;
    fleet.without_companion(4).await;
    fleet
        .agents
        .script(&reached, answered("1.0-reached"), ms(100));
    fleet
        .agents
        .script(&unreachable, CapabilityAnswer::Unreachable, ms(100));
    fleet.agents.script(&slow, answered("1.0-slow"), secs(3));

    tokio::time::pause();
    let started = Instant::now();
    let rows = fleet.refresh().await;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= PER_VEHICLE && elapsed < secs(3),
        "the slow agent is cut at 2 s: {elapsed:?}"
    );
    assert_eq!(
        rows.len(),
        4,
        "every registered vehicle has a row: {rows:?}"
    );

    let (vehicle, asked) = row(&rows, 1);
    assert_eq!(*asked, Some(Asked::Reached));
    assert_eq!(
        runtime_of(&vehicle.observed).as_deref(),
        Some("1.0-reached")
    );
    assert_eq!(vehicle.origin, VehicleKind::Real);
    assert_eq!(vehicle.name.as_deref(), Some("drone-1"));
    let (vehicle, asked) = row(&rows, 2);
    assert_eq!(*asked, Some(Asked::Unreachable));
    assert_eq!(vehicle.observed, Observed::Never);
    let (vehicle, asked) = row(&rows, 3);
    assert_eq!(*asked, Some(Asked::TimedOut));
    assert_eq!(vehicle.observed, Observed::Never);
    let (vehicle, asked) = row(&rows, 4);
    assert_eq!(*asked, None, "a vehicle without a companion is not asked");
    assert_eq!(vehicle.observed, Observed::NoCompanion);
    assert_eq!(
        fleet.agents.total_calls(),
        3,
        "one ask per paired companion"
    );
    let (first_at, first_age) = seen_at(&row(&rows, 1).0.observed);

    tokio::time::resume();
    let fillers: Vec<Companion> = (10..130).map(companion).collect();
    for (sysid, filler) in (10u8..).zip(&fillers) {
        fleet.enroll(sysid, filler).await;
        fleet.agents.script(filler, answered("1.0-filler"), secs(3));
    }
    fleet
        .agents
        .script(&reached, answered("1.0-later"), secs(3));
    fleet.agents.forget_calls();

    tokio::time::pause();
    let started = Instant::now();
    let rows = fleet.refresh().await;
    let elapsed = started.elapsed();
    assert!(
        elapsed <= ms(5_500),
        "the 5 s budget bounds the refresh: {elapsed:?}"
    );
    let companions = [&reached, &unreachable, &slow]
        .into_iter()
        .zip([1u8, 2, 3])
        .chain(fillers.iter().zip(10u8..));
    let mut not_asked = 0;
    for (companion, sysid) in companions {
        let expected = fleet.agents.expected(companion.address);
        not_asked += usize::from(expected == Asked::NotAsked);
        assert_eq!(row(&rows, sysid).1, Some(expected), "vehicle {sysid}");
    }
    assert!(
        not_asked > 0,
        "123 slow agents at 32 at once cannot all start within 5 s"
    );
    assert_eq!(row(&rows, 4).1, None);

    let (vehicle, asked) = row(&rows, 1);
    assert!(
        matches!(asked, Some(Asked::TimedOut | Asked::NotAsked)),
        "{asked:?}"
    );
    assert_eq!(
        runtime_of(&vehicle.observed).as_deref(),
        Some("1.0-reached"),
        "a vehicle that did not answer keeps its last report"
    );
    let (at, age) = seen_at(&vehicle.observed);
    assert_eq!(at, first_at, "the kept report keeps its time");
    assert!(age > first_age, "its age grows: {first_age:?} then {age:?}");
}

#[tokio::test]
async fn refresh_of_a_full_fleet_meets_its_deadline() {
    let fleet = fleet().await;
    let companions: Vec<Companion> = (1..=250).map(companion).collect();
    for (sysid, companion) in (1u8..).zip(&companions) {
        fleet.enroll(sysid, companion).await;
        fleet
            .agents
            .script(companion, answered("1.0-slow"), secs(3));
    }

    tokio::time::pause();
    let started = Instant::now();
    let rows = fleet.refresh().await;
    let elapsed = started.elapsed();
    assert!(
        elapsed <= ms(5_500),
        "250 slow agents answer within 5.5 s of virtual time: {elapsed:?}"
    );
    assert_eq!(rows.len(), 250);
    for (sysid, companion) in (1u8..).zip(&companions) {
        let (vehicle, asked) = row(&rows, sysid);
        let expected = fleet.agents.expected(companion.address);
        assert!(
            matches!(expected, Asked::TimedOut | Asked::NotAsked),
            "vehicle {sysid}: {expected:?}"
        );
        assert_eq!(*asked, Some(expected), "vehicle {sysid}");
        assert_eq!(vehicle.observed, Observed::Never, "vehicle {sysid}");
    }
    assert!(
        fleet.agents.total_calls() < 250,
        "the budget ends before every agent is asked"
    );
    let peak = fleet.agents.peak();
    assert!(
        (1..=32).contains(&peak),
        "at most 32 asks run at once: {peak}"
    );
}

#[tokio::test]
async fn a_rebound_sysid_forgets_old_facts() {
    let fleet = fleet().await;
    let (first, second) = (companion(1), companion(2));
    fleet.enroll_sim(7, &first).await;
    fleet.agents.script(&first, answered("1.0-first"), ms(10));
    fleet.agents.script(&second, answered("1.0-second"), ms(10));

    tokio::time::pause();
    let rows = fleet.refresh().await;
    assert_eq!(row(&rows, 7).1, Some(Asked::Reached));
    let known = fleet.known().await;
    let vehicle = known_row(&known, 7);
    assert_eq!(vehicle.origin, VehicleKind::Sim);
    assert_eq!(runtime_of(&vehicle.observed).as_deref(), Some("1.0-first"));

    tokio::time::resume();
    assert!(fleet.registry.forget_sim(&first.device_id).await.unwrap());
    fleet.enroll_sim(7, &second).await;
    tokio::time::pause();

    let known = fleet.known().await;
    assert_eq!(
        known_row(&known, 7).observed,
        Observed::Never,
        "the first device's report is not the second's"
    );
    let rows = fleet.refresh().await;
    assert_eq!(row(&rows, 7).1, Some(Asked::Reached));
    assert_eq!(
        runtime_of(&row(&rows, 7).0.observed).as_deref(),
        Some("1.0-second")
    );
    assert_eq!(fleet.agents.calls_to(second.address), 1);
}

#[tokio::test]
async fn staleness_uses_the_monotonic_clock() {
    let fleet = fleet().await;
    let vehicle = companion(1);
    fleet.enroll(1, &vehicle).await;
    fleet
        .agents
        .script(&vehicle, answered("1.0"), Duration::ZERO);

    tokio::time::pause();
    let before_ms = wall_ms();
    let rows = fleet.refresh().await;
    let (at_ms, age) = seen_at(&row(&rows, 1).0.observed);
    assert!(age < secs(1), "a fresh report is young: {age:?}");
    assert!(
        (before_ms..=wall_ms()).contains(&at_ms),
        "at_ms is the wall time of arrival, for display: {at_ms}"
    );

    tokio::time::advance(secs(59)).await;
    let (at, age) = seen_at(&known_row(&fleet.known().await, 1).observed);
    assert_eq!(at, at_ms);
    assert!(
        age >= secs(59) && age <= secs(60),
        "age follows the tokio clock, not the wall clock, which barely moved: {age:?}"
    );

    tokio::time::advance(secs(2)).await;
    let (at, age) = seen_at(&known_row(&fleet.known().await, 1).observed);
    assert_eq!(at, at_ms, "the display time never moves");
    assert!(
        age > secs(60),
        "61 s on the monotonic clock is past 60 s: {age:?}"
    );
}

#[tokio::test]
async fn an_agent_answering_404_is_too_old() {
    let fleet = fleet().await;
    let vehicle = companion(1);
    fleet.enroll(1, &vehicle).await;
    fleet.agents.script(
        &vehicle,
        CapabilityAnswer::Answered {
            status: 404,
            body: br#"{"detail":"Not Found"}"#.to_vec(),
        },
        ms(10),
    );

    tokio::time::pause();
    let rows = fleet.refresh().await;
    let (vehicle, asked) = row(&rows, 1);
    assert_eq!(*asked, Some(Asked::Reached));
    assert!(
        matches!(vehicle.observed, Observed::AgentTooOld { .. }),
        "{:?}",
        vehicle.observed
    );
    assert!(matches!(
        known_row(&fleet.known().await, 1).observed,
        Observed::AgentTooOld { .. }
    ));
}

#[tokio::test]
async fn an_unreadable_capability_body_is_unreadable() {
    let fleet = fleet().await;
    let vehicle = companion(1);
    fleet.enroll(1, &vehicle).await;
    fleet.agents.script(
        &vehicle,
        CapabilityAnswer::Answered {
            status: 200,
            body: b"<html>gateway error</html>".to_vec(),
        },
        ms(10),
    );

    tokio::time::pause();
    let rows = fleet.refresh().await;
    let (vehicle, asked) = row(&rows, 1);
    assert_eq!(*asked, Some(Asked::Reached));
    assert!(
        matches!(vehicle.observed, Observed::Unreadable { .. }),
        "{:?}",
        vehicle.observed
    );
    assert!(matches!(
        known_row(&fleet.known().await, 1).observed,
        Observed::Unreadable { .. }
    ));
}

#[tokio::test]
async fn a_failed_ask_keeps_what_was_known() {
    let fleet = fleet().await;
    let (never, earlier) = (companion(1), companion(2));
    fleet.enroll(1, &never).await;
    fleet.enroll(2, &earlier).await;
    fleet.agents.script(&never, answered("1.0-never"), secs(3));
    fleet
        .agents
        .script(&earlier, answered("1.0-earlier"), ms(10));

    tokio::time::pause();
    let rows = fleet.refresh().await;
    assert_eq!(row(&rows, 1).1, Some(Asked::TimedOut));
    assert_eq!(
        row(&rows, 1).0.observed,
        Observed::Never,
        "a first ask that timed out leaves the vehicle never observed"
    );
    let (first_at, _) = seen_at(&row(&rows, 2).0.observed);

    fleet
        .agents
        .script(&earlier, answered("1.0-later"), secs(3));
    let rows = fleet.refresh().await;
    assert_eq!(row(&rows, 1).0.observed, Observed::Never);
    let (vehicle, asked) = row(&rows, 2);
    assert_eq!(*asked, Some(Asked::TimedOut));
    assert_eq!(
        runtime_of(&vehicle.observed).as_deref(),
        Some("1.0-earlier"),
        "a timed-out ask keeps the last report"
    );
    assert_eq!(seen_at(&vehicle.observed).0, first_at);

    tokio::time::advance(secs(60)).await;
    let known = fleet.known().await;
    assert_eq!(known_row(&known, 1).observed, Observed::Never);
    let (at, age) = seen_at(&known_row(&known, 2).observed);
    assert_eq!(at, first_at);
    assert!(age > secs(60), "the kept report ages past 60 s: {age:?}");
}

#[tokio::test]
async fn an_unparseable_device_is_unreadable() {
    let fleet = fleet().await;
    let broken: SocketAddr = "127.0.0.1:41000".parse().unwrap();
    fleet
        .enroll_device(5, "dx-BROKEN0000000001", broken, "not-a-key")
        .await;
    let fine = companion(6);
    fleet.enroll(6, &fine).await;
    fleet.agents.script(&fine, answered("1.0"), ms(10));
    fleet.agents.scripts.lock().unwrap().insert(
        broken,
        Script {
            answer: answered("1.0-broken"),
            delay: ms(10),
        },
    );

    tokio::time::pause();
    let rows = fleet.refresh().await;
    assert!(
        matches!(row(&rows, 5).0.observed, Observed::Unreadable { .. }),
        "{:?}",
        row(&rows, 5)
    );
    assert_eq!(
        fleet.agents.calls_to(broken),
        0,
        "a device that cannot be parsed is not asked"
    );
    assert_eq!(
        row(&rows, 6).1,
        Some(Asked::Reached),
        "the others still are"
    );
    assert!(matches!(
        known_row(&fleet.known().await, 5).observed,
        Observed::Unreadable { .. }
    ));
}

/// A Studio key as a test holds it. `simi-identity` exposes no detached sign, so the seed is
/// read back from the key file `load_or_create` wrote.
struct StudioKey {
    signing: SigningKey,
    certificate: Vec<u8>,
    fingerprint: [u8; 32],
    _dir: TempDir,
}

impl StudioKey {
    fn new() -> StudioKey {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("studio.key");
        let (identity, _) = simi_identity::GcsIdentity::load_or_create(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let seed: [u8; 32] = URL_SAFE_NO_PAD
            .decode(text.trim_end())
            .unwrap()
            .try_into()
            .unwrap();
        let certificate = identity.tls_certificate().as_ref().to_vec();
        StudioKey {
            signing: SigningKey::from_bytes(&seed),
            fingerprint: Sha256::digest(&certificate).into(),
            certificate,
            _dir: dir,
        }
    }

    fn fingerprint_hex(&self) -> String {
        hex::encode(self.fingerprint)
    }

    fn sign(&self, payload: &ModelValidation) -> Vec<u8> {
        record_api::model_validation::sign(payload, &self.certificate, |message| {
            self.signing.sign(message).to_bytes()
        })
    }
}

fn passing(sha256: &str, size: u64) -> ModelValidation {
    ModelValidation {
        version: 1,
        model: ModelSubject {
            sha256: sha256.to_owned(),
            size,
        },
        studio: StudioRun {
            instance_id: "studio-instance-1".to_owned(),
            name: "Claimed Studio".to_owned(),
            software_version: "0.9.0".to_owned(),
        },
        produced_at_ms: 1_765_000_000_000,
        fidelity: vec![FidelityAxis {
            axis: "sensor".to_owned(),
            level: "rendered".to_owned(),
        }],
        records: vec![ValidationEntry {
            id: "rec-0".to_owned(),
            metric: "precision".to_owned(),
            value: Some(0.92),
            unit: None,
            criteria: CriteriaRef {
                id: "det-precision".to_owned(),
                version: 1,
            },
            status: RecordStatus::Pass,
            conditions: vec![Condition {
                name: "weather".to_owned(),
                value: "clear".to_owned(),
            }],
            limitations: Vec::new(),
        }],
    }
}

fn varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push(u8::try_from(value & 0x7f).unwrap() | 0x80);
        value >>= 7;
    }
    out.push(u8::try_from(value).unwrap());
}

/// A minimal ONNX `ModelProto` (ir 8) whose producer names `n`, so each `n` is other bytes.
fn onnx_model(n: u32) -> Vec<u8> {
    let producer = format!("producer-{n}");
    let mut out = Vec::new();
    varint(1 << 3, &mut out);
    varint(8, &mut out);
    varint((2 << 3) | 2, &mut out);
    varint(u64::try_from(producer.len()).unwrap(), &mut out);
    out.extend_from_slice(producer.as_bytes());
    out
}

async fn served() -> Served {
    serve_with(Arc::new(fleet_of(Vec::new())), |store, secrets| {
        let mcp = crate::assembly::assistant::mcp_target(&crate::config::GcsConfig::default());
        crate::assembly::assistant::assistant(store, secrets, mcp)
    })
    .await
}

async fn send(
    router: &Router,
    method: &str,
    path: &str,
    cookie: &str,
    content_type: &str,
    body: Vec<u8>,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "localhost")
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, content_type)
        .extension(ConnectInfo(FROM.parse::<SocketAddr>().unwrap()))
        .body(Body::from(body))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Uploads `data` as `filename` with `labels` and answers the model.
async fn upload(router: &Router, cookie: &str, filename: &str, data: &[u8], labels: &str) -> Value {
    const BOUNDARY: &str = "simi-models-test-boundary";
    let mut body = format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"labels\"\r\n\r\n{labels}\r\n\
         --{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
         filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(data);
    body.extend(format!("\r\n--{BOUNDARY}--\r\n").into_bytes());
    let (status, model) = send(
        router,
        "POST",
        "/api/fleet/v1/models",
        cookie,
        &format!("multipart/form-data; boundary={BOUNDARY}"),
        body,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "upload {filename}: {model}");
    model
}

fn gcs_db(served: &Served) -> simi_store::rusqlite::Connection {
    let conn = simi_store::rusqlite::Connection::open(served.dir.path().join("gcs.db")).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn
}

/// The harness's first admin, as the issuer of a Studio pairing.
fn harness_admin(served: &Served) -> Actor {
    let id: i64 = gcs_db(served)
        .query_row("SELECT id FROM users WHERE username = 'admin'", [], |row| {
            row.get(0)
        })
        .unwrap();
    Actor::User {
        id,
        username: "admin".to_owned(),
        role: Role::Admin,
    }
}

async fn pair_studio(served: &Served, name: &str, fingerprint_hex: &str) -> i64 {
    served
        .accounts
        .issue_service_token(
            &harness_admin(served),
            NewServiceToken {
                name: name.to_owned(),
                scope: TokenScope::SimAttach,
                peer_fingerprint: fingerprint_hex.to_owned(),
                studio_addr: None,
            },
        )
        .await
        .unwrap()
        .token
        .id
}

#[tokio::test(flavor = "multi_thread")]
async fn paired_studios_are_trusted_until_unpaired() {
    let served = served().await;
    let cookie = login(&served.router).await;
    let signers = StudioSigners(served.accounts.clone());
    let (studio, stranger) = (StudioKey::new(), StudioKey::new());

    let id = pair_studio(&served, "lab studio", &studio.fingerprint_hex()).await;
    assert_eq!(
        signers
            .trust(CertificateFingerprint(studio.fingerprint))
            .await,
        Ok(SignerTrust::Trusted {
            name: "lab studio".to_owned()
        }),
        "a live pairing pins the certificate"
    );
    assert_eq!(
        signers
            .trust(CertificateFingerprint(stranger.fingerprint))
            .await,
        Ok(SignerTrust::Untrusted),
        "a certificate no pairing pins"
    );

    let (status, _, body) = call(
        &served.router,
        "POST",
        &format!("/api/platform/v1/service-tokens/{id}/revoke"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        signers
            .trust(CertificateFingerprint(studio.fingerprint))
            .await,
        Ok(SignerTrust::Untrusted),
        "a revoked token pins nothing"
    );

    let id = pair_studio(&served, "lab studio 2", &studio.fingerprint_hex()).await;
    assert_eq!(
        signers
            .trust(CertificateFingerprint(studio.fingerprint))
            .await,
        Ok(SignerTrust::Trusted {
            name: "lab studio 2".to_owned()
        }),
        "pairing again trusts the certificate again"
    );
    gcs_db(&served)
        .execute(
            "UPDATE service_tokens SET expires_at = ?1 WHERE id = ?2",
            (wall_ms() - 1_000, id),
        )
        .unwrap();
    assert_eq!(
        signers
            .trust(CertificateFingerprint(studio.fingerprint))
            .await,
        Ok(SignerTrust::Untrusted),
        "an expired token pins nothing"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paired_fake_studio_record_approves_a_model() {
    let served = served().await;
    let cookie = login(&served.router).await;
    let bytes = onnx_model(1);
    let model = upload(&served.router, &cookie, "det-1.onnx", &bytes, "person").await;
    let sha256 = model["sha256"].as_str().unwrap().to_owned();
    let size = model["size"].as_u64().unwrap();
    assert_eq!(sha256, hex::encode(Sha256::digest(&bytes)));

    let studio = StudioKey::new();
    pair_studio(&served, "lab studio", &studio.fingerprint_hex()).await;
    let file = studio.sign(&passing(&sha256, size));
    let (status, evidence) = send(
        &served.router,
        "POST",
        &format!("/api/fleet/v1/models/{sha256}/validation-records"),
        &cookie,
        "application/octet-stream",
        file,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{evidence}");
    assert_eq!(evidence["source"], "studio_simulation");
    assert_eq!(
        evidence["signer"],
        json!({
            "fingerprint": studio.fingerprint_hex(),
            "paired_name": "lab studio",
            "trusted": true,
        })
    );
    assert_eq!(evidence["claimed_name"], "Claimed Studio");
    assert_eq!(evidence["counts"], true);

    let (status, _, view) = call(
        &served.router,
        "GET",
        &format!("/api/fleet/v1/models/{sha256}/approval"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(view["options"]["can_approve"], true, "{view}");
    let token = view["approval_token"].as_str().unwrap().to_owned();
    let (status, _, approved) = call(
        &served.router,
        "POST",
        &format!("/api/fleet/v1/models/{sha256}/approve"),
        Some(&cookie),
        Some(json!({
            "basis": "standard",
            "approval_token": token,
            "reason": "Studio simulation passed",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["stage"], "approved");
    assert_eq!(
        approved["model"]["lifecycle"]["approval"]["state"],
        "approved"
    );
    assert_eq!(
        approved["model"]["lifecycle"]["approval"]["approval"]["counted"],
        json!({ "studio": 1, "person": 0 })
    );

    let deployable = served
        .models
        .gate(&sha256, Target::Real)
        .await
        .expect("an approved live model passes the gate to a real vehicle");
    assert_eq!(deployable.sha256, sha256);
    assert_eq!(deployable.size, size);
    assert_eq!(deployable.approval_state.as_str(), "approved");
    assert_eq!(
        std::fs::read(&deployable.path).unwrap(),
        bytes,
        "the gate's path holds the uploaded bytes"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_app_with_model_lifecycle_routes_builds() {
    let served = served().await;
    let (status, _, document) = call(
        &served.router,
        "GET",
        "/api/gcs/v1/openapi.json",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let read = |path: &'static str| ("get", path, Role::Operator, None, AssistantClass::Read);
    let write = |method: &'static str, path: &'static str, kind: &'static str| {
        (
            method,
            path,
            Role::Admin,
            Some(kind),
            AssistantClass::Forbidden,
        )
    };
    let expected = [
        read("/api/fleet/v1/models/{sha256}/compatibility"),
        (
            "post",
            "/api/fleet/v1/models/{sha256}/compatibility/refresh",
            Role::Operator,
            None,
            AssistantClass::Forbidden,
        ),
        read("/api/fleet/v1/models/{sha256}/approval"),
        read("/api/fleet/v1/models/{sha256}/evidence/{evidence_id}"),
        write(
            "post",
            "/api/fleet/v1/models/{sha256}/validation-records",
            "fleet.models.validation_record",
        ),
        write(
            "post",
            "/api/fleet/v1/models/{sha256}/bench-records",
            "fleet.models.bench_record",
        ),
        write(
            "post",
            "/api/fleet/v1/models/{sha256}/approve",
            "fleet.models.approve",
        ),
        write(
            "post",
            "/api/fleet/v1/models/{sha256}/revoke",
            "fleet.models.revoke",
        ),
        write(
            "post",
            "/api/fleet/v1/models/{sha256}/archive",
            "fleet.models.archive",
        ),
        write(
            "delete",
            "/api/fleet/v1/models/{sha256}",
            "fleet.models.delete",
        ),
    ];
    for (method, path, ..) in &expected {
        assert!(
            document["paths"][path][method].is_object(),
            "the served OpenAPI document has {method} {path}"
        );
    }

    let store = Store::open(&served.dir.path().join("routes.db")).unwrap();
    let api = Api::new(ApiContext::new(store, Arc::new(served.accounts.clone())))
        .nest(crate::assembly::FLEET_API, served.models.routes());
    let routes: Vec<_> = api.routes().collect();
    for (method, path, role, kind, assistant) in expected {
        let route = routes
            .iter()
            .find(|route| route.method.as_str().eq_ignore_ascii_case(method) && route.path == path)
            .unwrap_or_else(|| panic!("{method} {path} is registered"));
        assert_eq!(route.auth, Auth::Session(role), "{method} {path}");
        assert_eq!(route.assistant, assistant, "{method} {path}");
        match (kind, route.audit) {
            (Some(kind), Audit::Audited(event)) => {
                assert_eq!(event.name(), kind, "{method} {path}");
            }
            (None, Audit::NotAudited(_)) => {}
            (kind, audit) => panic!("{method} {path}: expected {kind:?}, got {audit:?}"),
        }
    }
    for route in &routes {
        let reads = matches!(route.method.as_str(), "GET" | "HEAD");
        assert!(
            reads
                || !matches!(
                    route.assistant,
                    AssistantClass::Read | AssistantClass::ReadWithin { .. }
                ),
            "{} {} writes and is not an assistant read",
            route.method,
            route.path
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_profile_naming_a_deleted_model_refuses_its_next_edit() {
    let served = served().await;
    let cookie = login(&served.router).await;
    let model = upload(
        &served.router,
        &cookie,
        "det-1.onnx",
        &onnx_model(1),
        "person,car",
    )
    .await;
    let sha256 = model["sha256"].as_str().unwrap().to_owned();
    assert!(
        served.registry.vehicles().is_empty(),
        "no registered vehicle could hold the model"
    );
    let body = json!({
        "classes": ["person"],
        "score_threshold": 0.4,
        "top_k": 100,
        "nms_iou": 0.5,
        "max_hz": 5.0,
        "roi": null,
        "regions": [],
        "outputs": { "overlay": true, "record": false, "tracking": false }
    });
    let (status, _, profile) = call(
        &served.router,
        "POST",
        "/api/fleet/v1/work-profiles",
        Some(&cookie),
        Some(json!({ "name": "Patrol", "model_sha256": sha256, "body": body })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{profile}");
    let profile_id = profile["id"].as_str().unwrap().to_owned();

    let (status, _, archived) = call(
        &served.router,
        "POST",
        &format!("/api/fleet/v1/models/{sha256}/archive"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{archived}");
    let (status, _, deleted) = call(
        &served.router,
        "DELETE",
        &format!("/api/fleet/v1/models/{sha256}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a profile naming the model does not block its delete: {deleted}"
    );
    assert_eq!(deleted["sha256"], sha256.as_str());

    let (status, _, kept) = call(
        &served.router,
        "GET",
        &format!("/api/fleet/v1/work-profiles/{profile_id}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{kept}");
    assert_eq!(
        kept["model_sha256"],
        sha256.as_str(),
        "the profile keeps the sha256"
    );

    let (status, _, refused) = call(
        &served.router,
        "PUT",
        &format!("/api/fleet/v1/work-profiles/{profile_id}"),
        Some(&cookie),
        Some(json!({
            "name": "Patrol",
            "model_sha256": sha256,
            "body": body,
            "note": "next edit",
            "expected_revision": profile["revision"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "unknown_model");
    assert_eq!(refused["params"], json!({ "model": sha256 }));
}

use fleet_models::seams::FsEvent;
use fleet_models::{FleetModels, Seams};
use http_body_util::BodyExt as _;

use crate::assembly::platform::listener::{self, MAX_CONNECTIONS, WatchedListener};

const MIB: usize = 1024 * 1024;

/// The stream harness's admin password, so `login` works on a [`Seamed`] app too.
const ADMIN_PASSWORD: &str = "correct horse battery";

fn file_path(sha256: &str) -> String {
    format!("/api/fleet/v1/models/{sha256}/file")
}

/// A model of `len` bytes that the `.pt` sniff accepts, other bytes for each `n`.
fn big_model(n: u32, len: usize) -> Vec<u8> {
    let mut data = [b"PK\x03\x04".as_slice(), format!("pytorch-{n}").as_bytes()].concat();
    let mut fill = n.wrapping_mul(2_654_435_761);
    while data.len() < len {
        fill = fill.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        data.push(fill.to_le_bytes()[2]);
    }
    data.truncate(len);
    data
}

/// Writes `byte` over the file at `path` at `offset`, keeping its length.
fn overwrite_byte(path: &std::path::Path, offset: u64, byte: u8) {
    use std::io::{Seek, SeekFrom, Write};
    let mut file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.seek(SeekFrom::Start(offset)).unwrap();
    file.write_all(&[byte]).unwrap();
    file.sync_all().unwrap();
}

/// `listener::serve` on a 127.0.0.1 socket until [`OnSocket::stop`].
struct OnSocket {
    addr: SocketAddr,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    serve: tokio::task::JoinHandle<()>,
}

impl OnSocket {
    async fn start(router: Router) -> OnSocket {
        let tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let (watched, _lost) = WatchedListener::new(tcp, MAX_CONNECTIONS);
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let serve = tokio::spawn(listener::serve(watched, router, async move {
            let _ = stopped.await;
        }));
        OnSocket {
            addr,
            stop: Some(stop),
            serve,
        }
    }

    /// Fires the stop.
    fn stop(&mut self) {
        self.stop.take().unwrap().send(()).unwrap();
    }
}

/// A `GET` over a fresh connection to `addr`, with the response body unread.
async fn get_over_socket(
    addr: SocketAddr,
    path: &str,
    cookie: &str,
) -> hyper::Response<hyper::body::Incoming> {
    let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(tcp))
            .await
            .unwrap();
    tokio::spawn(connection);
    let request = Request::builder()
        .method("GET")
        .uri(path)
        .header(header::HOST, "localhost")
        .header(header::COOKIE, cookie)
        .body(http_body_util::Empty::<axum::body::Bytes>::new())
        .unwrap();
    sender
        .send_request(request)
        .await
        .expect("the server answers with a head")
}

/// The next data frame's length. Panics at an end or an error.
async fn first_data(body: &mut hyper::body::Incoming) -> u64 {
    loop {
        let frame = body
            .frame()
            .await
            .expect("a data frame, not the end")
            .expect("a data frame, not an error");
        if let Some(data) = frame.data_ref() {
            return u64::try_from(data.len()).unwrap();
        }
    }
}

/// Reads `body` to its end: the bytes that came, and how it ended.
async fn read_to_end(body: &mut hyper::body::Incoming) -> (u64, Result<(), hyper::Error>) {
    let mut bytes = 0;
    loop {
        match body.frame().await {
            None => return (bytes, Ok(())),
            Some(Ok(frame)) => {
                if let Some(data) = frame.data_ref() {
                    bytes += u64::try_from(data.len()).unwrap();
                }
            }
            Some(Err(error)) => return (bytes, Err(error)),
        }
    }
}

/// A download's head over a real socket: 200, the model's length, no chunked encoding.
fn assert_length_delimited(
    case: &str,
    response: &hyper::Response<hyper::body::Incoming>,
    size: u64,
) {
    assert_eq!(response.status(), StatusCode::OK, "{case}");
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .map(|value| value.to_str().unwrap()),
        Some(size.to_string().as_str()),
        "{case}: an explicit Content-Length"
    );
    assert!(
        response.headers().get(header::TRANSFER_ENCODING).is_none(),
        "{case}: no Transfer-Encoding"
    );
}

/// A body that ended short of its `Content-Length` because the server closed the connection:
/// hyper's length decoder reports that as an `UnexpectedEof` io error. A reset is not a close.
fn assert_cut(case: &str, received: u64, end: &Result<(), hyper::Error>, size: u64) {
    match end {
        Ok(()) => panic!("{case}: the body ended cleanly after {received} of {size} bytes"),
        Err(error) => assert!(
            std::error::Error::source(error)
                .and_then(|source| source.downcast_ref::<std::io::Error>())
                .is_some_and(|io| io.kind() == std::io::ErrorKind::UnexpectedEof),
            "{case}: the connection closed short of Content-Length, got {error:?}"
        ),
    }
    assert!(
        received < size,
        "{case}: {received} of {size} bytes, never all"
    );
}

/// Approves `sha256` on a passing record from a Studio paired for the occasion.
async fn approve_on_a_paired_studio(served: &Served, cookie: &str, sha256: &str, size: u64) {
    let studio = StudioKey::new();
    pair_studio(served, "lab studio", &studio.fingerprint_hex()).await;
    let (status, evidence) = send(
        &served.router,
        "POST",
        &format!("/api/fleet/v1/models/{sha256}/validation-records"),
        cookie,
        "application/octet-stream",
        studio.sign(&passing(sha256, size)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{evidence}");
    let (status, _, view) = call(
        &served.router,
        "GET",
        &format!("/api/fleet/v1/models/{sha256}/approval"),
        Some(cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{view}");
    let (status, _, approved) = call(
        &served.router,
        "POST",
        &format!("/api/fleet/v1/models/{sha256}/approve"),
        Some(cookie),
        Some(json!({
            "basis": "standard",
            "approval_token": view["approval_token"],
            "reason": "Studio simulation passed",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
}

/// A `GET` through the router with `cookie`: the status and the body bytes.
async fn get_bytes(router: &Router, path: &str, cookie: &str) -> (StatusCode, axum::body::Bytes) {
    let request = Request::builder()
        .method("GET")
        .uri(path)
        .header(header::HOST, "localhost")
        .header(header::COOKIE, cookie)
        .extension(ConnectInfo(FROM.parse::<SocketAddr>().unwrap()))
        .body(Body::empty())
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, bytes)
}

/// The model routes behind real `accounts` sessions, with `FleetModels` opened on test seams.
/// `serve_with` assembles the whole app but opens `FleetModels` without seams.
struct Seamed {
    router: Router,
    models: FleetModels,
    cookie: String,
    store: Store,
    accounts: Accounts,
    dir: TempDir,
}

async fn open_seamed_models(
    store: &Store,
    accounts: &Accounts,
    root: &std::path::Path,
    seams: Seams,
) -> FleetModels {
    let mut ports = unavailable_ports();
    ports.signers = Arc::new(StudioSigners(accounts.clone()));
    ports.deployments = Arc::new(DeployJobs(store.clone()));
    FleetModels::open_with_seams(
        store.clone(),
        fleet_models::Config {
            artifacts: root.join("default-store"),
            max_upload_bytes: fleet_models::DEFAULT_MAX_UPLOAD_BYTES,
        },
        ports,
        seams,
    )
    .await
    .unwrap()
}

fn seamed_router(store: &Store, accounts: &Accounts, models: &FleetModels) -> Router {
    Api::new(ApiContext::new(store.clone(), Arc::new(accounts.clone())))
        .nest(crate::assembly::AUTH_API, accounts.routes())
        .nest(crate::assembly::FLEET_API, models.routes())
        .into_parts()
        .0
}

async fn seamed(seams: Seams) -> Seamed {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[
            simi_http::MIGRATIONS,
            accounts::MIGRATIONS,
            fleet_deploy::MIGRATIONS,
            fleet_models::MIGRATIONS,
            fleet_registry::MIGRATIONS,
        ])
        .await
        .unwrap();
    let install_token = dir.path().join("install-token");
    crate::install_token::ensure(&install_token).unwrap();
    let accounts = Accounts::new(
        store.clone(),
        accounts::Config {
            install_token: install_token.clone(),
            secure_cookie: false,
            resync_every: accounts::RESYNC_EVERY,
        },
    );
    let models = open_seamed_models(&store, &accounts, dir.path(), seams).await;
    let router = seamed_router(&store, &accounts, &models);
    let token = std::fs::read_to_string(&install_token).unwrap();
    let (status, _, body) = call(
        &router,
        "POST",
        "/api/auth/v1/first-admin",
        None,
        Some(json!({
            "username": "admin",
            "password": ADMIN_PASSWORD,
            "install_token": token.trim(),
        })),
    )
    .await;
    assert!(status.is_success(), "first admin: {status} {body}");
    let cookie = login(&router).await;
    Seamed {
        router,
        models,
        cookie,
        store,
        accounts,
        dir,
    }
}

impl Seamed {
    /// A new `FleetModels` on the same database and default store, as a process restart opens
    /// it. The old one is dropped; sessions carry over.
    async fn reopen(self, seams: Seams) -> Seamed {
        let Seamed {
            router,
            models,
            cookie,
            store,
            accounts,
            dir,
        } = self;
        drop(router);
        drop(models);
        let models = open_seamed_models(&store, &accounts, dir.path(), seams).await;
        Seamed {
            router: seamed_router(&store, &accounts, &models),
            models,
            cookie,
            store,
            accounts,
            dir,
        }
    }

    async fn ai_settings(&self) -> Value {
        let (status, _, view) = call(
            &self.router,
            "GET",
            "/api/fleet/v1/ai-settings",
            Some(&self.cookie),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{view}");
        view
    }

    async fn move_store(&self, target: &std::path::Path) -> (StatusCode, Value) {
        let (status, _, view) = call(
            &self.router,
            "PUT",
            "/api/fleet/v1/ai-settings/model-store",
            Some(&self.cookie),
            Some(json!({ "path": target.to_str().unwrap(), "discard_missing": false })),
        )
        .await;
        (status, view)
    }

    /// The view once the running move has left `copying`.
    async fn move_ended(&self) -> Value {
        loop {
            let view = self.ai_settings().await;
            if view["model_store"]["move"]["state"] != "copying" {
                return view;
            }
            tokio::task::yield_now().await;
        }
    }

    /// `(result, outcome)` of each audit row of `kind`, oldest first.
    async fn audit(&self, kind: &str) -> Vec<(String, Value)> {
        self.store
            .write(simi_store::Durability::Normal, |_| {
                Ok::<_, simi_store::StoreError>(())
            })
            .await
            .unwrap();
        let kind = kind.to_owned();
        self.store
            .read(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT result, params_json FROM audit_events WHERE kind = ?1 ORDER BY id",
                )?;
                let rows = statement
                    .query_map([kind], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, simi_store::StoreError>(rows)
            })
            .await
            .unwrap()
            .into_iter()
            .map(|(result, params)| {
                let params: Value = serde_json::from_str(&params).unwrap();
                (result, params["outcome"].clone())
            })
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn package_requires_session() {
    let served = served().await;
    let cookie = login(&served.router).await;
    let bytes = onnx_model(1);
    let model = upload(&served.router, &cookie, "det-1.onnx", &bytes, "person").await;
    let path = file_path(model["sha256"].as_str().unwrap());

    let (status, _, body) = call(&served.router, "GET", &path, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(
        body["code"], "unauthorized",
        "an error envelope, no model bytes"
    );

    let studio = StudioKey::new();
    let issued = served
        .accounts
        .issue_service_token(
            &harness_admin(&served),
            NewServiceToken {
                name: "lab studio".to_owned(),
                scope: TokenScope::SimAttach,
                peer_fingerprint: studio.fingerprint_hex(),
                studio_addr: None,
            },
        )
        .await
        .unwrap();
    let request = Request::builder()
        .method("GET")
        .uri(&path)
        .header(header::HOST, "localhost")
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", issued.secret.expose()),
        )
        .extension(ConnectInfo(FROM.parse::<SocketAddr>().unwrap()))
        .body(Body::empty())
        .unwrap();
    let response = served.router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap_or(Value::Null);
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a live Studio token on a session route: {body}"
    );
    assert_eq!(body["code"], "forbidden");

    let (status, _, signed_up) = call(
        &served.router,
        "POST",
        "/api/auth/v1/signup",
        None,
        Some(json!({
            "username": "pilot",
            "password": "pilot password 1",
            "name": "Pilot",
            "contact": "pilot@example.invalid",
        })),
    )
    .await;
    assert!(status.is_success(), "{status} {signed_up}");
    let request_id: i64 = gcs_db(&served)
        .query_row(
            "SELECT id FROM signup_requests WHERE username = 'pilot'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let (status, _, user) = call(
        &served.router,
        "POST",
        &format!("/api/auth/v1/signup-requests/{request_id}/approve"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{user}");
    let (status, _, reset) = call(
        &served.router,
        "POST",
        &format!("/api/auth/v1/users/{}/reset-password", user["id"]),
        Some(&cookie),
        Some(json!({ "password": "temporary password 1" })),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{reset}");
    let (status, must_change, me) = call(
        &served.router,
        "POST",
        "/api/auth/v1/login",
        None,
        Some(json!({ "username": "pilot", "password": "temporary password 1" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{me}");
    let must_change = must_change.expect("a session cookie");
    let (status, _, body) = call(&served.router, "GET", &path, Some(&must_change), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "password_change_required");

    let (status, downloaded) = get_bytes(&served.router, &path, &cookie).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the same route serves a live session"
    );
    assert_eq!(downloaded.as_ref(), bytes.as_slice());
}

#[tokio::test(flavor = "multi_thread")]
async fn cuts_close_the_connection_over_a_real_socket() {
    let served = served().await;
    let cookie = login(&served.router).await;
    let server = OnSocket::start(served.router.clone()).await;

    let changed = big_model(1, MIB);
    let size = u64::try_from(changed.len()).unwrap();
    let model = upload(&served.router, &cookie, "changed.pt", &changed, "person").await;
    let sha256 = model["sha256"].as_str().unwrap().to_owned();
    let blob = served
        .models
        .gate(&sha256, Target::Sim)
        .await
        .expect("a live pending model goes to a sim vehicle")
        .path;
    let offset = size / 2;
    overwrite_byte(&blob, offset, !changed[usize::try_from(offset).unwrap()]);
    let mut response = get_over_socket(server.addr, &file_path(&sha256), &cookie).await;
    assert_length_delimited("changed byte", &response, size);
    let (received, end) = read_to_end(response.body_mut()).await;
    assert_cut("changed byte", received, &end, size);

    let revoked = big_model(2, 32 * MIB);
    let size = u64::try_from(revoked.len()).unwrap();
    let model = upload(&served.router, &cookie, "revoked.pt", &revoked, "person").await;
    let sha256 = model["sha256"].as_str().unwrap().to_owned();
    approve_on_a_paired_studio(&served, &cookie, &sha256, size).await;
    let mut response = get_over_socket(server.addr, &file_path(&sha256), &cookie).await;
    assert_length_delimited("revoke", &response, size);
    let first = first_data(response.body_mut()).await;
    let (status, _, body) = call(
        &served.router,
        "POST",
        &format!("/api/fleet/v1/models/{sha256}/revoke"),
        Some(&cookie),
        Some(json!({ "reason": "field report" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (rest, end) = read_to_end(response.body_mut()).await;
    assert_cut("revoke", first + rest, &end, size);
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_cuts_downloads_in_flight() {
    let served = served().await;
    let cookie = login(&served.router).await;
    let data = big_model(3, 32 * MIB);
    let size = u64::try_from(data.len()).unwrap();
    let model = upload(&served.router, &cookie, "large.pt", &data, "person").await;
    let path = file_path(model["sha256"].as_str().unwrap());
    let mut server = OnSocket::start(served.router.clone()).await;

    let mut reading = get_over_socket(server.addr, &path, &cookie).await;
    let mut paused = get_over_socket(server.addr, &path, &cookie).await;
    assert_length_delimited("reading client", &reading, size);
    assert_length_delimited("paused client", &paused, size);
    let reading_first = first_data(reading.body_mut()).await;
    let paused_first = first_data(paused.body_mut()).await;

    served.models.shutdown();
    let (rest, end) = read_to_end(reading.body_mut()).await;
    assert_cut(
        "a client that keeps reading, cut by shutdown() before the listener stops",
        reading_first + rest,
        &end,
        size,
    );

    server.stop();
    (&mut server.serve)
        .await
        .expect("serve returns although a client stopped reading");
    let (rest, end) = read_to_end(paused.body_mut()).await;
    assert_cut(
        "a client that stopped reading",
        paused_first + rest,
        &end,
        size,
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_app_with_download_and_settings_routes_builds() {
    let served = served().await;
    let (status, _, document) = call(
        &served.router,
        "GET",
        "/api/gcs/v1/openapi.json",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let admin_write = |method: &'static str, path: &'static str, kind: &'static str| {
        (
            method,
            path,
            Role::Admin,
            Some(kind),
            AssistantClass::Forbidden,
        )
    };
    let expected = [
        (
            "get",
            "/api/fleet/v1/models/{sha256}/file",
            Role::Operator,
            None,
            AssistantClass::Forbidden,
        ),
        (
            "get",
            "/api/fleet/v1/ai-settings",
            Role::Operator,
            None,
            AssistantClass::Forbidden,
        ),
        admin_write(
            "put",
            "/api/fleet/v1/ai-settings/thresholds",
            "fleet.ai_settings.thresholds",
        ),
        admin_write(
            "put",
            "/api/fleet/v1/ai-settings/model-store",
            "fleet.ai_settings.model_store",
        ),
        admin_write(
            "post",
            "/api/fleet/v1/ai-settings/model-store/adopt",
            "fleet.ai_settings.model_store_adopt",
        ),
        (
            "get",
            "/api/fleet/v1/model-record-signers",
            Role::Admin,
            None,
            AssistantClass::Read,
        ),
        admin_write(
            "post",
            "/api/fleet/v1/model-record-signers",
            "fleet.models.record_signer_add",
        ),
        admin_write(
            "delete",
            "/api/fleet/v1/model-record-signers/{fingerprint}",
            "fleet.models.record_signer_remove",
        ),
    ];
    for (method, path, ..) in &expected {
        assert!(
            document["paths"][path][method].is_object(),
            "the served OpenAPI document has {method} {path}"
        );
    }
    assert!(
        document["paths"]["/api/fleet/v1/models/{sha256}/file"]["get"]["responses"]["200"]
            ["content"]["application/octet-stream"]
            .is_object(),
        "the download answers application/octet-stream"
    );

    let store = Store::open(&served.dir.path().join("routes.db")).unwrap();
    let api = Api::new(ApiContext::new(store, Arc::new(served.accounts.clone())))
        .nest(crate::assembly::FLEET_API, served.models.routes());
    let routes: Vec<_> = api.routes().collect();
    for (method, path, role, kind, assistant) in expected {
        let route = routes
            .iter()
            .find(|route| route.method.as_str().eq_ignore_ascii_case(method) && route.path == path)
            .unwrap_or_else(|| panic!("{method} {path} is registered"));
        assert_eq!(route.auth, Auth::Session(role), "{method} {path}");
        assert_eq!(route.assistant, assistant, "{method} {path}");
        match (kind, route.audit) {
            (Some(kind), Audit::Audited(event)) => {
                assert_eq!(event.name(), kind, "{method} {path}");
            }
            (None, Audit::NotAudited(_)) => {}
            (kind, audit) => panic!("{method} {path}: expected {kind:?}, got {audit:?}"),
        }
    }
    for route in &routes {
        let reads = matches!(route.method.as_str(), "GET" | "HEAD");
        assert!(
            reads
                || !matches!(
                    route.assistant,
                    AssistantClass::Read | AssistantClass::ReadWithin { .. }
                ),
            "{} {} writes and is not an assistant read",
            route.method,
            route.path
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_session_downloads_and_the_trust_list_changes_the_check() {
    let served = served().await;
    let cookie = login(&served.router).await;
    let bytes = onnx_model(2);
    let model = upload(&served.router, &cookie, "det-2.onnx", &bytes, "person").await;
    let sha256 = model["sha256"].as_str().unwrap().to_owned();
    let size = model["size"].as_u64().unwrap();

    let (status, downloaded) = get_bytes(&served.router, &file_path(&sha256), &cookie).await;
    assert_eq!(status, StatusCode::OK, "the admin's session downloads");
    assert_eq!(
        downloaded.as_ref(),
        bytes.as_slice(),
        "the bytes as uploaded"
    );

    let studio = StudioKey::new();
    let fingerprint = studio.fingerprint_hex();
    let record = studio.sign(&passing(&sha256, size));
    let records = format!("/api/fleet/v1/models/{sha256}/validation-records");
    let (status, refused) = send(
        &served.router,
        "POST",
        &records,
        &cookie,
        "application/octet-stream",
        record.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "validation_record_signer_untrusted");
    assert_eq!(
        refused["params"],
        json!({ "signer_fingerprint": fingerprint })
    );

    let (status, _, added) = call(
        &served.router,
        "POST",
        "/api/fleet/v1/model-record-signers",
        Some(&cookie),
        Some(json!({ "name": "field studio", "fingerprint": fingerprint })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{added}");
    assert_eq!(added["created"], true);
    let (status, imported) = send(
        &served.router,
        "POST",
        &records,
        &cookie,
        "application/octet-stream",
        record,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{imported}");
    assert_eq!(
        imported["signer"],
        json!({
            "fingerprint": fingerprint,
            "paired_name": null,
            "listed_name": "field studio",
            "trusted": true,
        })
    );
    assert_eq!(imported["counts"], true);
    let approval = format!("/api/fleet/v1/models/{sha256}/approval");
    let (status, _, view) = call(&served.router, "GET", &approval, Some(&cookie), None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(
        view["options"]["can_approve"], true,
        "the listed record counts: {view}"
    );

    let (status, _, removed) = call(
        &served.router,
        "DELETE",
        &format!("/api/fleet/v1/model-record-signers/{fingerprint}"),
        Some(&cookie),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{removed}");
    let (status, _, view) = call(&served.router, "GET", &approval, Some(&cookie), None).await;
    assert_eq!(status, StatusCode::OK, "{view}");
    assert_eq!(
        view["evidence"][0]["signer"],
        json!({ "fingerprint": fingerprint, "paired_name": null, "trusted": false })
    );
    assert_eq!(
        view["evidence"][0]["counts"], false,
        "the record stops counting"
    );
    assert_eq!(view["options"]["can_approve"], false, "{view}");
}

/// Counts the move's buffer writes and holds the copying thread on the second until released.
#[derive(Default)]
struct HeldBuffer {
    written: AtomicUsize,
    held: tokio::sync::Notify,
    released: Mutex<bool>,
    wake: std::sync::Condvar,
}

impl HeldBuffer {
    fn seams(self: &Arc<HeldBuffer>) -> Seams {
        let buffers = Arc::clone(self);
        Seams {
            point: None,
            fs: Some(Arc::new(move |event: FsEvent<'_>| {
                if let FsEvent::MoveWrite { .. } = event
                    && buffers.written.fetch_add(1, Ordering::SeqCst) + 1 == 2
                {
                    buffers.held.notify_one();
                    let mut released = buffers.released.lock().unwrap();
                    while !*released {
                        released = buffers.wake.wait(released).unwrap();
                    }
                }
                Ok(())
            })),
        }
    }

    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.wake.notify_all();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_stops_a_move() {
    let buffers = Arc::new(HeldBuffer::default());
    let app = seamed(buffers.seams()).await;
    let data = big_model(4, 4 * MIB);
    let model = upload(&app.router, &app.cookie, "large.pt", &data, "person").await;
    let sha256 = model["sha256"].as_str().unwrap().to_owned();
    let before = app.ai_settings().await["model_store"].clone();
    let target = app.dir.path().join("moved-store");

    let (status, view) = app.move_store(&target).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{view}");
    buffers.held.notified().await;
    app.models.shutdown();
    buffers.release();

    let app = app.reopen(Seams::default()).await;
    let view = app.ai_settings().await;
    assert_eq!(
        view["model_store"]["path"], before["path"],
        "the setting still names the old store"
    );
    assert_eq!(view["model_store"]["default"], true);
    assert_eq!(view["model_store"]["previous_path"], Value::Null);

    let (status, view) = app.move_store(&target).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "the stopped target resumes: {view}"
    );
    let view = app.move_ended().await;
    assert_eq!(view["model_store"]["move"]["state"], "done", "{view}");
    assert_eq!(view["model_store"]["path"], target.to_str().unwrap());
    let moved = app
        .models
        .gate(&sha256, Target::Sim)
        .await
        .expect("the model is served from the new store");
    assert!(
        moved
            .path
            .canonicalize()
            .unwrap()
            .starts_with(target.canonicalize().unwrap()),
        "{}",
        moved.path.display()
    );
    assert_eq!(std::fs::read(&moved.path).unwrap(), data);
    assert!(
        buffers.written.load(Ordering::SeqCst) <= 2,
        "the stopped copy wrote no buffer after the one in progress"
    );

    let rows = app.audit("fleet.ai_settings.model_store").await;
    let (result, outcome) = &rows[0];
    assert!(
        result == "result_unknown" || (result == "rejected" && outcome["reason"] == "stopped"),
        "the stopped move is closed rejected `stopped` or left unknown: {result} {outcome}"
    );
}

/// Blocks the marker check, the free-space read and the blob read forever once armed, as a
/// hung network share does, and reports each step it holds.
struct HungShare {
    armed: std::sync::atomic::AtomicBool,
    held: tokio::sync::watch::Sender<Vec<&'static str>>,
}

impl HungShare {
    fn new() -> Arc<HungShare> {
        Arc::new(HungShare {
            armed: std::sync::atomic::AtomicBool::new(false),
            held: tokio::sync::watch::channel(Vec::new()).0,
        })
    }

    fn seams(self: &Arc<HungShare>) -> Seams {
        let share = Arc::clone(self);
        Seams {
            point: None,
            fs: Some(Arc::new(move |event: FsEvent<'_>| {
                if !share.armed.load(Ordering::SeqCst) {
                    return Ok(());
                }
                let step = match event {
                    FsEvent::MarkerCheck { .. } => "marker check",
                    FsEvent::FreeSpace { .. } => "free space",
                    FsEvent::BlobRead { .. } => "blob read",
                    _ => return Ok(()),
                };
                share.held.send_modify(|held| held.push(step));
                loop {
                    std::thread::park();
                }
            })),
        }
    }
}

#[test]
fn a_hung_share_does_not_hold_the_process_exit() {
    let (exited, exit) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        crate::run(async {
            let share = HungShare::new();
            let app = seamed(share.seams()).await;
            let on_share = big_model(5, 2 * MIB);
            let model = upload(&app.router, &app.cookie, "on-share.pt", &on_share, "person").await;
            let streamed = model["sha256"].as_str().unwrap().to_owned();
            let model = upload(
                &app.router,
                &app.cookie,
                "gone.onnx",
                &onnx_model(5),
                "person",
            )
            .await;
            let gone = model["sha256"].as_str().unwrap().to_owned();
            let gone_blob = app.models.gate(&gone, Target::Sim).await.unwrap().path;
            let mut server = OnSocket::start(app.router.clone()).await;
            share.armed.store(true, Ordering::SeqCst);

            let download = get_over_socket(server.addr, &file_path(&streamed), &app.cookie).await;
            assert_eq!(download.status(), StatusCode::OK);
            std::fs::remove_file(&gone_blob).unwrap();
            let gone_path = file_path(&gone);
            let (view, missing) = tokio::join!(
                call(
                    &app.router,
                    "GET",
                    "/api/fleet/v1/ai-settings",
                    Some(&app.cookie),
                    None
                ),
                call(&app.router, "GET", &gone_path, Some(&app.cookie), None),
            );
            assert_eq!(
                view.0,
                StatusCode::OK,
                "the view answers without free space"
            );
            assert_ne!(missing.0, StatusCode::OK, "the missing blob is not served");
            let mut held = share.held.subscribe();
            held.wait_for(|held| {
                ["marker check", "free space", "blob read"]
                    .iter()
                    .all(|step| held.contains(step))
            })
            .await
            .expect("a marker check, a free-space read and a blob read hang");

            server.stop();
            app.models.shutdown();
            (&mut server.serve)
                .await
                .expect("serve returns although blocking reads hang on the share");
            drop(download);
            app.store.close().await.unwrap();
        });
        exited.send(()).unwrap();
    });
    exit.recv()
        .expect("the runtime exits although blocking threads hang on the share");
}
