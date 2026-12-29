//! A fake Studio attaches over the real studio-link listener with the `sim-api` client, against
//! the real registry, link manager and fleet. Every socket is on loopback.

use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpListener as StdTcpListener, UdpSocket as StdUdpSocket};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use design_api::{DesignId, VehicleDesignRef};
use fleet_registry::{
    ClaimedDevice, Device, DevicePairing, Registry, RegistryError, RegistryOrigin,
};
use ops_api::{LinkControl, LinkEndpoint, LinkOrigin, LinkRole, LinkSpec, Sysid};
use serde_json::Value;
use sim_api::client::{Method, Request, Response, SimClient, Transport, TransportError};
use sim_api::{AttachRequest, AttachStep, SimCompanion, SimHostPort};
use simi_http::{Api, ApiError, BoxFuture};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    HEARTBEAT_DATA, MavAutopilot, MavMessage, MavType,
};
use simi_mavlink::mavlink::{self, MavHeader};
use simi_store::{Store, StoreError};
use tokio::sync::Notify;

use super::*;
use crate::assembly::ops::Ops;
use crate::assembly::studio_link::tests::{Gcs, Studio, accounts_on, paired, serve_gcs};

/// Drones that accept any claim, or refuse all of them. A held device answers its claim only
/// once released.
#[derive(Default)]
struct Companions {
    refuse: Mutex<bool>,
    hold: Mutex<Option<(String, Arc<Notify>)>>,
}

impl DevicePairing for Companions {
    fn code_digest(&self, code: &str) -> Option<[u8; 32]> {
        let mut digest = [0; 32];
        let code = code.as_bytes();
        (code.len() <= 32).then(|| {
            digest[..code.len()].copy_from_slice(code);
            digest
        })
    }

    fn pair<'a>(
        &'a self,
        _: SocketAddr,
        device_id: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<ClaimedDevice, RegistryError>> {
        let answer = if *self.refuse.lock().unwrap() {
            Err(RegistryError::AgentUnreachable)
        } else {
            Ok(ClaimedDevice {
                public_key: format!("pub-{device_id}"),
                encryption_key: format!("enc-{device_id}"),
                encryption_key_epoch: 1,
                declared_sysid: None,
            })
        };
        let hold = self
            .hold
            .lock()
            .unwrap()
            .clone()
            .filter(|(held, _)| held == device_id)
            .map(|(_, hold)| hold);
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.notified().await;
            }
            answer
        })
    }

    fn paired_with_us<'a>(&'a self, _: SocketAddr, _: &'a Device) -> BoxFuture<'a, bool> {
        Box::pin(async { false })
    }
}

/// Media ports that log what they do, refuse one step on request, and can hold the video start
/// until released.
#[derive(Default)]
struct Media {
    log: Mutex<Vec<String>>,
    refuse: Mutex<Option<AttachStep>>,
    hold_video: Mutex<Option<Arc<Notify>>>,
    logged: Notify,
}

impl Media {
    fn act(&self, step: AttachStep, what: String) -> Result<(), ApiError> {
        self.push(what);
        if *self.refuse.lock().unwrap() == Some(step) {
            return Err(SimHostError::LinkUnavailable.into());
        }
        Ok(())
    }

    fn undone(&self, what: String) -> BoxFuture<'_, ()> {
        self.push(what);
        Box::pin(async {})
    }

    fn push(&self, what: String) {
        self.log.lock().unwrap().push(what);
        self.logged.notify_waiters();
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    /// Waits until `what` is in the log, however long that takes.
    async fn until_logged(&self, what: &str) {
        loop {
            let logged = self.logged.notified();
            tokio::pin!(logged);
            logged.as_mut().enable();
            if self.log().iter().any(|entry| entry == what) {
                return;
            }
            logged.await;
        }
    }
}

impl SimCameraPort for Media {
    fn register<'a>(
        &'a self,
        sysid: Sysid,
        _: &'a VehicleDesignRef,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        let done = self.act(
            AttachStep::RegisterCamera,
            format!("camera {}", sysid.get()),
        );
        Box::pin(async move { done })
    }
    fn unregister(&self, sysid: Sysid) -> BoxFuture<'_, ()> {
        self.undone(format!("camera off {}", sysid.get()))
    }
}

impl SimVideoPort for Media {
    fn start(&self, sysid: Sysid, rtsp: SocketAddr) -> BoxFuture<'_, Result<(), ApiError>> {
        let hold = self.hold_video.lock().unwrap().clone();
        Box::pin(async move {
            if let Some(hold) = hold {
                self.push("video held".to_owned());
                hold.notified().await;
            }
            self.act(
                AttachStep::StartVideo,
                format!("video {} {rtsp}", sysid.get()),
            )
        })
    }
    fn stop(&self, sysid: Sysid) -> BoxFuture<'_, ()> {
        self.undone(format!("video off {}", sysid.get()))
    }
}

impl RelayPathPort for Media {
    fn register(&self, sysid: Sysid, _: SocketAddr) -> BoxFuture<'_, Result<(), ApiError>> {
        let done = self.act(
            AttachStep::RegisterRelayPath,
            format!("relay {}", sysid.get()),
        );
        Box::pin(async move { done })
    }
    fn unregister(&self, sysid: Sysid) -> BoxFuture<'_, ()> {
        self.undone(format!("relay off {}", sysid.get()))
    }
}

/// The client's transport: one request per TLS connection, with the Studio's certificate.
struct Tls {
    studio: Arc<Studio>,
    addr: SocketAddr,
}

impl Transport for Tls {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response, TransportError>> {
        Box::pin(async move {
            let method = match request.method {
                Method::Get => "GET",
                Method::Post => "POST",
                Method::Delete => "DELETE",
            };
            let authorization = request.authorization.unwrap_or_default();
            let headers = [("Authorization", authorization.as_str())];
            let (status, body, _) = self
                .studio
                .send(self.addr, method, &request.path, &headers, request.body)
                .await;
            Ok(Response { status, body })
        })
    }
}

struct Harness {
    gcs: Gcs,
    studio: Arc<Studio>,
    client: SimClient<Tls>,
    registry: Registry,
    ops: Ops,
    companions: Arc<Companions>,
    media: Arc<Media>,
}

async fn harness() -> Harness {
    harness_relaying(None).await
}

/// The harness with `relay` in place of the logging relay port.
async fn harness_relaying(relay: Option<Arc<dyn RelayPathPort>>) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store
        .migrate(&[
            simi_http::MIGRATIONS,
            accounts::MIGRATIONS,
            fleet_registry::MIGRATIONS,
            ops_link::MIGRATIONS,
            ops_records::MIGRATIONS,
            ops_vehicle::fence::MIGRATIONS,
        ])
        .await
        .unwrap();
    let accounts = accounts_on(&store, dir.path());
    let registry = Registry::open(store.clone()).await.unwrap();
    let names = registry.clone();
    let ops = Ops::start(
        store.clone(),
        crate::config::GcsConfig::default().mavlink_ports,
        Arc::new(move |sysid| names.name_of(sysid)),
        crate::assembly::ops::SigningStart::default(),
        None,
    )
    .await
    .unwrap();
    let companions = Arc::new(Companions::default());
    let media = Arc::new(Media::default());
    let host = SimHost::new(SimHostParts {
        registry: registry.clone(),
        manager: ops.manager.clone(),
        fleet: ops.fleet.clone(),
        vehicles: Arc::clone(&ops.vehicles),
        pairing: companions.clone(),
        media: SimMedia {
            camera: media.clone(),
            video: media.clone(),
            relay: relay.unwrap_or_else(|| media.clone()),
        },
        reserved_udp: vec![PortRange::single(47100)],
    });
    let gcs = serve_gcs(dir, store, accounts, host.routes()).await;
    let studio = Arc::new(Studio::new());
    let token = paired(&gcs, &studio).await;
    let client = SimClient::new(
        Tls {
            studio: Arc::clone(&studio),
            addr: gcs.link_addr,
        },
        &token,
    );
    Harness {
        gcs,
        studio,
        client,
        registry,
        ops,
        companions,
        media,
    }
}

/// Slots per test, so tests in parallel never share a port. The studio-link check uses 13.
fn request(slot: u8) -> AttachRequest {
    AttachRequest {
        studio_instance_id: "lab-1".to_owned(),
        run_id: format!("run-{slot}"),
        slot,
        vehicle_name: format!("sim {slot}"),
        sim_pc_addr: "127.0.0.1".parse().unwrap(),
        design_ref: VehicleDesignRef {
            id: DesignId::parse("quad-x").unwrap(),
            revision: 1,
            content_hash: "ab".repeat(32).parse().unwrap(),
        },
        companion: SimCompanion {
            device_id: format!("dx-SIM{slot:02}"),
            pairing_code: "ABCDE-FGHJK".to_owned(),
        },
    }
}

fn heartbeat(sysid: u8) -> Vec<u8> {
    let header = MavHeader {
        system_id: u32::from(sysid),
        component_id: 1,
        sequence: 0,
    };
    let message = MavMessage::HEARTBEAT(HEARTBEAT_DATA {
        autopilot: MavAutopilot::MAV_AUTOPILOT_PX4,
        mavtype: MavType::MAV_TYPE_QUADROTOR,
        ..HEARTBEAT_DATA::DEFAULT
    });
    let mut bytes = Vec::new();
    mavlink::write_v2_msg(&mut bytes, header, &message).unwrap();
    bytes
}

/// Waits up to five seconds for `done`, sending a HEARTBEAT of `sysid` to `port` every 100 ms
/// when given.
async fn until(mut done: impl FnMut() -> bool, beat: Option<(u8, u16)>, what: &str) {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    for _ in 0..50 {
        if done() {
            return;
        }
        if let Some((sysid, port)) = beat {
            let _ = socket.send_to(&heartbeat(sysid), ("127.0.0.1", port)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out: {what}");
}

fn refusal(error: sim_api::SimHostError) -> sim_api::Refusal {
    match error {
        sim_api::SimHostError::Refused(refusal) => refusal,
        other => panic!("not a refusal: {other:?}"),
    }
}

impl Harness {
    fn sim_links(&self) -> Vec<ops_api::LinkStatus> {
        self.ops
            .manager
            .link_statuses()
            .into_iter()
            .filter(|status| matches!(status.origin, LinkOrigin::Sim { .. }))
            .collect()
    }

    /// Nothing of an attachment is left: no sim link, no registry row or device, no fleet vehicle,
    /// and the MAVLink port binds again.
    async fn nothing_left(&self, sysid: u8, port: Option<u16>) {
        assert!(self.sim_links().is_empty(), "no sim link");
        assert!(self.registry.vehicles().is_empty(), "no registry row");
        assert!(self.registry.devices().is_empty(), "no paired device");
        let fleet = self.ops.vehicles.subscribe();
        let sysid = Sysid::new(sysid).unwrap();
        until(
            || !fleet.borrow().contains_key(&sysid),
            None,
            "fleet forgets",
        )
        .await;
        if let Some(port) = port {
            assert!(
                StdUdpSocket::bind(("127.0.0.1", port)).is_ok(),
                "port {port} free"
            );
        }
    }

    async fn event_origins(&self) -> Vec<(u8, String)> {
        self.ops.recorder.flush().await;
        self.gcs
            .store
            .read(|conn| {
                let mut statement =
                    conn.prepare("SELECT sysid, origin FROM gcs_events WHERE sysid IS NOT NULL")?;
                let rows = statement
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, StoreError>(rows)
            })
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn an_attached_vehicle_shows_as_sim_and_detach_leaves_no_trace() {
    let h = harness().await;
    let ask = request(9);
    let attached = h.client.attach(ask.clone()).await.unwrap();
    assert_eq!(attached.sysid, 250, "sims take the highest free sysid");
    assert_eq!(attached.ports.mavlink, 47136);
    assert_eq!(attached.studio, "studio-a");
    assert!(!attached.design_linked, "the GCS never imported the design");

    let links = h.sim_links();
    assert_eq!(links.len(), 1);
    assert_eq!(
        links[0].endpoint,
        LinkEndpoint::UdpListen {
            bind: "127.0.0.1:47136".parse().unwrap()
        }
    );
    let sysid = Sysid::new(250).unwrap();
    let vehicle = h.registry.vehicles()[&sysid].clone();
    assert!(vehicle.visible);
    assert_eq!(vehicle.name.as_str(), "sim 9");
    let origin = RegistryOrigin::Sim {
        studio: "studio-a".to_owned(),
        run_id: "run-9".to_owned(),
    };
    assert_eq!(vehicle.origin, origin);
    assert_eq!(
        h.media.log(),
        ["camera 250", "video 250 127.0.0.1:47138", "relay 250"]
    );

    let fleet = h.ops.vehicles.subscribe();
    let heard = || {
        fleet.borrow().get(&sysid).is_some_and(|vehicle| {
            matches!(vehicle.link, ops_api::LinkState::Alive { .. })
                && vehicle.origin
                    == ops_api::VehicleOrigin::Sim {
                        studio: "studio-a".to_owned(),
                        run_id: "run-9".to_owned(),
                    }
        })
    };
    until(
        heard,
        Some((250, 47136)),
        "the sim vehicle is heard, marked sim",
    )
    .await;
    let origins = h.event_origins().await;
    assert!(!origins.is_empty(), "the vehicle's events are recorded");
    assert!(
        origins
            .iter()
            .all(|(sysid, origin)| *sysid == 250 && origin == "sim"),
        "{origins:?}"
    );

    let again = h.client.attach(ask.clone()).await.unwrap();
    assert_eq!(
        again, attached,
        "the same request answers the same attachment"
    );
    assert_eq!(
        h.client.attachment(&attached.id).await,
        Ok(Some(attached.clone()))
    );

    h.client.detach(&attached.id).await.unwrap();
    h.nothing_left(250, Some(47136)).await;
    h.client.detach(&attached.id).await.unwrap();
    assert_eq!(h.client.attachment(&attached.id).await, Ok(None));
    assert_eq!(
        h.media.log()[3..],
        ["relay off 250", "video off 250", "camera off 250"]
    );
}

#[tokio::test]
async fn attach_rolls_back_each_failed_step() {
    let h = harness().await;
    let port = 47140;
    let squatter = StdUdpSocket::bind(("127.0.0.1", port)).unwrap();
    let refused = refusal(h.client.attach(request(10)).await.unwrap_err());
    assert_eq!(
        (refused.code.as_str(), refused.step),
        ("port_in_use", Some(AttachStep::OpenLink))
    );
    h.nothing_left(250, None).await;
    drop(squatter);

    *h.companions.refuse.lock().unwrap() = true;
    let refused = refusal(h.client.attach(request(10)).await.unwrap_err());
    assert_eq!(
        (refused.status, refused.code.as_str(), refused.step),
        (502, "agent_unreachable", Some(AttachStep::PairCompanion))
    );
    h.nothing_left(250, Some(port)).await;
    *h.companions.refuse.lock().unwrap() = false;

    for (failing, undone) in [
        (AttachStep::RegisterCamera, &[][..]),
        (AttachStep::StartVideo, &["camera off 250"][..]),
        (
            AttachStep::RegisterRelayPath,
            &["video off 250", "camera off 250"][..],
        ),
    ] {
        h.media.log.lock().unwrap().clear();
        *h.media.refuse.lock().unwrap() = Some(failing);
        let refused = refusal(h.client.attach(request(10)).await.unwrap_err());
        assert_eq!(refused.step, Some(failing));
        h.nothing_left(250, Some(port)).await;
        let log = h.media.log();
        assert_eq!(&log[log.len() - undone.len()..], undone, "{failing:?}");
    }
}

#[tokio::test]
async fn a_studio_that_hangs_up_mid_attach_still_gets_everything_undone() {
    let h = harness().await;
    let hold = Arc::new(Notify::new());
    *h.media.hold_video.lock().unwrap() = Some(Arc::clone(&hold));
    *h.media.refuse.lock().unwrap() = Some(AttachStep::StartVideo);
    let client = SimClient::new(
        Tls {
            studio: Arc::clone(&h.studio),
            addr: h.gcs.link_addr,
        },
        &paired(&h.gcs, &h.studio).await,
    );
    let call = tokio::spawn(async move { client.attach(request(11)).await });
    let media = Arc::clone(&h.media);
    until(
        || media.log().contains(&"video held".to_owned()),
        None,
        "the attach reaches the video step",
    )
    .await;
    assert_eq!(h.sim_links().len(), 1, "the link is open mid-attach");
    call.abort();
    let _ = call.await;
    hold.notify_one();
    let gone = || h.sim_links().is_empty() && h.registry.vehicles().is_empty();
    until(gone, None, "the hung-up attach rolls back").await;
    h.nothing_left(250, Some(47144)).await;
}

#[tokio::test]
async fn sysid_conflict_with_live_link() {
    let h = harness().await;
    let real_port = StdUdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    h.ops
        .manager
        .add_link(LinkSpec {
            endpoint: LinkEndpoint::UdpListen {
                bind: SocketAddr::from(([127, 0, 0, 1], real_port)),
            },
            role: LinkRole::Primary,
            origin: LinkOrigin::Manual,
        })
        .await
        .unwrap();
    let links = h.ops.manager.vehicle_links();
    until(
        || links.borrow().contains_key(&Sysid::new(250).unwrap()),
        Some((250, real_port)),
        "a real vehicle flies as 250",
    )
    .await;
    let admin = simi_http::Actor::User {
        id: 1,
        username: "admin".to_owned(),
        role: simi_http::Role::Admin,
    };
    let patch = fleet_registry::RegistryPatch {
        name: Some("real 249".to_owned()),
        ..Default::default()
    };
    h.registry
        .patch(Sysid::new(249).unwrap(), patch, admin)
        .await
        .unwrap();

    let attached = h.client.attach(request(12)).await.unwrap();
    assert_eq!(
        attached.sysid, 248,
        "neither the live 250 nor the registered 249"
    );

    let other = AttachRequest {
        run_id: "run-other".to_owned(),
        ..request(12)
    };
    let refused = refusal(h.client.attach(other).await.unwrap_err());
    assert_eq!(
        (refused.code.as_str(), refused.status),
        ("slot_in_use", 409)
    );
    let changed = AttachRequest {
        vehicle_name: "renamed".to_owned(),
        ..request(12)
    };
    let refused = refusal(h.client.attach(changed).await.unwrap_err());
    assert_eq!(refused.code, "attachment_conflict");
}

#[tokio::test]
async fn only_a_sim_attach_token_reaches_the_routes() {
    let h = harness().await;
    let body = serde_json::to_vec(&request(14)).unwrap();
    let path = "/api/sim/v1/attachments";
    let cookie = [("Cookie", h.gcs.cookie.as_str())];
    let (status, _, _) = h
        .studio
        .send(h.gcs.link_addr, "POST", path, &cookie, Some(body.clone()))
        .await;
    assert_eq!(status, 403, "an admin session is not a service token");
    let (status, _, _) = h
        .studio
        .send(h.gcs.link_addr, "POST", path, &[], Some(body.clone()))
        .await;
    assert_eq!(status, 401);
    let token = format!("Bearer {}", paired(&h.gcs, &h.studio).await);
    let stranger = Studio::new();
    let stolen = [("Authorization", token.as_str())];
    let (status, _, _) = stranger
        .send(h.gcs.link_addr, "POST", path, &stolen, Some(body))
        .await;
    assert_eq!(status, 403, "a token works only from its own certificate");
    assert!(h.sim_links().is_empty());
}

#[tokio::test]
async fn bad_requests_are_refused_before_any_step() {
    let h = harness().await;
    for (bad, field) in [
        (
            AttachRequest {
                slot: 16,
                ..request(15)
            },
            "slot",
        ),
        (
            AttachRequest {
                run_id: "has space".to_owned(),
                ..request(15)
            },
            "run_id",
        ),
        (
            AttachRequest {
                sim_pc_addr: "0.0.0.0".parse().unwrap(),
                ..request(15)
            },
            "sim_pc_addr",
        ),
        (
            AttachRequest {
                vehicle_name: " ".to_owned(),
                ..request(15)
            },
            "vehicle_name",
        ),
    ] {
        let refused = refusal(h.client.attach(bad).await.unwrap_err());
        assert_eq!(refused.code, "invalid_attach_request");
        assert_eq!(refused.params["field"], Value::from(field));
        assert_eq!(refused.step, None);
    }
    assert!(h.sim_links().is_empty());
    assert!(h.media.log().is_empty());
}

#[tokio::test]
async fn the_sim_routes_are_in_the_listener_document_behind_the_service_token() {
    {
        let h = harness().await;
        let host = SimHost::new(SimHostParts {
            registry: h.registry.clone(),
            manager: h.ops.manager.clone(),
            fleet: h.ops.fleet.clone(),
            vehicles: Arc::clone(&h.ops.vehicles),
            pairing: h.companions.clone(),
            media: SimMedia::unbuilt(),
            reserved_udp: Vec::new(),
        });
        let (_, document) = Api::new(h.gcs.ctx.clone())
            .nest(sim_api::SIM_API, host.routes())
            .into_parts();
        let document = serde_json::to_value(&document).unwrap();
        let paths = &document["paths"];
        for (path, method) in [
            ("/api/sim/v1/attachments", "post"),
            ("/api/sim/v1/attachments/{id}", "delete"),
            ("/api/sim/v1/attachments/{id}", "get"),
        ] {
            let operation = &paths[path][method];
            assert!(operation.is_object(), "{method} {path}");
            let security = operation["security"].to_string();
            assert!(security.contains("service"), "{method} {path}: {security}");
        }
        let schemas = &document["components"]["schemas"];
        for schema in [
            "AttachRequest",
            "Attachment",
            "SlotPorts",
            "VehicleDesignRef",
        ] {
            assert!(schemas[schema].is_object(), "{schema}");
        }
    }
}

#[tokio::test]
async fn detach_idempotent() {
    let h = harness().await;
    let attached = h.client.attach(request(8)).await.unwrap();
    for _ in 0..3 {
        h.client.detach(&attached.id).await.unwrap();
    }
    h.nothing_left(attached.sysid, Some(attached.ports.mavlink))
        .await;
    h.client
        .detach(&sim_api::AttachmentId::new("never-attached".to_owned()))
        .await
        .unwrap();
    let again = h.client.attach(request(8)).await.unwrap();
    assert_ne!(again.id, attached.id, "a detached attachment is gone");
    assert_eq!(again.sysid, attached.sysid, "its sysid is free again");
}

/// A link the operator added on loopback, as a real vehicle's.
async fn real_link(h: &Harness) -> u16 {
    let port = StdUdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    h.ops
        .manager
        .add_link(LinkSpec {
            endpoint: LinkEndpoint::UdpListen {
                bind: SocketAddr::from(([127, 0, 0, 1], port)),
            },
            role: LinkRole::Recovery,
            origin: LinkOrigin::Manual,
        })
        .await
        .unwrap();
    port
}

fn origin_of(h: &Harness, sysid: u8) -> Option<ops_api::VehicleOrigin> {
    h.ops
        .vehicles
        .snapshot(Sysid::new(sysid).unwrap())
        .map(|vehicle| vehicle.origin.clone())
}

#[tokio::test]
async fn a_real_link_that_takes_the_sysid_ends_the_sim_attachment() {
    let h = harness().await;
    let attached = h.client.attach(request(1)).await.unwrap();
    let (sysid, port) = (attached.sysid, attached.ports.mavlink);
    until(
        || {
            matches!(
                origin_of(&h, sysid),
                Some(ops_api::VehicleOrigin::Sim { .. })
            )
        },
        Some((sysid, port)),
        "the sim vehicle shows as sim",
    )
    .await;
    let before = h.event_origins().await.len();

    let real = real_link(&h).await;
    until(
        || origin_of(&h, sysid) == Some(ops_api::VehicleOrigin::Real),
        Some((sysid, real)),
        "the vehicle a real link hears shows as real",
    )
    .await;
    let attachment = || async { h.client.attachment(&attached.id).await.unwrap() };
    for _ in 0..50 {
        if attachment().await.unwrap().state == sim_api::AttachmentState::Displaced {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        attachment().await.unwrap().state,
        sim_api::AttachmentState::Displaced
    );
    assert!(h.sim_links().is_empty(), "the sim link is closed");
    assert!(h.registry.vehicles().is_empty(), "the sim row is gone");
    assert!(h.registry.devices().is_empty(), "the sim device is gone");
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    socket
        .send_to(&heartbeat(sysid), ("127.0.0.1", real))
        .await
        .unwrap();
    let origins = h.event_origins().await;
    assert!(
        origins[before..].iter().all(|(_, origin)| origin == "real"),
        "events after the takeover are real: {origins:?}"
    );

    h.client.detach(&attached.id).await.unwrap();
    assert_eq!(h.client.attachment(&attached.id).await, Ok(None));
    assert_eq!(origin_of(&h, sysid), Some(ops_api::VehicleOrigin::Real));
    assert!(
        h.ops
            .manager
            .vehicle_links()
            .borrow()
            .contains_key(&Sysid::new(sysid).unwrap()),
        "the real vehicle stays listed"
    );
}

#[tokio::test]
async fn an_attach_whose_sysid_is_taken_midway_fails_and_rolls_back() {
    let h = harness().await;
    let hold = Arc::new(Notify::new());
    *h.media.hold_video.lock().unwrap() = Some(Arc::clone(&hold));
    let client = SimClient::new(
        Tls {
            studio: Arc::clone(&h.studio),
            addr: h.gcs.link_addr,
        },
        &paired(&h.gcs, &h.studio).await,
    );
    let call = tokio::spawn(async move { client.attach(request(2)).await });
    let media = Arc::clone(&h.media);
    until(
        || media.log().contains(&"video held".to_owned()),
        None,
        "the attach reaches the video step",
    )
    .await;
    let real = real_link(&h).await;
    until(
        || origin_of(&h, 250) == Some(ops_api::VehicleOrigin::Real),
        Some((250, real)),
        "a real vehicle flies as 250",
    )
    .await;
    hold.notify_one();
    let refused = refusal(call.await.unwrap().unwrap_err());
    assert_eq!(
        (refused.status, refused.code.as_str()),
        (409, "sysid_taken")
    );
    assert!(h.sim_links().is_empty());
    assert!(h.registry.vehicles().is_empty());
    assert!(h.registry.devices().is_empty());
    assert_eq!(origin_of(&h, 250), Some(ops_api::VehicleOrigin::Real));
}

#[tokio::test]
async fn a_sim_pc_is_the_studio_itself_or_this_pc() {
    let h = harness().await;
    let elsewhere = AttachRequest {
        sim_pc_addr: "192.0.2.10".parse().unwrap(),
        ..request(3)
    };
    let refused = refusal(h.client.attach(elsewhere).await.unwrap_err());
    assert_eq!(
        (refused.code.as_str(), refused.step),
        ("sim_pc_not_studio", None)
    );
    assert!(h.sim_links().is_empty());
    assert!(h.registry.devices().is_empty(), "no claim reached anything");
}

#[tokio::test]
async fn a_slow_pairing_holds_up_no_other_slot() {
    let h = harness().await;
    let hold = Arc::new(Notify::new());
    let slow = request(4);
    *h.companions.hold.lock().unwrap() =
        Some((slow.companion.device_id.clone(), Arc::clone(&hold)));
    let token = paired(&h.gcs, &h.studio).await;
    let client = || {
        SimClient::new(
            Tls {
                studio: Arc::clone(&h.studio),
                addr: h.gcs.link_addr,
            },
            &token,
        )
    };
    let slow_client = client();
    let held = tokio::spawn(async move { slow_client.attach(slow).await });
    until(
        || h.sim_links().len() == 1,
        None,
        "the slow attach opened its link",
    )
    .await;

    let quick = tokio::time::timeout(Duration::from_secs(5), client().attach(request(5)))
        .await
        .expect("another slot attaches while one pairing waits")
        .unwrap();
    hold.notify_one();
    let slow = held.await.unwrap().unwrap();
    assert_ne!(slow.sysid, quick.sysid);
}

/// A real relay whose MediaMTX is not there: nothing listens on its port.
fn unreachable_relay() -> Arc<ops_video::Relay> {
    let port = StdTcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    Arc::new(ops_video::Relay::new(ops_video::api::MediaApi::new(
        format!("http://127.0.0.1:{port}"),
    )))
}

#[tokio::test]
async fn attach_registers_relay_detach_and_displace_remove_it() {
    let relay = unreachable_relay();
    let h = harness_relaying(Some(relay.clone())).await;
    let sim = Sysid::new(250).unwrap();

    let attached = h.client.attach(request(6)).await.unwrap();
    assert_eq!(attached.sysid, 250);
    assert_eq!(
        relay.desired(),
        BTreeMap::from([(sim, "rtsp://127.0.0.1:47126/main.264".to_owned())]),
        "slot 6 pulls 47102+4*6 on the sim PC"
    );
    h.client.detach(&attached.id).await.unwrap();
    assert!(relay.desired().is_empty(), "detach drops the relay path");

    let attached = h.client.attach(request(6)).await.unwrap();
    assert_eq!(attached.sysid, 250);
    assert!(relay.desired().contains_key(&sim));
    h.media.log.lock().unwrap().clear();
    let mut links = h.ops.manager.vehicle_links();
    let real = real_link(&h).await;
    // A real vehicle beats on its own; the pace only feeds the link, and no wait below is timed.
    let vehicle = tokio::spawn(async move {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        loop {
            let _ = socket.send_to(&heartbeat(250), ("127.0.0.1", real)).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    links
        .wait_for(|links| links.get(&sim).is_some_and(|vehicle| !vehicle.sim))
        .await
        .unwrap();
    // The undo runs relay, video, camera: the camera entry means the relay step is done.
    h.media.until_logged("camera off 250").await;
    vehicle.abort();
    assert!(
        relay.desired().is_empty(),
        "displacement drops the relay path"
    );
    assert_eq!(
        h.client
            .attachment(&attached.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        sim_api::AttachmentState::Displaced
    );
}

#[tokio::test]
async fn relay_never_fails_attach() {
    let relay = unreachable_relay();
    let h = harness_relaying(Some(relay.clone())).await;
    let attached = h.client.attach(request(7)).await.unwrap();
    assert_eq!(attached.state, sim_api::AttachmentState::Attached);
    assert_eq!(
        h.client
            .attachment(&attached.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        sim_api::AttachmentState::Attached
    );
    assert_eq!(
        relay.desired().get(&Sysid::new(attached.sysid).unwrap()),
        Some(&"rtsp://127.0.0.1:47130/main.264".to_owned())
    );
}
