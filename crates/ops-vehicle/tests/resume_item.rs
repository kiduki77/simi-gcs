//! #136. An ArduPilot resume of an armed vehicle (continue, set_mode AUTO, a pad order's resume)
//! answers 200 only when the first running MISSION_CURRENT after the link's answer shows the item
//! the vehicle stopped at, or a later one. An earlier item is `mission_restarted`; no running
//! report inside the window is `mission_item_unconfirmed`. Nothing is refused before the send
//! (spec A-26), and the wait holds no turn of the vehicle's lane.
//!
//! Every test runs on paused time. The order of reports and answers is set by the fake link's
//! queue notification and by explicit clock steps, never by how fast the machine runs.

mod support;

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use ops_api::{
    Availability, BoardId, Freshness, IdentityState, PadHold, PadPhase, STALE_AFTER, SendError,
    Verb,
};
use ops_vehicle::command::http::CommandError;
use ops_vehicle::{
    Command, CommandOutcome, CommandSource, Commander, Confirmation, IssueError, Layer,
    MissionItemFault, ModeName,
};
use serde_json::{Value, json};
use simi_http::{Actor, Api, ApiContext, ApiError, Authenticator, BoxFuture, DomainError, Role};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, MISSION_CURRENT_DATA, MavCmd, MavMessage, MissionState,
};
use simi_store::Store;
use support::*;
use tempfile::TempDir;
use tokio::task::JoinHandle;
use tower::ServiceExt;

const HOME_LAT_E7: i32 = 375_000_000;
const AUTO: u32 = 3;
const LOITER: u32 = 5;
const RTL: u32 = 6;
const BRAKE: u32 = 17;
const PX4_LOITER: u32 = (4 << 16) | (3 << 24);
/// The items of every mission here, ArduPilot numbering: home is 0, the last item is `TOTAL`.
const TOTAL: u16 = 8;
/// The link starts its ACK deadline when it sends, a moment after the issuer reads the clock.
const LINK_DEADLINE: Duration = Duration::from_millis(3_010);
/// Longer than the 3 s the issuer waits for a running report after the link's answer.
const PAST_THE_WINDOW: Duration = Duration::from_secs(4);
/// A step after the link's answer, so a report sent next comes after it.
const AFTER_THE_ANSWER: Duration = Duration::from_millis(100);

fn mission(seq: u16, state: MissionState) -> MavMessage {
    MavMessage::MISSION_CURRENT(MISSION_CURRENT_DATA {
        seq,
        total: TOTAL,
        mission_state: state,
        ..MISSION_CURRENT_DATA::DEFAULT
    })
}

/// ArduCopter flying its mission at `seq`.
fn running(seq: u16) -> MavMessage {
    mission(seq, MissionState::MISSION_STATE_ACTIVE)
}

/// ArduCopter out of AUTO: its stopped mission shows as not started, the cursor at `seq`.
fn stopped(seq: u16) -> MavMessage {
    mission(seq, MissionState::MISSION_STATE_NOT_STARTED)
}

fn report(alt_m: f64) -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: HOME_LAT_E7,
        lon: 1_270_000_000,
        relative_alt: (alt_m * 1000.0) as i32,
        hdg: 9_000,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

fn set_mode(name: &str) -> Command {
    Command::SetMode {
        mode: ModeName::new(name).unwrap(),
    }
}

/// Vehicle `id` armed `alt_m` up in `custom_mode`, its identity trusted, heartbeating once a
/// second.
async fn flying(rig: &Rig, id: u8, custom_mode: u32, alt_m: f64) -> Pulse {
    rig.identity(id, IdentityState::Ok);
    let pulse = rig.pulse(L1, id, custom_mode);
    rig.send(L1, id, home(HOME_LAT_E7));
    rig.send(L1, id, report(alt_m));
    settle().await;
    pulse
}

/// ArduCopter 1 paused in BRAKE 20 m up, its stopped mission's cursor at `item`.
async fn paused_at(rig: &Rig, item: u16) -> Pulse {
    let pulse = flying(rig, 1, BRAKE, 20.0).await;
    rig.send(L1, 1, stopped(item));
    settle().await;
    pulse
}

fn issue(
    commander: &Commander,
    id: u8,
    command: Command,
) -> JoinHandle<Result<CommandOutcome, IssueError>> {
    let commander = commander.clone();
    tokio::spawn(async move {
        commander
            .issue(sysid(id), command, CommandSource::Operator)
            .await
    })
}

/// Waits until the link holds `count` commands and its answer to the last one was taken, then
/// steps the clock a little, so every report sent next comes after the answer.
async fn answered(link: &FakeControl, count: usize) {
    link.until_queued(count).await;
    advance(AFTER_THE_ANSWER).await;
}

/// The HTTP status, code and params the command route gives for `error`.
fn api(error: &IssueError) -> (StatusCode, &'static str, Value) {
    let error = CommandError::Issue(error.clone());
    (error.status(), error.code(), Value::Object(error.params()))
}

fn restarted(expected: u16, shown: u16) -> IssueError {
    IssueError::MissionItem(MissionItemFault::Restarted { expected, shown })
}

fn unconfirmed(expected: Option<u16>) -> IssueError {
    IssueError::MissionItem(MissionItemFault::Unconfirmed { expected })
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

fn commands(link: &FakeControl) -> Vec<MavCmd> {
    link.messages()
        .iter()
        .map(|message| match message {
            MavMessage::COMMAND_LONG(c) => c.command,
            other => panic!("not a COMMAND_LONG: {other:?}"),
        })
        .collect()
}

/// R6.
#[tokio::test(start_paused = true)]
async fn continue_at_the_paused_item_passes() {
    let rig = Rig::new();
    let _pulse = paused_at(&rig, 5).await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);

    let resume = issue(&commander, 1, Command::Continue);
    answered(&link, 1).await;
    assert!(
        !resume.is_finished(),
        "the answer waits for a running report of the item"
    );
    rig.send(L1, 1, running(5));
    settle().await;
    let outcome = resume.await.unwrap().expect("resumed at the paused item");
    assert_eq!(outcome.confirmed_by, Confirmation::Ack);
    assert_eq!(set_modes(&link, 1), [AUTO]);
}

/// R7.
#[tokio::test(start_paused = true)]
async fn continue_restarted_is_mission_restarted() {
    let rig = Rig::new();
    let _pulse = paused_at(&rig, 5).await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);

    let resume = issue(&commander, 1, Command::Continue);
    answered(&link, 1).await;
    rig.send(L1, 1, running(1));
    settle().await;
    let error = resume
        .await
        .unwrap()
        .expect_err("an earlier item is no resume");
    assert_eq!(error, restarted(5, 1));
    assert_eq!(
        api(&error),
        (
            StatusCode::GATEWAY_TIMEOUT,
            "mission_restarted",
            json!({"expected_item": 5, "item": 1})
        )
    );
    assert_eq!(set_modes(&link, 1), [AUTO], "the frame went out once");
}

/// R9.
#[tokio::test(start_paused = true)]
async fn reports_before_the_mission_runs_do_not_pass() {
    let rig = Rig::new();
    let _pulse = paused_at(&rig, 5).await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);

    let resume = issue(&commander, 1, Command::Continue);
    answered(&link, 1).await;
    rig.send(L1, 1, stopped(5));
    settle().await;
    assert!(
        !resume.is_finished(),
        "a report of the stopped mission at the item proves nothing"
    );
    advance(AFTER_THE_ANSWER).await;
    rig.send(L1, 1, running(1));
    settle().await;
    assert_eq!(resume.await.unwrap(), Err(restarted(5, 1)));
}

/// R10. A vehicle that never reports the mission running is unconfirmed, even when its mode and
/// a report without `mission_state` (MAVLink 1, or a vehicle that sends 0) show it resumed.
#[tokio::test(start_paused = true)]
async fn no_running_report_is_unconfirmed() {
    for unknown_state in [false, true] {
        let rig = Rig::new();
        let pulse = paused_at(&rig, 5).await;
        let link = FakeControl::default();
        let commander = commander(&rig, &link, None);

        let resume = issue(&commander, 1, Command::Continue);
        answered(&link, 1).await;
        pulse.set(AUTO);
        if unknown_state {
            rig.send(L1, 1, mission(5, MissionState::MISSION_STATE_UNKNOWN));
        } else {
            rig.send(L1, 1, stopped(5));
        }
        run_for(PAST_THE_WINDOW).await;
        let error = resume
            .await
            .unwrap()
            .expect_err("no running report, no 200");
        assert_eq!(error, unconfirmed(Some(5)), "unknown state {unknown_state}");
        assert_eq!(
            api(&error),
            (
                StatusCode::GATEWAY_TIMEOUT,
                "mission_item_unconfirmed",
                json!({"expected_item": 5})
            ),
            "unknown state {unknown_state}"
        );
    }
}

/// R11. A running report from another link epoch, or while the identity is not trusted, may be
/// another board's.
#[tokio::test(start_paused = true)]
async fn untrusted_reports_do_not_confirm() {
    for case in ["new link epoch", "untrusted identity"] {
        let rig = Rig::new();
        let _pulse = paused_at(&rig, 5).await;
        let epoch = rig.vehicle(1).link_epoch;
        let link = FakeControl::default();
        let commander = commander(&rig, &link, None);

        let resume = issue(&commander, 1, Command::Continue);
        answered(&link, 1).await;
        if case == "new link epoch" {
            rig.lost(1);
            settle().await;
            rig.identity(1, IdentityState::Ok);
            settle().await;
            assert_ne!(rig.vehicle(1).link_epoch, epoch, "{case}");
        } else {
            rig.identity(
                1,
                IdentityState::Restricted {
                    kept: BoardId::Uid(1),
                    routable: vec![],
                },
            );
            settle().await;
        }
        rig.send(L1, 1, running(5));
        run_for(PAST_THE_WINDOW).await;
        assert_eq!(resume.await.unwrap(), Err(unconfirmed(Some(5))), "{case}");
    }
}

/// R12. Spec A-26: no item known before the send refuses nothing. The frame goes out, and the
/// answer comes at the link's answer with no wait: the item cannot be judged.
#[tokio::test(start_paused = true)]
async fn continue_without_fresh_mission_goes_out_unconfirmed() {
    for (case, stale) in [("never reported", false), ("stale", true)] {
        for command in [Command::Continue, set_mode("AUTO")] {
            let label = format!("{case}, {command:?}");
            let rig = Rig::new();
            let _pulse = flying(&rig, 1, BRAKE, 20.0).await;
            if stale {
                rig.send(L1, 1, stopped(5));
                settle().await;
                for _ in 0..(STALE_AFTER.as_millis() / 100 + 10) {
                    rig.send(L1, 1, report(20.0));
                    advance(Duration::from_millis(100)).await;
                }
            }
            let vehicle = rig.vehicle(1);
            assert!(
                !matches!(vehicle.mission.as_of(now().mono), Freshness::Fresh { .. }),
                "{label}: no fresh item known"
            );
            for verb in [Verb::Continue, Verb::SetMode] {
                assert_eq!(
                    vehicle.availability.get(verb),
                    &Availability::Allowed,
                    "{label}: the preview allows {verb:?}"
                );
            }
            let link = FakeControl::default();
            let commander = commander(&rig, &link, None);

            let sent = tokio::time::Instant::now();
            let result = commander
                .issue(sysid(1), command.clone(), CommandSource::Operator)
                .await;
            assert_eq!(
                tokio::time::Instant::now(),
                sent,
                "{label}: answered at the link's answer"
            );
            assert_eq!(set_modes(&link, 1), [AUTO], "{label}: the frame went out");
            let error = result.expect_err("an unknown item is no 200");
            assert_eq!(error, unconfirmed(None), "{label}");
            assert_eq!(
                api(&error),
                (
                    StatusCode::GATEWAY_TIMEOUT,
                    "mission_item_unconfirmed",
                    json!({"expected_item": null})
                ),
                "{label}"
            );
        }
    }
}

/// R21. The item expected is the one the vehicle shows when the frame goes out, after the safety
/// check gave the turn back, not the one it showed when the request came.
#[tokio::test(start_paused = true)]
async fn expected_item_is_taken_at_the_send() {
    for (shown, expected) in [(5, Ok(())), (4, Err(restarted(5, 4)))] {
        let rig = Rig::new();
        let _pulse = paused_at(&rig, 4).await;
        let link = FakeControl::default();
        let safety = FakeSafety::default();
        let release = safety.hold();
        let commander = commander_safety(&rig, &link, None, &safety);

        let resume = issue(&commander, 1, Command::Continue);
        safety.until_calls(1).await;
        rig.send(L1, 1, stopped(5));
        settle().await;
        release.notify_one();
        answered(&link, 1).await;
        assert!(!resume.is_finished(), "shown {shown}: waits for the report");
        rig.send(L1, 1, running(shown));
        settle().await;
        assert_eq!(
            resume.await.unwrap().map(drop),
            expected,
            "running at {shown} after the cursor moved to 5"
        );
    }
}

/// R13. A continue whose ACK was lost and whose AUTO telemetry confirmed it (#111) is judged by
/// the item too.
#[tokio::test(start_paused = true)]
async fn telemetry_confirmed_continue_checks_the_item() {
    let rig = Rig::new();
    let pulse = paused_at(&rig, 5).await;
    let link = FakeControl::default();
    link.delay(LINK_DEADLINE);
    link.answer(Some(Err(SendError::NoAck)));
    let commander = commander(&rig, &link, None);

    let resume = issue(&commander, 1, Command::Continue);
    run_for(Duration::from_millis(400)).await;
    pulse.set(AUTO);
    run_for(LINK_DEADLINE).await;
    assert!(
        !resume.is_finished(),
        "confirmed by telemetry, then waiting for the item"
    );
    rig.send(L1, 1, running(1));
    settle().await;
    assert_eq!(resume.await.unwrap(), Err(restarted(5, 1)));
}

/// R14. set_mode AUTO is a resume as continue is; any other mode is not.
#[tokio::test(start_paused = true)]
async fn set_mode_auto_checks_the_item() {
    let rig = Rig::new();
    let _pulse = paused_at(&rig, 5).await;
    let link = FakeControl::default();
    let issuer = commander(&rig, &link, None);
    let auto = issue(&issuer, 1, set_mode("AUTO"));
    answered(&link, 1).await;
    rig.send(L1, 1, running(1));
    settle().await;
    assert_eq!(auto.await.unwrap(), Err(restarted(5, 1)), "AUTO");

    let rig = Rig::new();
    let _pulse = paused_at(&rig, 5).await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let sent = tokio::time::Instant::now();
    let loiter = commander
        .issue(sysid(1), set_mode("LOITER"), CommandSource::Operator)
        .await;
    assert_eq!(
        tokio::time::Instant::now(),
        sent,
        "LOITER waits for no item"
    );
    assert_eq!(
        loiter.map(|outcome| outcome.confirmed_by),
        Ok(Confirmation::Ack)
    );
    assert_eq!(set_modes(&link, 1), [LOITER]);
}

/// R22. A disarmed vehicle has no item to fly on from: it is ready to fly the mission again, and
/// the answer waits for no report.
#[tokio::test(start_paused = true)]
async fn disarmed_resume_checks_no_item() {
    for command in [set_mode("AUTO"), Command::Continue] {
        let label = format!("{command:?}");
        let rig = Rig::new();
        let pulse = flying(&rig, 1, LOITER, 0.0).await;
        pulse.set_armed(false);
        run_for(Duration::from_secs(1)).await;
        rig.send(L1, 1, mission(9, MissionState::MISSION_STATE_COMPLETE));
        settle().await;
        let link = FakeControl::default();
        let commander = commander(&rig, &link, None);

        let resume = issue(&commander, 1, command);
        link.until_queued(1).await;
        let sent = tokio::time::Instant::now();
        rig.send(L1, 1, running(1));
        settle().await;
        let outcome = resume.await.unwrap();
        assert_eq!(tokio::time::Instant::now(), sent, "{label}: no wait");
        assert_eq!(
            outcome.map(|outcome| outcome.confirmed_by),
            Ok(Confirmation::Ack),
            "{label}"
        );
        assert_eq!(set_modes(&link, 1), [AUTO], "{label}");
    }
}

/// R15. Spec A-26. The wait for the item holds no turn: an operator RTL meanwhile goes out at once.
/// The continue then ends on what came before the RTL, here nothing running.
#[tokio::test(start_paused = true)]
async fn waiting_for_the_item_holds_no_turn() {
    let rig = Rig::new();
    let pulse = paused_at(&rig, 5).await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);

    let resume = issue(&commander, 1, Command::Continue);
    answered(&link, 1).await;
    assert!(!resume.is_finished(), "the continue waits for the item");
    let sent = tokio::time::Instant::now();
    let rtl = commander
        .issue(sysid(1), Command::Rtl, CommandSource::Operator)
        .await;
    assert_eq!(
        tokio::time::Instant::now(),
        sent,
        "the RTL went out with no wait"
    );
    assert_eq!(
        rtl.map(|outcome| outcome.confirmed_by),
        Ok(Confirmation::Ack)
    );
    assert!(
        !resume.is_finished(),
        "the RTL did not wait for the continue to end"
    );
    assert_eq!(
        commands(&link),
        [
            MavCmd::MAV_CMD_DO_SET_MODE,
            MavCmd::MAV_CMD_NAV_RETURN_TO_LAUNCH
        ]
    );
    pulse.set(RTL);
    rig.send(L1, 1, stopped(5));
    run_for(PAST_THE_WINDOW).await;
    assert_eq!(resume.await.unwrap(), Err(unconfirmed(Some(5))));
}

/// R17. The audit row of a restarted continue names the vehicle and the code.
#[tokio::test(start_paused = true)]
async fn restarted_continue_is_audited_with_sysid() {
    let rig = Rig::new();
    let _pulse = paused_at(&rig, 5).await;
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);
    let dir = TempDir::new().unwrap();
    let store = Store::open(&dir.path().join("gcs.db")).unwrap();
    store.migrate(&[simi_http::MIGRATIONS]).await.unwrap();
    let (router, _) = Api::new(ApiContext::new(store.clone(), Arc::new(Operator)))
        .nest("/api/ops/v1", ops_vehicle::command::http::routes(commander))
        .into_parts();

    let request = Request::post("/api/ops/v1/vehicles/1/commands")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"verb":"continue"}"#))
        .unwrap();
    let response = tokio::spawn(router.oneshot(request));
    // The audit row opens on the store's writer thread while the paused clock runs on, so the
    // vehicle keeps reporting its stopped mission until the continue goes out.
    while link.sent().is_empty() {
        rig.send(L1, 1, stopped(5));
        advance(Duration::from_millis(100)).await;
    }
    answered(&link, 1).await;
    rig.send(L1, 1, running(1));
    settle().await;
    let response = response.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["code"], "mission_restarted", "{body}");
    assert_eq!(
        body["params"],
        json!({"expected_item": 5, "item": 1}),
        "{body}"
    );

    let row = closed_row(&store).await;
    assert_eq!(row["sysid"].as_str(), Some("1"), "{row}");
    assert_eq!(row["outcome"]["code"], "mission_restarted", "{row}");
    assert_eq!(
        row["outcome"]["params"],
        json!({"expected_item": 5, "item": 1}),
        "{row}"
    );
}

/// R18. A PX4 continue with no item known neither waits nor judges an item.
#[tokio::test(start_paused = true)]
async fn px4_continue_is_unchanged() {
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    let _pulse = rig.pulse_px4(L1, 1, PX4_LOITER);
    rig.send(L1, 1, home(HOME_LAT_E7));
    rig.send(L1, 1, report(20.0));
    settle().await;
    assert!(rig.vehicle(1).mission.value().is_none());
    let link = FakeControl::default();
    let commander = commander(&rig, &link, None);

    let sent = tokio::time::Instant::now();
    let result = commander
        .issue(sysid(1), Command::Continue, CommandSource::Operator)
        .await;
    assert_eq!(tokio::time::Instant::now(), sent, "no wait");
    assert_eq!(
        result.map(|outcome| outcome.confirmed_by),
        Ok(Confirmation::Ack)
    );
    assert_eq!(commands(&link), [MavCmd::MAV_CMD_DO_SET_MODE]);
}

// ---------------------------------------------------------------------------------------------
// The pad order (spec FLT-11, A-22).

/// How a pad order's resume ends without a 200.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoPass {
    /// R7: the first running report shows item 1.
    Restarted,
    /// R10: no running report inside the window.
    Unseen,
    /// R12: no fresh item when the frame goes out.
    Unknown,
}

const NO_PASS: [NoPass; 3] = [NoPass::Restarted, NoPass::Unseen, NoPass::Unknown];

/// Three on one pad, flying in GUIDED: 1 in the layer at 60 m, 2 at 40 m, 3 at 20 m.
async fn three_on_one_pad(rig: &Rig, commander: &Commander, alts_m: [f64; 3]) -> Vec<Pulse> {
    let mut pulses = Vec::new();
    for (id, alt_m) in (1..=3).zip(alts_m) {
        pulses.push(flying(rig, id, GUIDED, alt_m).await);
    }
    let layers = [(1, 60.0), (2, 40.0), (3, 20.0)].map(|(id, layer_m)| Layer {
        sysid: sysid(id),
        layer_m,
    });
    commander.register_pad_order(&layers, 15.0);
    settle().await;
    pulses
}

/// Every vehicle reports its altitude, and `missions` its MISSION_CURRENT, every 100 ms for `span`.
async fn churn(rig: &Rig, alts_m: [f64; 3], missions: &[(u8, MavMessage)], span: Duration) {
    let step = Duration::from_millis(100);
    let mut left = span;
    while !left.is_zero() {
        for (id, alt_m) in (1..=3).zip(alts_m) {
            rig.send(L1, id, report(alt_m));
        }
        for (id, message) in missions {
            rig.send(L1, *id, message.clone());
        }
        advance(step).await;
        left = left.saturating_sub(step);
    }
}

fn pad_wait(rig: &Rig, id: u8) -> Option<ops_api::PadOrderWait> {
    rig.vehicle(id).pending.pad_order
}

/// The pad order's resume to `id`, which went out as the link's second command, ends as `case`
/// says. `before` is the item it showed at the send.
async fn resume_ends(
    rig: &Rig,
    link: &FakeControl,
    id: u8,
    case: NoPass,
    alts_m: [f64; 3],
    before: u16,
) {
    answered(link, 2).await;
    match case {
        NoPass::Restarted => {
            rig.send(L1, id, running(1));
            settle().await;
        }
        NoPass::Unseen => {
            churn(rig, alts_m, &[(id, stopped(before))], PAST_THE_WINDOW).await;
        }
        NoPass::Unknown => settle().await,
    }
}

/// R16. A departing vehicle whose resume did not pass stays in the order as departed: the order
/// sends no second continue, and holds it at its mission end while the layer below is in the way.
#[tokio::test(start_paused = true)]
async fn pad_order_keeps_a_departed_member_after_a_restart() {
    for case in NO_PASS {
        let rig = Rig::new();
        let link = FakeControl::default();
        let commander = commander(&rig, &link, None);
        let pulses = three_on_one_pad(&rig, &commander, [5.0, 5.0, 5.0]).await;

        let held = [45.0, 38.0, 5.0];
        churn(&rig, held, &[], Duration::from_millis(200)).await;
        assert_eq!(set_modes(&link, 2), [BRAKE], "{case:?}: 2 held under 1");
        pulses[1].set(BRAKE);
        if case != NoPass::Unknown {
            rig.send(L1, 2, stopped(5));
        }
        let clear = [56.0, 38.0, 5.0];
        for (id, alt_m) in (1..=3).zip(clear) {
            rig.send(L1, id, report(alt_m));
        }
        settle().await;
        resume_ends(&rig, &link, 2, case, clear, 5).await;
        assert_eq!(set_modes(&link, 2), [BRAKE, AUTO], "{case:?}: one continue");

        churn(&rig, clear, &[(2, running(2))], Duration::from_secs(10)).await;
        assert_eq!(
            set_modes(&link, 2),
            [BRAKE, AUTO],
            "{case:?}: no second continue"
        );
        let wait = pad_wait(&rig, 2).unwrap_or_else(|| panic!("{case:?}: 2 is still in the order"));
        assert_eq!(wait.phase, PadPhase::Landing, "{case:?}: 2 departed");
        assert_eq!(wait.hold, None, "{case:?}");

        rig.send(L1, 2, running(TOTAL));
        settle().await;
        assert_eq!(
            set_modes(&link, 2),
            [BRAKE, AUTO, BRAKE],
            "{case:?}: held at its mission end"
        );
        let wait = pad_wait(&rig, 2).expect("held");
        assert_eq!(
            wait.waiting_for.map(|blocker| blocker.sysid),
            Some(sysid(3)),
            "{case:?}: the layer below is in the way"
        );
    }
}

/// R23. A landing vehicle whose resume did not pass is let go as after a 200: the order sends it
/// nothing again, and it still holds the layer above at its mission end.
#[tokio::test(start_paused = true)]
async fn pad_order_releases_a_landing_member_after_a_restart() {
    for case in NO_PASS {
        let rig = Rig::new();
        let link = FakeControl::default();
        let safety = FakeSafety::default();
        let commander = commander_safety(&rig, &link, None, &safety);
        let alts = [70.0, 60.0, 50.0];
        let pulses = three_on_one_pad(&rig, &commander, alts).await;
        for id in 1..=3 {
            rig.send(L1, id, running(3));
        }
        settle().await;
        assert!(
            link.sent().is_empty(),
            "{case:?}: all three left with no command"
        );
        for id in 1..=3 {
            assert_eq!(
                pad_wait(&rig, id).map(|wait| wait.phase),
                Some(PadPhase::Landing),
                "{case:?}: {id} departed"
            );
        }

        rig.send(L1, 2, running(TOTAL));
        settle().await;
        assert_eq!(set_modes(&link, 2), [BRAKE], "{case:?}: 2 held over 3");
        assert_eq!(
            pad_wait(&rig, 2).and_then(|wait| wait.hold),
            Some(PadHold::Held)
        );
        pulses[1].set(BRAKE);
        rig.send(L1, 2, stopped(TOTAL));
        settle().await;

        let release = (case == NoPass::Unknown).then(|| safety.hold());
        rig.send(L1, 3, running(TOTAL));
        settle().await;
        if let Some(release) = release {
            safety.until_calls(1).await;
            churn(&rig, alts, &[(3, running(TOTAL))], PAST_THE_WINDOW).await;
            assert!(
                matches!(
                    rig.vehicle(2).mission.as_of(now().mono),
                    Freshness::Stale { .. }
                ),
                "{case:?}: the item 2 showed is stale when the frame goes out"
            );
            release.notify_one();
        }
        resume_ends(&rig, &link, 2, case, alts, TOTAL).await;
        assert_eq!(set_modes(&link, 2), [BRAKE, AUTO], "{case:?}: one continue");

        churn(
            &rig,
            alts,
            &[(2, running(2)), (3, running(TOTAL))],
            Duration::from_secs(10),
        )
        .await;
        assert_eq!(
            set_modes(&link, 2),
            [BRAKE, AUTO],
            "{case:?}: nothing sent again"
        );
        assert_eq!(pad_wait(&rig, 2), None, "{case:?}: 2 let go");

        rig.send(L1, 1, running(TOTAL));
        settle().await;
        assert_eq!(set_modes(&link, 1), [BRAKE], "{case:?}: 1 held at its end");
        assert_eq!(
            pad_wait(&rig, 1)
                .and_then(|wait| wait.waiting_for)
                .map(|b| b.sysid),
            Some(sysid(2)),
            "{case:?}: the let-go vehicle still holds the layer above"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// The HTTP route and its audit row.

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

/// The params of the first audit row that closed, however long closing takes.
async fn closed_row(store: &Store) -> Value {
    loop {
        let rows = store
            .read(|conn| {
                let mut statement = conn.prepare(
                    "SELECT params_json FROM audit_events WHERE result != 'result_unknown'
                     ORDER BY id",
                )?;
                let rows = statement
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok::<_, simi_store::StoreError>(rows)
            })
            .await
            .unwrap();
        if let Some(row) = rows.first() {
            return serde_json::from_str(row).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
