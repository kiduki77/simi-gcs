//! G4-22 section 2.9 in `Commander`: every GCS entry into the mission runs the safety check
//! first (spec C-8), emergency verbs never wait for it, and a pad order backs off a refused resume.

mod support;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use ops_api::{
    FieldGroup, IdentityState, OnboardItem, PadHold, RejectReason, UnverifiedCause, UnverifiedKind,
    VerifyReuse,
};
use ops_vehicle::{Command, CommandSource, Commander, IssueError, ItemNo, Layer, ModeName, Mps};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, Role};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, MavCmd, MavMessage,
};
use simi_store::Store;
use support::*;
use tempfile::TempDir;
use tower::ServiceExt;

const HOME_LAT_E7: i32 = 375_000_000;
const AUTO: u32 = 3;
const LOITER: u32 = 5;
const BRAKE: u32 = 17;
/// No ArduCopter mode has this number.
const UNKNOWN_MODE: u32 = 99;
const PX4_LOITER: u32 = (4 << 16) | (3 << 24);
const PX4_MISSION: u32 = (4 << 16) | (4 << 24);

fn report(alt_m: f64) -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: HOME_LAT_E7,
        lon: 1_270_000_000,
        relative_alt: (alt_m * 1000.0) as i32,
        hdg: 9_000,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

/// Armed in `custom_mode`, 20 m up, heartbeating once a second.
async fn flying(rig: &Rig, id: u8, custom_mode: u32) -> Pulse {
    rig.identity(id, IdentityState::Ok);
    let pulse = rig.pulse(L1, id, custom_mode);
    rig.send(L1, id, home(HOME_LAT_E7));
    rig.send(L1, id, report(20.0));
    settle().await;
    pulse
}

/// Disarmed on the ground in `custom_mode`, one heartbeat.
async fn on_ground(rig: &Rig, id: u8, custom_mode: u32) {
    rig.identity(id, IdentityState::Ok);
    rig.send(L1, id, heartbeat(custom_mode, false));
    rig.send(L1, id, home(HOME_LAT_E7));
    rig.send(L1, id, report(0.0));
    settle().await;
}

fn mission_start() -> Command {
    Command::MissionStart {
        first_item: ItemNo(0),
    }
}

fn set_mode(name: &str) -> Command {
    Command::SetMode {
        mode: ModeName::new(name).unwrap(),
    }
}

fn fresh(id: u8) -> Verified {
    Verified {
        sysid: sysid(id),
        reuse: VerifyReuse::Fresh,
    }
}

async fn operator(commander: &Commander, id: u8, command: Command) -> Result<(), IssueError> {
    commander
        .issue(sysid(id), command, CommandSource::Operator)
        .await
        .map(drop)
}

fn unverified(cause: UnverifiedCause) -> Result<(), IssueError> {
    Err(IssueError::Rejected(RejectReason::SafetyUnverified(cause)))
}

fn set_modes(link: &FakeControl, id: u8) -> Vec<u32> {
    link.sent()
        .iter()
        .filter(|sent| sent.sysid == sysid(id))
        .filter_map(|sent| match sent.message() {
            MavMessage::COMMAND_LONG(c) if c.command == MavCmd::MAV_CMD_DO_SET_MODE => {
                Some(c.param2 as u32)
            }
            _ => None,
        })
        .collect()
}

/// V1.
#[tokio::test(start_paused = true)]
async fn mission_start_verifies_safety() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1, mavlink_guided()).await;
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    let commander = commander_safety(&rig, &link, None, &safety);

    operator(&commander, 1, mission_start()).await.unwrap();
    assert_eq!(safety.calls(), vec![fresh(1)]);
    // 125-A3: an ArduCopter start is two frames.
    assert_eq!(link.sent().len(), 2, "the start went out after the check");

    let cause = UnverifiedCause::Differs {
        name: ops_api::ParamName::new("RTL_ALT").unwrap(),
    };
    safety.answer(Err(cause.clone()));
    assert_eq!(
        operator(&commander, 1, mission_start()).await,
        unverified(cause)
    );
    assert_eq!(link.sent().len(), 2, "nothing went out");
}

/// #125, S34. The safety check runs once, before the item frame. The start frame goes without a
/// second check, a refused check sends nothing and names no stage, and a vehicle in its mission
/// mode is refused before any check.
#[tokio::test(start_paused = true)]
async fn a11_start_verifies_once_before_its_first_frame() {
    let rig = Rig::new();
    let pulse = flying(&rig, 1, BRAKE).await;
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    let checking = safety.hold();
    let item = link.answer_held(Some(Ok(())));
    let commander = commander_safety(&rig, &link, None, &safety);

    let start = tokio::spawn({
        let commander = commander.clone();
        async move { operator(&commander, 1, mission_start()).await }
    });
    safety.until_calls(1).await;
    settle().await;
    assert!(
        link.sent().is_empty(),
        "nothing goes before the check passes"
    );
    checking.notify_one();
    link.until_queued(1).await;
    item.release();
    assert_eq!(start.await.unwrap(), Ok(()));
    assert_eq!(link.sent().len(), 2, "the item frame and the start frame");
    assert_eq!(safety.calls(), vec![fresh(1)], "one check for both frames");

    let safety = FakeSafety::default();
    let commander = commander_safety(&rig, &link, None, &safety);
    let cause = UnverifiedCause::Differs {
        name: ops_api::ParamName::new("RTL_ALT").unwrap(),
    };
    safety.answer(Err(cause.clone()));
    assert_eq!(
        operator(&commander, 1, mission_start()).await,
        unverified(cause),
        "a refused check sends nothing, so the error has no stage"
    );
    assert_eq!(link.sent().len(), 2, "nothing more went out");

    pulse.set(AUTO);
    run_for(Duration::from_millis(1_100)).await;
    assert_eq!(
        operator(&commander, 1, mission_start()).await,
        Err(IssueError::Rejected(RejectReason::InMissionMode {
            mode: simi_mavlink::mode_table(simi_mavlink::Firmware::ArduPilot)
                .by_name("AUTO")
                .unwrap()
        }))
    );
    assert_eq!(
        safety.calls().len(),
        1,
        "the mission mode refuses before the check"
    );
    assert_eq!(link.sent().len(), 2, "nothing more went out");
}

fn mavlink_guided() -> u32 {
    GUIDED
}

/// V9.
#[tokio::test(start_paused = true)]
async fn emergency_verbs_never_verify_safety() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1, mavlink_guided()).await;
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    // A check that never ends: anything that waits for it would hang.
    let _never = safety.hold();
    let commander = commander_safety(&rig, &link, None, &safety);
    for command in [
        Command::Rtl,
        Command::Land,
        Command::ChangeSpeed {
            mps: Mps::new(5.0).unwrap(),
        },
        Command::Pause,
        set_mode("LOITER"),
        set_mode("GUIDED"),
    ] {
        let label = format!("{command:?}");
        let issued =
            tokio::time::timeout(Duration::from_secs(5), operator(&commander, 1, command)).await;
        assert!(issued.is_ok(), "{label} waited for the safety check");
    }
    assert!(safety.calls().is_empty(), "{:?}", safety.calls());
}

/// V11.
#[tokio::test(start_paused = true)]
async fn mission_mode_entries_verify_safety() {
    let rig = Rig::new();
    let pulse = flying(&rig, 1, mavlink_guided()).await;
    let link = FakeControl::default();
    let _mission = rig.mission_reports(&link, 1, 5);
    settle().await;
    let safety = FakeSafety::default();
    let commander = commander_safety(&rig, &link, None, &safety);

    operator(&commander, 1, mission_start()).await.unwrap();
    assert_eq!(safety.calls().len(), 1, "mission_start");
    operator(&commander, 1, set_mode("AUTO")).await.unwrap();
    assert_eq!(safety.calls().len(), 2, "set_mode into the mission");
    pulse.set(BRAKE);
    run_for(Duration::from_secs(2)).await;
    operator(&commander, 1, Command::Continue).await.unwrap();
    assert_eq!(safety.calls().len(), 3, "continue resumes the mission");
    operator(&commander, 1, set_mode("LOITER")).await.unwrap();
    assert_eq!(safety.calls().len(), 3, "not a mission mode");
    assert!(safety.calls().iter().all(|call| *call == fresh(1)));
}

/// V14.
#[tokio::test(start_paused = true)]
async fn newer_command_wins_over_verifying_start() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1, mavlink_guided()).await;
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    let release = safety.hold();
    let commander = commander_safety(&rig, &link, None, &safety);

    let start = tokio::spawn({
        let commander = commander.clone();
        async move { operator(&commander, 1, mission_start()).await }
    });
    settle().await;
    assert_eq!(safety.calls().len(), 1, "the start is being checked");
    operator(&commander, 1, Command::Rtl).await.unwrap();
    release.notify_one();
    assert_eq!(start.await.unwrap(), Err(IssueError::Overtaken));
    let sent: Vec<_> = link.messages();
    assert_eq!(sent.len(), 1, "only the RTL went out: {sent:?}");
}

/// V15.
#[tokio::test(start_paused = true)]
async fn continue_refused_when_unverified_stays_held() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1, BRAKE).await;
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    let commander = commander_safety(&rig, &link, None, &safety);

    safety.answer(Err(UnverifiedCause::NeverPushed));
    assert_eq!(
        operator(&commander, 1, Command::Continue).await,
        unverified(UnverifiedCause::NeverPushed)
    );
    assert!(link.sent().is_empty(), "the vehicle stays in its hold");
    operator(&commander, 1, Command::Rtl)
        .await
        .expect("RTL always goes");
    operator(&commander, 1, Command::Land)
        .await
        .expect("land always goes");
    assert_eq!(safety.calls().len(), 1);
}

/// V16.
#[tokio::test(start_paused = true)]
async fn start_revalidates_after_verify() {
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, heartbeat(GUIDED, true));
    rig.send(L1, 1, home(HOME_LAT_E7));
    rig.send(L1, 1, report(0.0));
    settle().await;
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    let release = safety.hold();
    let commander = commander_safety(&rig, &link, None, &safety);

    let start = tokio::spawn({
        let commander = commander.clone();
        async move { operator(&commander, 1, mission_start()).await }
    });
    settle().await;
    // The vehicle disarms while the check reads.
    rig.send(L1, 1, heartbeat(GUIDED, false));
    settle().await;
    release.notify_one();
    let result = start.await.unwrap();
    assert!(
        matches!(result, Err(IssueError::Rejected(ref reason)) if !matches!(reason, RejectReason::SafetyUnverified(_))),
        "the start is judged again on the vehicle as it is now: {result:?}"
    );
    assert!(link.sent().is_empty());
}

/// V21.
#[tokio::test(start_paused = true)]
async fn operator_commands_always_verify_fresh() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1, BRAKE).await;
    let link = FakeControl::default();
    let _mission = rig.mission_reports(&link, 1, 5);
    settle().await;
    let safety = FakeSafety::default();
    let commander = commander_safety(&rig, &link, None, &safety);
    operator(&commander, 1, Command::Continue).await.unwrap();
    operator(&commander, 1, mission_start()).await.unwrap();
    assert_eq!(
        safety.calls(),
        vec![fresh(1), fresh(1)],
        "an armed vehicle, still fresh"
    );

    // A pad order's resume of an armed vehicle may reuse a recent pass.
    let rig = Rig::new();
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    let commander = commander_safety(&rig, &link, None, &safety);
    let _pulses = two_on_one_pad(&rig, &commander).await;
    hold_low(&rig, &link).await;
    rig.send(L1, 1, report(36.0));
    settle().await;
    assert_eq!(set_modes(&link, 2), vec![BRAKE, AUTO]);
    assert_eq!(
        safety.calls(),
        vec![Verified {
            sysid: sysid(2),
            reuse: VerifyReuse::RecentPass
        }]
    );
}

/// Vehicle 1 flies the higher layer at 40 m, vehicle 2 the lower at 20 m.
async fn two_on_one_pad(rig: &Rig, commander: &Commander) -> (Pulse, Pulse) {
    let pulses = (flying(rig, 1, GUIDED).await, flying(rig, 2, GUIDED).await);
    rig.send(L1, 1, report(5.0));
    rig.send(L1, 2, report(5.0));
    settle().await;
    let layers = [
        Layer {
            sysid: sysid(1),
            layer_m: 40.0,
        },
        Layer {
            sysid: sysid(2),
            layer_m: 20.0,
        },
    ];
    commander.register_pad_order(&layers, 15.0);
    settle().await;
    pulses
}

/// The low vehicle reaches its layer under the high one: the order holds it.
async fn hold_low(rig: &Rig, link: &FakeControl) {
    rig.send(L1, 1, report(25.0));
    rig.send(L1, 2, report(18.0));
    settle().await;
    assert_eq!(set_modes(link, 2), vec![BRAKE]);
    assert_eq!(
        rig.vehicle(2).pending.pad_order.and_then(|wait| wait.hold),
        Some(PadHold::Held)
    );
}

fn resume_refused(rig: &Rig, id: u8) -> Option<UnverifiedKind> {
    rig.vehicle(id)
        .pending
        .pad_order
        .and_then(|wait| wait.resume_refused)
}

/// Fleet changes for `span`: both vehicles report every 100 ms.
async fn churn(rig: &Rig, span: Duration) {
    let step = Duration::from_millis(100);
    let mut left = span;
    while !left.is_zero() {
        rig.send(L1, 1, report(36.0));
        rig.send(L1, 2, report(18.0));
        advance(step).await;
        left = left.saturating_sub(step);
    }
}

/// V22, V6c.
#[tokio::test(start_paused = true)]
async fn pad_order_stops_on_permanent_refusal() {
    for (cause, kind) in [
        (UnverifiedCause::NeverPushed, UnverifiedKind::NeverPushed),
        (
            UnverifiedCause::Differs {
                name: ops_api::ParamName::new("RTL_ALT").unwrap(),
            },
            UnverifiedKind::Differs,
        ),
        (UnverifiedCause::BoardChanged, UnverifiedKind::BoardChanged),
    ] {
        let rig = Rig::new();
        let link = FakeControl::default();
        let safety = FakeSafety::default();
        safety.always(Err(cause.clone()));
        let commander = commander_safety(&rig, &link, None, &safety);
        let _pulses = two_on_one_pad(&rig, &commander).await;
        hold_low(&rig, &link).await;
        rig.send(L1, 1, report(36.0));
        settle().await;
        assert_eq!(set_modes(&link, 2), vec![BRAKE], "{kind:?}: not resumed");
        assert_eq!(resume_refused(&rig, 2), Some(kind));
        churn(&rig, Duration::from_secs(30)).await;
        assert_eq!(safety.calls().len(), 1, "{kind:?}: never asked again");
        assert_eq!(set_modes(&link, 2), vec![BRAKE], "{kind:?}: stays held");
        assert_eq!(resume_refused(&rig, 2), Some(kind));
    }
}

/// V23.
#[tokio::test(start_paused = true)]
async fn pad_order_backs_off_on_transient_refusal() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    safety.answer(Err(UnverifiedCause::Unreadable { name: None }));
    let commander = commander_safety(&rig, &link, None, &safety);
    let _pulses = two_on_one_pad(&rig, &commander).await;
    hold_low(&rig, &link).await;
    rig.send(L1, 1, report(36.0));
    settle().await;
    assert_eq!(safety.calls().len(), 1);
    assert_eq!(resume_refused(&rig, 2), Some(UnverifiedKind::Unreadable));
    churn(&rig, Duration::from_millis(4800)).await;
    assert_eq!(safety.calls().len(), 1, "no resend before 5 s");
    assert_eq!(resume_refused(&rig, 2), Some(UnverifiedKind::Unreadable));
    churn(&rig, Duration::from_millis(400)).await;
    assert_eq!(
        safety.calls().len(),
        2,
        "resent on the first judgment after 5 s"
    );
    assert_eq!(set_modes(&link, 2), vec![BRAKE, AUTO]);
    assert_eq!(resume_refused(&rig, 2), None);
}

/// V24.
#[tokio::test(start_paused = true)]
async fn operator_command_releases_refused_member() {
    for release in [Command::Continue, Command::Rtl] {
        let rig = Rig::new();
        let link = FakeControl::default();
        let safety = FakeSafety::default();
        safety.answer(Err(UnverifiedCause::NeverPushed));
        let commander = commander_safety(&rig, &link, None, &safety);
        let _pulses = two_on_one_pad(&rig, &commander).await;
        hold_low(&rig, &link).await;
        rig.send(L1, 1, report(36.0));
        settle().await;
        assert_eq!(resume_refused(&rig, 2), Some(UnverifiedKind::NeverPushed));
        let _mission = rig.mission_reports(&link, 2, 5);
        settle().await;

        let label = format!("{release:?}");
        operator(&commander, 2, release)
            .await
            .unwrap_or_else(|e| panic!("{label}: {e:?}"));
        settle().await;
        assert_eq!(
            rig.vehicle(2).pending.pad_order,
            None,
            "{label} takes it out of the order"
        );
    }
}

/// V25.
#[tokio::test(start_paused = true)]
async fn pad_order_never_floods_verify() {
    let rig = Rig::new();
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    safety.always(Err(UnverifiedCause::Timeout));
    let commander = commander_safety(&rig, &link, None, &safety);
    let _pulses = two_on_one_pad(&rig, &commander).await;
    hold_low(&rig, &link).await;
    churn(&rig, Duration::from_secs(20)).await;
    let calls = safety.calls().len();
    assert!(
        (1..=5).contains(&calls),
        "at most one check per 5 s: {calls}"
    );

    let rig = Rig::new();
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    safety.always(Err(UnverifiedCause::NeverPushed));
    let commander = commander_safety(&rig, &link, None, &safety);
    let _pulses = two_on_one_pad(&rig, &commander).await;
    hold_low(&rig, &link).await;
    churn(&rig, Duration::from_secs(20)).await;
    assert_eq!(safety.calls().len(), 1, "a permanent refusal is asked once");
}

/// V27.
#[tokio::test(start_paused = true)]
async fn arm_in_mission_mode_verifies_safety() {
    let rig = Rig::new();
    on_ground(&rig, 1, AUTO).await;
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    let commander = commander_safety(&rig, &link, None, &safety);
    safety.answer(Err(UnverifiedCause::NeverPushed));
    assert_eq!(
        operator(&commander, 1, Command::Arm).await,
        unverified(UnverifiedCause::NeverPushed)
    );
    assert!(link.sent().is_empty());
    operator(&commander, 1, Command::Arm).await.unwrap();
    assert_eq!(safety.calls(), vec![fresh(1), fresh(1)]);
    assert_eq!(link.sent().len(), 1);
}

/// V28.
#[tokio::test(start_paused = true)]
async fn arm_with_unknown_mode_verifies_safety() {
    let rig = Rig::new();
    on_ground(&rig, 1, UNKNOWN_MODE).await;
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    let commander = commander_safety(&rig, &link, None, &safety);
    operator(&commander, 1, Command::Arm).await.unwrap();
    assert_eq!(
        safety.calls(),
        vec![fresh(1)],
        "a mode not in the table may be the mission"
    );

    // A mode last seen long ago is stale: it may have changed to AUTO since.
    let rig = Rig::new();
    on_ground(&rig, 1, LOITER).await;
    advance(Duration::from_secs(30)).await;
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    let commander = commander_safety(&rig, &link, None, &safety);
    let _ = operator(&commander, 1, Command::Arm).await;
    assert_eq!(safety.calls(), vec![fresh(1)], "a stale mode is checked");
}

/// V29.
#[tokio::test(start_paused = true)]
async fn arm_outside_mission_mode_skips_verify() {
    for mode in [GUIDED, LOITER] {
        let rig = Rig::new();
        on_ground(&rig, 1, mode).await;
        let link = FakeControl::default();
        let safety = FakeSafety::default();
        let _never = safety.hold();
        let commander = commander_safety(&rig, &link, None, &safety);
        let armed = tokio::time::timeout(
            Duration::from_secs(5),
            operator(&commander, 1, Command::Arm),
        )
        .await;
        assert!(matches!(armed, Ok(Ok(()))), "mode {mode}: {armed:?}");
        assert!(safety.calls().is_empty(), "mode {mode}");
    }
}

struct Operator;

impl Authenticator for Operator {
    fn identify<'a>(&'a self, _: &'a HeaderMap) -> BoxFuture<'a, Result<Option<Actor>, ApiError>> {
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

/// G4-37 V6: a start refused for the onboard fence or rally list names the item.
#[tokio::test(start_paused = true)]
async fn start_refusal_names_onboard_item() {
    let rig = Rig::new();
    let _pulse = flying(&rig, 1, mavlink_guided()).await;
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    let commander = commander_safety(&rig, &link, None, &safety);
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    let (router, _) = Api::new(ApiContext::new(store, Arc::new(Operator)))
        .nest(
            "/api/ops/v1",
            ops_vehicle::command::http::routes(commander.clone()),
        )
        .into_parts();

    for (cause, kind, item) in [
        (
            UnverifiedCause::OnboardDiffers {
                item: OnboardItem::Fence,
            },
            "differs",
            "fence",
        ),
        (
            UnverifiedCause::OnboardUnreadable {
                item: OnboardItem::Rally,
            },
            "unreadable",
            "rally",
        ),
    ] {
        safety.answer(Err(cause));
        let request = Request::post("/api/ops/v1/vehicles/1/commands")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"verb":"mission_start"}"#))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "safety_unverified", "{body}");
        assert_eq!(body["params"]["cause"], kind, "{body}");
        assert_eq!(body["params"]["item"], item, "{body}");
    }
    assert!(link.sent().is_empty(), "nothing went out");
}

/// PX4 1, its identity trusted, 20 m up in `custom_mode`, armed or not, heartbeating once a second.
async fn px4(rig: &Rig, custom_mode: u32, armed: bool) -> Pulse {
    rig.identity(1, IdentityState::Ok);
    let pulse = rig.pulse_px4(L1, 1, custom_mode);
    pulse.set_armed(armed);
    rig.send(L1, 1, home(HOME_LAT_E7));
    rig.send(L1, 1, report(20.0));
    settle().await;
    pulse
}

/// #126 M4, I4. A PX4 start whose armed went stale is refused before the safety check: no
/// parameter read, no message and no frame.
#[tokio::test(start_paused = true)]
async fn a11_px4_stale_mission_start_never_verifies() {
    let rig = Rig::new();
    let pulse = px4(&rig, PX4_LOITER, true).await;
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    let transfer = FakeTransfer::default();
    let commander = commander_transfer(&rig, &link, &safety, &transfer);
    drop(pulse);
    tokio::time::advance(Duration::from_secs(3)).await;
    settle().await;

    assert_eq!(
        operator(&commander, 1, mission_start()).await,
        Err(IssueError::Rejected(RejectReason::Stale(FieldGroup::Armed)))
    );
    assert!(safety.calls().is_empty(), "{:?}", safety.calls());
    assert!(transfer.calls().is_empty(), "{:?}", transfer.calls());
    assert!(link.sent().is_empty(), "{:?}", link.messages());
}

/// #126 M13. A PX4 start seen armed on arrival is judged again after the safety check, which may
/// take seconds. Armed gone stale or seen disarmed meanwhile refuses it, and nothing goes.
#[tokio::test(start_paused = true)]
async fn a11_px4_armed_stale_after_verify_refuses() {
    for (case, disarms, expected) in [
        (
            "armed gone stale",
            false,
            RejectReason::Stale(FieldGroup::Armed),
        ),
        ("seen disarmed", true, RejectReason::Disarmed),
    ] {
        let rig = Rig::new();
        let pulse = px4(&rig, PX4_LOITER, true).await;
        let link = FakeControl::default();
        let safety = FakeSafety::default();
        let checking = safety.hold();
        let transfer = FakeTransfer::default();
        let commander = commander_transfer(&rig, &link, &safety, &transfer);

        let start = tokio::spawn({
            let commander = commander.clone();
            async move { operator(&commander, 1, mission_start()).await }
        });
        safety.until_calls(1).await;
        let _pulse = if disarms {
            pulse.set_armed(false);
            run_for(Duration::from_millis(1_100)).await;
            Some(pulse)
        } else {
            drop(pulse);
            run_for(Duration::from_secs(3)).await;
            None
        };
        checking.notify_one();
        assert_eq!(
            start.await.unwrap(),
            Err(IssueError::Rejected(expected)),
            "{case}"
        );
        assert!(transfer.calls().is_empty(), "{case}: no message");
        assert!(link.sent().is_empty(), "{case}: {:?}", link.messages());
    }
}

/// #126 M39. An arm in MISSION waits for its safety check when a PX4 start comes. The start is
/// newer, so the arm is overtaken; the start is refused for the vehicle seen disarmed. Nothing
/// goes. A regression guard: both refusals hold before #126.
#[tokio::test(start_paused = true)]
async fn a11_px4_start_overtakes_an_arm_in_its_check() {
    let rig = Rig::new();
    let _pulse = px4(&rig, PX4_MISSION, false).await;
    let link = FakeControl::default();
    let safety = FakeSafety::default();
    let checking = safety.hold();
    let transfer = FakeTransfer::default();
    let commander = commander_transfer(&rig, &link, &safety, &transfer);

    let arm = tokio::spawn({
        let commander = commander.clone();
        async move { operator(&commander, 1, Command::Arm).await }
    });
    safety.until_calls(1).await;
    assert_eq!(
        operator(&commander, 1, mission_start()).await,
        Err(IssueError::Rejected(RejectReason::Disarmed))
    );
    checking.notify_one();
    assert_eq!(arm.await.unwrap(), Err(IssueError::Overtaken));
    assert_eq!(safety.calls().len(), 1, "only the arm's check");
    assert!(transfer.calls().is_empty(), "no message");
    assert!(link.sent().is_empty(), "{:?}", link.messages());
}
