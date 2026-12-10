//! `POST /api/fleet/v1/enrollments` over HTTP, against drones that answer as told.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use fleet_registry::{ClaimedDevice, Device, DevicePairing, Registry, RegistryError};
use ops_api::Sysid;
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_store::{Store, StoreError};
use tempfile::TempDir;
use tower::ServiceExt;

const ALPHA: &str = "dx-ALPHA0000000000001";
const BRAVO: &str = "dx-BRAVO0000000000002";

struct FakeAuth;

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
                role: if name == "admin" {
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

/// A drone per device id: what a claim answers, and whether it still says it is paired with us.
#[derive(Clone)]
struct Drone {
    claim: Result<ClaimedDevice, RegistryError>,
    paired_with_us: bool,
}

#[derive(Default)]
struct Drones {
    drones: Mutex<HashMap<String, Drone>>,
    claims: Mutex<Vec<String>>,
}

impl Drones {
    fn set(&self, device_id: &str, drone: Drone) {
        self.drones
            .lock()
            .unwrap()
            .insert(device_id.to_owned(), drone);
    }

    fn claims(&self) -> usize {
        self.claims.lock().unwrap().len()
    }
}

impl DevicePairing for Drones {
    /// A stand-in for the pairing code rule: case and dashes and spaces aside, 10 letters or digits.
    fn code_digest(&self, code: &str) -> Option<[u8; 32]> {
        let code: Vec<u8> = code
            .bytes()
            .filter(|byte| !matches!(byte, b'-' | b' '))
            .map(|byte| byte.to_ascii_uppercase())
            .collect();
        if code.len() != 10 || !code.iter().all(u8::is_ascii_alphanumeric) {
            return None;
        }
        let mut digest = [0; 32];
        digest[..10].copy_from_slice(&code);
        Some(digest)
    }

    fn pair<'a>(
        &'a self,
        _: SocketAddr,
        device_id: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<ClaimedDevice, RegistryError>> {
        self.claims.lock().unwrap().push(device_id.to_owned());
        let answer = self.drones.lock().unwrap()[device_id].claim.clone();
        if answer.is_ok() {
            self.drones
                .lock()
                .unwrap()
                .get_mut(device_id)
                .unwrap()
                .paired_with_us = true;
        }
        Box::pin(async move { answer })
    }

    fn paired_with_us<'a>(&'a self, _: SocketAddr, device: &'a Device) -> BoxFuture<'a, bool> {
        let paired = self.drones.lock().unwrap()[&device.device_id].paired_with_us;
        Box::pin(async move { paired })
    }
}

fn claimed(key: &str, epoch: u64, sysid: Option<u8>) -> Drone {
    Drone {
        claim: Ok(ClaimedDevice {
            public_key: format!("pub-{key}"),
            encryption_key: format!("enc-{key}-{epoch}"),
            encryption_key_epoch: epoch,
            declared_sysid: sysid,
        }),
        paired_with_us: false,
    }
}

struct Server {
    router: Router,
    registry: Registry,
    store: Store,
    drones: Arc<Drones>,
    _dir: TempDir,
}

async fn server() -> Server {
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[simi_http::MIGRATIONS, fleet_registry::MIGRATIONS])
        .await
        .unwrap();
    let drones = Arc::new(Drones::default());
    let (router, registry) = open(&store, &drones).await;
    Server {
        router,
        registry,
        store,
        drones,
        _dir: dir,
    }
}

async fn open(store: &Store, drones: &Arc<Drones>) -> (Router, Registry) {
    let registry = Registry::open(store.clone()).await.unwrap();
    let pairing: Arc<dyn DevicePairing> = drones.clone();
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(FakeAuth)))
        .nest("/api/fleet/v1", registry.routes())
        .nest("/api/fleet/v1", registry.enrollment_routes(pairing))
        .into_parts();
    (router, registry)
}

impl Server {
    async fn call(
        &self,
        method: &str,
        path: &str,
        actor: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!("/api/fleet/v1{path}"))
            .header(header::HOST, "localhost")
            .header("x-test-actor", actor)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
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

    async fn enroll(&self, body: Value) -> (StatusCode, Value) {
        self.call("POST", "/enrollments", "admin", body).await
    }

    fn sysid_of(&self, device_id: &str) -> Option<u8> {
        self.registry
            .devices()
            .get(device_id)
            .filter(|device| device.released_at.is_none())
            .map(|device| device.sysid.get())
    }

    async fn release(&self, device_id: &'static str) {
        self.store
            .write(simi_store::Durability::Normal, move |tx| {
                tx.execute(
                    "UPDATE devices SET released_at = 1 WHERE device_id = ?1",
                    [device_id],
                )?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
    }

    /// The registry as a restart reads it from the database.
    async fn reopened(self) -> Server {
        let (router, registry) = open(&self.store, &self.drones).await;
        Server {
            router,
            registry,
            ..self
        }
    }

    async fn audit_kinds(&self) -> Vec<String> {
        self.store
            .read(|conn| {
                let mut statement = conn.prepare("SELECT kind FROM audit_events ORDER BY id")?;
                let rows = statement
                    .query_map([], |row| row.get(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
    }
}

fn request(device_id: &str, sysid: Option<u8>, name: Option<&str>) -> Value {
    json!({
        "device_id": device_id,
        "address": "192.0.2.10:8765",
        "pairing_code": "ABCDE-FGHJK",
        "sysid": sysid,
        "name": name,
    })
}

#[tokio::test]
async fn enroll_idempotent_by_device() {
    let server = server().await;
    server.drones.set(ALPHA, claimed("a", 1, Some(7)));
    let body = json!({
        "device_id": ALPHA,
        "address": "192.0.2.10:8765",
        "pairing_code": "ABCDE-FGHJK",
        "name": "알파",
        "hardware": { "airframe": "quad", "flight_controller": " Pixhawk 6C ", "rtk": "yes" },
    });

    let (status, first) = server.enroll(body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["claimed"], true);
    assert_eq!(first["declared_sysid"], 7);
    assert_eq!(
        first["vehicle"]["sysid"], 7,
        "the sysid is the one the drone flies as"
    );
    assert_eq!(first["vehicle"]["name"], "알파");
    assert_eq!(
        first["vehicle"]["hardware"]["flight_controller"],
        "Pixhawk 6C"
    );
    assert_eq!(first["device"]["address"], "192.0.2.10:8765");

    let (status, again) = server.enroll(body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(
        again["claimed"], false,
        "a device paired with us is not claimed again"
    );
    assert_eq!(
        again["device"], first["device"],
        "the same device row, same paired_at"
    );
    assert_eq!(server.drones.claims(), 1);
    assert_eq!(server.registry.devices().len(), 1);
    assert_eq!(server.registry.vehicles().len(), 1);

    let server = server.reopened().await;
    assert_eq!(
        server.sysid_of(ALPHA),
        Some(7),
        "the enrollment survives a restart"
    );
    assert_eq!(
        server.audit_kinds().await,
        ["fleet.enrollment.enroll", "fleet.enrollment.enroll"]
    );
}

#[tokio::test]
async fn a_claim_whose_enrollment_failed_is_finished_by_the_same_request() {
    let server = server().await;
    server.drones.set(ALPHA, claimed("a", 1, Some(3)));

    // Only the drone says which sysid, and it is not registered, so the name is missing after the
    // claim went through.
    let (status, refused) = server.enroll(request(ALPHA, None, None)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "vehicle_name_required");
    assert_eq!(server.drones.claims(), 1);
    assert_eq!(server.sysid_of(ALPHA), None);

    // The drone's offer is gone and it no longer answers as ours; the claim it accepted is kept.
    server.drones.set(
        ALPHA,
        Drone {
            claim: Err(RegistryError::PairingNotOpen),
            paired_with_us: false,
        },
    );
    let (status, finished) = server.enroll(request(ALPHA, None, Some("알파"))).await;
    assert_eq!(status, StatusCode::OK, "{finished}");
    assert_eq!(finished["claimed"], true);
    assert_eq!(server.drones.claims(), 1, "no second claim");
    assert_eq!(server.sysid_of(ALPHA), Some(3));
}

#[tokio::test]
async fn a_pending_claim_is_finished_only_with_its_own_code_and_address() {
    let server = server().await;
    server.drones.set(ALPHA, claimed("a", 1, Some(3)));
    let (status, _) = server.enroll(request(ALPHA, None, None)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    server.drones.set(
        ALPHA,
        Drone {
            claim: Err(RegistryError::PairingNotOpen),
            paired_with_us: false,
        },
    );

    let mut other_code = request(ALPHA, None, Some("알파"));
    other_code["pairing_code"] = json!("ZZZZZ-ZZZZZ");
    let (status, body) = server.enroll(other_code).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "enrollment_conflict");
    assert_eq!(body["params"]["fields"], json!(["pairing_code"]));

    let mut other_address = request(ALPHA, None, Some("알파"));
    other_address["address"] = json!("192.0.2.99:8765");
    let (status, body) = server.enroll(other_address).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["params"]["fields"], json!(["address"]));
    assert_eq!(server.sysid_of(ALPHA), None);

    let mut respelled = request(ALPHA, None, Some("알파"));
    respelled["pairing_code"] = json!("abcde fghjk");
    let (status, body) = server.enroll(respelled).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the same code however typed: {body}"
    );
    assert_eq!(server.drones.claims(), 1);
    assert_eq!(server.sysid_of(ALPHA), Some(3));
}

#[tokio::test]
async fn enrolling_a_paired_device_again_changes_no_vehicle() {
    let server = server().await;
    server.drones.set(ALPHA, claimed("a", 1, Some(7)));
    let body = json!({
        "device_id": ALPHA,
        "address": "192.0.2.10:8765",
        "pairing_code": "ABCDE-FGHJK",
        "name": "알파",
        "hardware": { "airframe": "quad", "flight_controller": "Pixhawk 6C" },
    });
    let (status, first) = server.enroll(body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{first}");

    let mut garbage = body.clone();
    garbage["pairing_code"] = json!("garbage");
    let (status, refused) = server.enroll(garbage).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(refused["code"], "pairing_code_invalid");

    let mut renamed = body.clone();
    renamed["name"] = json!("브라보");
    renamed["hardware"] = json!({ "airframe": "hexa" });
    let (status, refused) = server.enroll(renamed).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "enrollment_conflict");
    assert_eq!(refused["params"]["fields"], json!(["name", "hardware"]));
    let vehicle = &server.registry.vehicles()[&Sysid::new(7).unwrap()];
    assert_eq!(vehicle.name.as_str(), "알파");
    assert_eq!(
        serde_json::to_value(&vehicle.hardware).unwrap(),
        first["vehicle"]["hardware"]
    );
    assert_eq!(server.audit_kinds().await, ["fleet.enrollment.enroll"]);

    let (status, again) = server.enroll(body).await;
    assert_eq!(status, StatusCode::OK, "the same values again: {again}");
    assert_eq!(again["claimed"], false);
    assert_eq!(again["vehicle"]["name"], "알파");
    assert_eq!(server.drones.claims(), 1);
}

#[tokio::test]
async fn sysid_reclaim_cases() {
    let server = server().await;
    server.drones.set(ALPHA, claimed("a", 1, Some(5)));
    server.drones.set(BRAVO, claimed("b", 1, Some(5)));

    for sysid in [0, 251, 255] {
        let (status, body) = server.enroll(request(ALPHA, Some(sysid), Some("a"))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{sysid}");
        assert_eq!(body["code"], "invalid_sysid", "{sysid}");
    }
    assert_eq!(
        server.drones.claims(),
        0,
        "refused before the drone was claimed"
    );

    let (status, body) = server.enroll(request(ALPHA, Some(6), Some("알파"))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["code"], "sysid_mismatch",
        "the vehicle would not match its link"
    );
    assert_eq!(body["params"], json!({ "declared": 5, "requested": 6 }));

    let (status, _) = server.enroll(request(ALPHA, Some(5), Some("알파"))).await;
    assert_eq!(status, StatusCode::OK);

    // A paired device holds its number against another board, before any claim.
    let claims = server.drones.claims();
    let (status, body) = server.enroll(request(BRAVO, Some(5), Some("브라보"))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "sysid_taken");
    assert_eq!(
        server.drones.claims(),
        claims,
        "refused before the drone was claimed"
    );

    // Released, ALPHA no longer holds 5, and another board may reclaim it.
    server.release(ALPHA).await;
    let server = server.reopened().await;
    assert_eq!(server.sysid_of(ALPHA), None);
    let (status, body) = server.enroll(request(BRAVO, Some(5), None)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["vehicle"]["name"], "알파",
        "the vehicle row keeps its name"
    );
    assert_eq!(server.sysid_of(BRAVO), Some(5));

    // The same board gets its own number back once it is free again.
    server.release(BRAVO).await;
    let server = server.reopened().await;
    server.drones.set(ALPHA, claimed("a", 1, Some(5)));
    let (status, body) = server.enroll(request(ALPHA, None, None)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(server.sysid_of(ALPHA), Some(5));
    assert_eq!(
        server.registry.devices().len(),
        2,
        "one row per board, released or not"
    );

    // A drone that declares nothing needs the number in the request.
    server
        .drones
        .set("dx-CHARLIE00000000003", claimed("c", 1, None));
    let (status, body) = server
        .enroll(request("dx-CHARLIE00000000003", None, Some("찰리")))
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["code"], "sysid_required");
    let (status, _) = server
        .enroll(request("dx-CHARLIE00000000003", Some(9), Some("찰리")))
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn a_new_encryption_key_of_a_later_epoch_is_recorded_and_an_older_one_refused() {
    let server = server().await;
    server.drones.set(ALPHA, claimed("a", 2, Some(4)));
    let (status, first) = server.enroll(request(ALPHA, None, Some("알파"))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["encryption_key_changed"], false);

    // `dxsky pair --replace` rotated the key; the drone no longer counts us as paired.
    server.drones.set(ALPHA, claimed("a", 3, Some(4)));
    let (status, rotated) = server.enroll(request(ALPHA, None, None)).await;
    assert_eq!(status, StatusCode::OK, "{rotated}");
    assert_eq!(rotated["encryption_key_changed"], true);
    assert_eq!(rotated["device"]["key_change"]["epoch"], 3);
    assert_eq!(
        rotated["device"]["key_change"]["acknowledged_by"],
        Value::Null
    );

    let sysid = Sysid::new(4).unwrap();
    assert!(
        server
            .registry
            .acknowledge_key_change(sysid, "admin")
            .await
            .unwrap()
    );
    let device = server.registry.paired_device(sysid).unwrap();
    assert_eq!(
        device.encryption_key, "enc-a-3",
        "acknowledging changes no key"
    );
    assert_eq!(
        device.key_change.unwrap().acknowledged_by.as_deref(),
        Some("admin")
    );

    server.drones.set(ALPHA, claimed("a", 2, Some(4)));
    let (status, body) = server.enroll(request(ALPHA, None, None)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body["code"], "device_identity_mismatch",
        "a key never goes back an epoch"
    );
    assert_eq!(
        server.registry.paired_device(sysid).unwrap().encryption_key,
        "enc-a-3"
    );
}

#[tokio::test]
async fn enrollment_refusals() {
    let server = server().await;
    server.drones.set(
        ALPHA,
        Drone {
            claim: Err(RegistryError::DeviceChanged {
                found: BRAVO.to_owned(),
            }),
            paired_with_us: false,
        },
    );
    let (status, body) = server.enroll(request(ALPHA, Some(1), Some("알파"))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["code"], "device_changed");
    assert_eq!(body["params"]["found_device_id"], BRAVO);

    let (status, body) = server.enroll(request(ALPHA, Some(1), None)).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("vehicle_name_required")
        )
    );

    let mut bad = request(ALPHA, Some(1), Some("알파"));
    bad["address"] = json!("drone.local");
    let (_, body) = server.enroll(bad).await;
    assert_eq!(body["code"], "invalid_address");

    let mut bad = request(ALPHA, Some(1), Some("알파"));
    bad["device_id"] = json!("dx-../x");
    let (_, body) = server.enroll(bad).await;
    assert_eq!(body["code"], "invalid_device_id");

    let mut bad = request(ALPHA, Some(1), Some("알파"));
    bad["hardware"] = json!({ "gps_module": "x".repeat(101) });
    let (_, body) = server.enroll(bad).await;
    assert_eq!(body["code"], "invalid_hardware");
    assert_eq!(
        server.drones.claims(),
        1,
        "only the first reached the drone"
    );

    let (status, _) = server
        .call(
            "POST",
            "/enrollments",
            "operator",
            request(ALPHA, Some(1), Some("알파")),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        server.audit_kinds().await.is_empty(),
        "refusals change nothing"
    );
}

#[tokio::test]
async fn a_device_id_has_one_spelling() {
    let server = server().await;
    server.drones.set(ALPHA, claimed("a", 1, Some(1)));
    let lower = ALPHA.to_ascii_lowercase();
    let (status, body) = server.enroll(request(&lower, None, Some("알파"))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["device"]["device_id"], ALPHA,
        "stored in the drone's spelling"
    );
    let (status, body) = server
        .enroll(request(&ALPHA.to_ascii_uppercase(), None, Some("알파")))
        .await;
    assert_eq!(
        (status, body["claimed"].as_bool()),
        (StatusCode::OK, Some(false)),
        "another spelling is the same device: {body}"
    );
    assert_eq!(
        server.registry.devices().keys().collect::<Vec<_>>(),
        [ALPHA]
    );

    let legacy = lower.clone();
    server
        .store
        .write(simi_store::Durability::Normal, move |tx| {
            tx.execute("UPDATE devices SET device_id = ?1", [legacy])?;
            Ok::<_, StoreError>(())
        })
        .await
        .unwrap();
    let server = server.reopened().await;
    let (status, body) = server.enroll(request(ALPHA, None, Some("알파"))).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "device_id_case_variant");
    assert_eq!(body["params"]["device_id"], lower.as_str());
    assert_eq!(
        server.registry.devices().keys().collect::<Vec<_>>(),
        [&lower],
        "the refusal stored nothing"
    );
}

#[tokio::test]
async fn hidden_candidates_are_kept_across_restarts() {
    let server = server().await;
    let mut hidden = server.registry.subscribe_hidden_candidates();
    let (status, _) = server
        .call(
            "PUT",
            &format!("/candidates/{ALPHA}/hidden"),
            "admin",
            json!({ "hidden": true }),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(hidden.has_changed().unwrap());
    assert!(hidden.borrow_and_update().contains(ALPHA));

    let server = server.reopened().await;
    assert!(
        server
            .registry
            .subscribe_hidden_candidates()
            .borrow()
            .contains(ALPHA)
    );
    let (status, _) = server
        .call(
            "PUT",
            &format!("/candidates/{ALPHA}/hidden"),
            "admin",
            json!({ "hidden": false }),
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(
        server
            .registry
            .subscribe_hidden_candidates()
            .borrow()
            .is_empty()
    );
    let (status, _) = server
        .call(
            "PUT",
            &format!("/candidates/{ALPHA}/hidden"),
            "operator",
            json!({ "hidden": true }),
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        server.audit_kinds().await,
        ["fleet.candidates.hide", "fleet.candidates.hide"]
    );
}

fn sim_request(device_id: &str, sysid: u8, name: &str) -> fleet_registry::EnrollRequest {
    fleet_registry::EnrollRequest {
        device_id: device_id.to_owned(),
        address: "127.0.0.1:47101".to_owned(),
        pairing_code: "ABCDE-FGHJK".to_owned(),
        sysid: Some(sysid),
        name: Some(name.to_owned()),
        hardware: None,
    }
}

fn studio() -> Actor {
    Actor::Service {
        name: "lab studio".to_owned(),
        scope: simi_http::Scope::SimAttach,
    }
}

async fn enroll_sim(
    server: &Server,
    device_id: &str,
    sysid: u8,
) -> Result<fleet_registry::Enrollment, RegistryError> {
    server
        .registry
        .enroll_sim(
            sim_request(device_id, sysid, &format!("sim {sysid}")),
            "lab studio".to_owned(),
            "run-1".to_owned(),
            server.drones.as_ref(),
            studio(),
        )
        .await
}

#[tokio::test]
async fn a_sim_companion_enrolls_hidden_and_is_forgotten_without_trace() {
    let server = server().await;
    server.drones.set(ALPHA, claimed("a", 1, None));

    let enrolled = enroll_sim(&server, ALPHA, 250).await.unwrap();
    assert!(
        !enrolled.vehicle.visible,
        "hidden until the attachment shows it"
    );
    assert_eq!(
        enrolled.vehicle.origin,
        fleet_registry::RegistryOrigin::Sim {
            studio: "lab studio".to_owned(),
            run_id: "run-1".to_owned(),
        }
    );
    let design = design_api::VehicleDesignRef {
        id: design_api::DesignId::parse("quad-x").unwrap(),
        revision: 1,
        content_hash: "ab".repeat(32).parse().unwrap(),
    };
    let sysid = Sysid::new(250).unwrap();
    assert!(!server.registry.show_sim(sysid, &design).await.unwrap());
    assert!(server.registry.vehicles()[&sysid].visible);
    in_team(&server.registry, 250).await;

    let shouted = ALPHA.to_ascii_uppercase();
    assert!(
        server.registry.forget_sim(&shouted).await.unwrap(),
        "another spelling of the id names the same device"
    );
    assert!(
        team_members(&server.registry).is_empty(),
        "it left its team"
    );
    assert!(!server.registry.forget_sim(ALPHA).await.unwrap());
    let server = server.reopened().await;
    assert!(server.registry.vehicles().is_empty());
    assert!(server.registry.devices().is_empty());
    assert!(team_members(&server.registry).is_empty());
}

/// Puts `sysid` in a new team.
async fn in_team(registry: &fleet_registry::Registry, sysid: u8) {
    let input = fleet_registry::TeamInput {
        name: "sims".to_owned(),
        color: fleet_registry::VehicleColor::Cyan,
        members: vec![sysid],
    };
    let admin = simi_http::Actor::User {
        id: 1,
        username: "admin".to_owned(),
        role: simi_http::Role::Admin,
    };
    registry.create_team(input, admin).await.unwrap();
}

/// The members of the only team.
fn team_members(registry: &fleet_registry::Registry) -> Vec<u8> {
    let teams = registry.teams();
    let team = teams.values().next().expect("a team");
    team.members.iter().map(|sysid| sysid.get()).collect()
}

#[tokio::test]
async fn a_sim_never_takes_a_real_vehicles_row_or_device() {
    let server = server().await;
    server.drones.set(BRAVO, claimed("b", 1, Some(8)));
    let (status, _) = server.enroll(request(BRAVO, Some(8), Some("브라보"))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = server
        .call(
            "PATCH",
            "/vehicles/7",
            "admin",
            json!({ "name": "real seven" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    server.drones.set(ALPHA, claimed("a", 1, None));

    assert_eq!(
        enroll_sim(&server, ALPHA, 7).await.unwrap_err(),
        RegistryError::SimSysidRegistered { sysid: 7 }
    );
    assert_eq!(
        enroll_sim(&server, BRAVO, 9).await.unwrap_err(),
        RegistryError::SimDeviceKnown {
            device_id: BRAVO.to_owned()
        }
    );
    assert_eq!(server.drones.claims(), 1, "refused before any sim claim");

    assert!(!server.registry.forget_sim(BRAVO).await.unwrap());
    assert_eq!(server.registry.vehicles().len(), 2);
    assert_eq!(server.sysid_of(BRAVO), Some(8));
}

#[tokio::test]
async fn a_starting_gcs_forgets_every_sim_vehicle() {
    let server = server().await;
    server.drones.set(ALPHA, claimed("a", 1, None));
    server.drones.set(BRAVO, claimed("b", 1, Some(8)));
    enroll_sim(&server, ALPHA, 250).await.unwrap();
    let (status, _) = server.enroll(request(BRAVO, Some(8), Some("브라보"))).await;
    assert_eq!(status, StatusCode::OK);
    in_team(&server.registry, 250).await;

    let server = server.reopened().await;
    assert_eq!(server.registry.forget_sim_vehicles().await.unwrap(), 1);
    assert!(
        team_members(&server.registry).is_empty(),
        "the sim left its team"
    );
    let left: Vec<u8> = server.registry.vehicles().keys().map(|s| s.get()).collect();
    assert_eq!(left, [8]);
    assert_eq!(server.sysid_of(ALPHA), None);
    assert_eq!(server.sysid_of(BRAVO), Some(8));
}

#[tokio::test]
async fn a_real_enroll_never_takes_a_sim_row() {
    let server = server().await;
    server.drones.set(ALPHA, claimed("a", 1, None));
    enroll_sim(&server, ALPHA, 250).await.unwrap();
    server.drones.set(BRAVO, claimed("b", 1, Some(250)));

    let (status, error) = server.enroll(request(BRAVO, Some(250), None)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert_eq!(error["code"], "sim_vehicle", "{error}");
    let (status, error) = server.enroll(request(BRAVO, None, None)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert_eq!(error["code"], "sim_vehicle", "declared 250: {error}");
    let (status, error) = server.enroll(request(ALPHA, None, None)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{error}");
    assert_eq!(
        error["code"], "sim_vehicle",
        "the sim's own device: {error}"
    );

    let sim = Sysid::new(250).unwrap();
    assert!(matches!(
        server.registry.vehicles()[&sim].origin,
        fleet_registry::RegistryOrigin::Sim { .. }
    ));
    assert_eq!(
        server.sysid_of(BRAVO),
        None,
        "nothing of the real device stored"
    );
}

#[tokio::test]
async fn forgetting_a_sim_takes_only_its_own_device() {
    let server = server().await;
    server.drones.set(ALPHA, claimed("a", 1, None));
    server.drones.set(BRAVO, claimed("b", 1, Some(8)));
    let (status, _) = server.enroll(request(BRAVO, Some(8), Some("브라보"))).await;
    assert_eq!(status, StatusCode::OK);
    enroll_sim(&server, ALPHA, 250).await.unwrap();

    assert!(
        !server.registry.forget_sim(BRAVO).await.unwrap(),
        "a real device"
    );
    assert_eq!(server.sysid_of(BRAVO), Some(8));
    assert!(server.registry.forget_sim(ALPHA).await.unwrap());
    assert!(!server.registry.forget_sim(ALPHA).await.unwrap());
    let left: Vec<u8> = server.registry.vehicles().keys().map(|s| s.get()).collect();
    assert_eq!(left, [8]);
    assert!(!server.registry.devices().contains_key(ALPHA));
}

#[tokio::test]
async fn a_starting_gcs_forgets_released_sim_devices_and_no_real_one() {
    let server = server().await;
    server.drones.set(ALPHA, claimed("a", 1, None));
    server.drones.set(BRAVO, claimed("b", 1, Some(8)));
    enroll_sim(&server, ALPHA, 250).await.unwrap();
    let (status, _) = server.enroll(request(BRAVO, Some(8), Some("브라보"))).await;
    assert_eq!(status, StatusCode::OK);
    server.release(ALPHA).await;
    server.release(BRAVO).await;

    let server = server.reopened().await;
    server.registry.forget_sim_vehicles().await.unwrap();
    let server = server.reopened().await;
    assert!(
        !server.registry.devices().contains_key(ALPHA),
        "released sim device gone"
    );
    assert!(
        server.registry.devices().contains_key(BRAVO),
        "released real device kept"
    );
    let left: Vec<u8> = server.registry.vehicles().keys().map(|s| s.get()).collect();
    assert_eq!(left, [8]);
}
