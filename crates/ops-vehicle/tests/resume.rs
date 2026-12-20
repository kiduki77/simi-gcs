//! G4-12 mission resume, rows S1 to S9 of the design: `Commander::resume_mission` over the fake
//! link, a fake mission transfer and the fleet. The vehicle's telemetry is sent by the test at
//! the points the fakes' hooks mark, on a paused clock, so every step sees exactly the vehicle the
//! row describes. A wait the sequencer times out is the clock running out while the test waits.

mod support;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ops_api::link::BoxFuture;
use ops_api::{
    Downloaded, EarlierCopies, IdentityState, MissionError, MissionTransfer, QueuedBy,
    RejectReason, STALE_AFTER, SendError, Sysid, UnverifiedCause, VehicleResult, VerifyReuse,
};
use ops_vehicle::{
    Command, CommandSource, Commander, IssueError, ItemNo, Layer, ResumeFault, ResumeStage,
    ResumeStopped,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, MISSION_CURRENT_DATA, MavCmd, MavMessage, MissionState,
};
use simi_mavlink::{FencePolygon, Mode};
use support::*;
use tokio::sync::watch;
use tokio::task::JoinHandle;

const HOME_LAT_E7: i32 = 375_000_000;
const PX4_POSCTL: u32 = 3 << 16;
const PX4_MISSION: u32 = (4 << 16) | (4 << 24);
const PX4_RTL: u32 = (4 << 16) | (5 << 24);
/// ArduCopter LOITER.
const LOITER: u32 = 5;
/// The item the resume goes to; the mission stopped at item 1.
const K: u16 = 3;

/// A mission transfer that records each MISSION_SET_CURRENT and answers with the next scripted
/// result, `Ok` once the script runs out.
#[derive(Default)]
struct Transfer {
    calls: Mutex<Vec<(Sysid, u16)>>,
    called: watch::Sender<usize>,
    faults: Mutex<VecDeque<MissionError>>,
}

impl Transfer {
    fn calls(&self) -> Vec<(Sysid, u16)> {
        self.calls.lock().unwrap().clone()
    }

    fn fail(&self, fault: MissionError) {
        self.faults.lock().unwrap().push_back(fault);
    }

    async fn until_called(&self, count: usize) {
        let mut called = self.called.subscribe();
        let _ = called.wait_for(|called| *called >= count).await;
    }
}

impl MissionTransfer for Transfer {
    fn upload_fence(
        &self,
        _: Sysid,
        _: Vec<FencePolygon>,
    ) -> BoxFuture<'_, Result<(), MissionError>> {
        unimplemented!("the current item only")
    }

    fn download_fence(
        &self,
        _: Sysid,
    ) -> BoxFuture<'_, Result<Downloaded<Vec<FencePolygon>>, MissionError>> {
        unimplemented!("the current item only")
    }

    fn clear_fence(&self, _: Sysid) -> BoxFuture<'_, Result<(), MissionError>> {
        unimplemented!("the current item only")
    }

    fn set_mission_current(
        &self,
        sysid: Sysid,
        seq: u16,
    ) -> BoxFuture<'_, Result<(), MissionError>> {
        self.calls.lock().unwrap().push((sysid, seq));
        self.called.send_modify(|called| *called += 1);
        let fault = self.faults.lock().unwrap().pop_front();
        Box::pin(async move { fault.map_or(Ok(()), Err) })
    }
}

type Resumed = Result<Vec<ResumeStage>, ResumeStopped>;

struct Bench {
    rig: Rig,
    link: FakeControl,
    safety: FakeSafety,
    transfer: Arc<Transfer>,
    commander: Commander,
}

impl Bench {
    fn new() -> Self {
        let rig = Rig::new();
        let link = FakeControl::default();
        let safety = FakeSafety::default();
        let commander = commander_safety(&rig, &link, None, &safety);
        Self {
            rig,
            link,
            safety,
            transfer: Arc::new(Transfer::default()),
            commander,
        }
    }

    /// A PX4 vehicle landed and disarmed in `custom_mode`, its mission stopped at item 1.
    async fn landed(&self, custom_mode: u32) {
        self.rig.identity(1, IdentityState::Ok);
        self.rig.send(L1, 1, px4_heartbeat(custom_mode, false));
        self.rig.send(L1, 1, home(HOME_LAT_E7));
        self.rig.send(L1, 1, on_ground());
        self.rig.send(L1, 1, mission_at(1));
        settle().await;
    }

    fn start(&self) -> JoinHandle<Resumed> {
        let commander = self.commander.clone();
        let transfer = Arc::clone(&self.transfer) as Arc<dyn MissionTransfer>;
        tokio::spawn(async move {
            commander
                .resume_mission(transfer, sysid(1), ItemNo(K))
                .await
        })
    }

    fn telemetry(&self, message: MavMessage) {
        self.rig.send(L1, 1, message);
    }

    /// The MISSION_SET_CURRENT went out and MISSION_CURRENT shows [`K`].
    async fn confirm_set_current(&self, task: &mut JoinHandle<Resumed>) {
        reach(task, "MISSION_SET_CURRENT", self.transfer.until_called(1)).await;
        self.telemetry(mission_at(K));
        settle().await;
    }

    /// With the mode change held at the link, the vehicle shows the mission mode before the mode
    /// change is answered.
    async fn enter_mission(&self, task: &mut JoinHandle<Resumed>, held: Hold) {
        reach(task, "the mode change", held.until_reached()).await;
        self.telemetry(px4_heartbeat(PX4_MISSION, false));
        settle().await;
        held.release();
        settle().await;
    }

    /// The `count`th command was queued, and telemetry shows the vehicle armed in the mission.
    async fn armed_after(&self, task: &mut JoinHandle<Resumed>, count: usize) {
        reach(task, "the arm", self.link.until_queued(count)).await;
        self.telemetry(px4_heartbeat(PX4_MISSION, true));
        settle().await;
    }

    fn commands(&self) -> Vec<MavCmd> {
        self.link
            .messages()
            .iter()
            .filter_map(|message| match message {
                MavMessage::COMMAND_LONG(c) => Some(c.command),
                MavMessage::COMMAND_INT(c) => Some(c.command),
                _ => None,
            })
            .collect()
    }
}

/// Waits for `until` while the resume runs. A resume that ends first fails the test with its
/// result instead of leaving it waiting.
async fn reach(task: &mut JoinHandle<Resumed>, what: &str, until: impl Future<Output = ()>) {
    tokio::select! {
        biased;
        () = until => {}
        ended = task => panic!("the resume ended before {what}: {ended:?}"),
    }
}

fn on_ground() -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: HOME_LAT_E7,
        lon: 1_270_000_000,
        relative_alt: 0,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

fn mission_at(seq: u16) -> MavMessage {
    MavMessage::MISSION_CURRENT(MISSION_CURRENT_DATA {
        seq,
        total: 8,
        mission_state: MissionState::MISSION_STATE_PAUSED,
        ..MISSION_CURRENT_DATA::DEFAULT
    })
}

fn stopped(result: Resumed) -> ResumeStopped {
    result.expect_err("the resume stopped")
}

fn taken_over_to(fault: &ResumeFault) -> Option<Option<&'static str>> {
    match fault {
        ResumeFault::TakenOver { mode } => Some(mode.and_then(Mode::name)),
        _ => None,
    }
}

const SET_MODE: MavCmd = MavCmd::MAV_CMD_DO_SET_MODE;
const ARM: MavCmd = MavCmd::MAV_CMD_COMPONENT_ARM_DISARM;
const MISSION_START: MavCmd = MavCmd::MAV_CMD_MISSION_START;

/// S1.
#[tokio::test(start_paused = true)]
async fn resume_steps_in_order() {
    let bench = Bench::new();
    bench.landed(PX4_RTL).await;
    let held = bench.link.hold_queue(sysid(1));
    let mut task = bench.start();
    bench.confirm_set_current(&mut task).await;
    bench.enter_mission(&mut task, held).await;
    reach(&mut task, "the arm", bench.link.until_queued(2)).await;
    settle().await;
    assert_eq!(
        bench.commands(),
        [SET_MODE, ARM],
        "no mission start before telemetry shows the arm"
    );
    bench.telemetry(px4_heartbeat(PX4_MISSION, true));
    let steps = task.await.unwrap().expect("the resume went through");

    assert_eq!(
        steps,
        [
            ResumeStage::SetCurrent,
            ResumeStage::SetMode,
            ResumeStage::Arm,
            ResumeStage::MissionStart
        ]
    );
    assert_eq!(
        bench.transfer.calls(),
        [(sysid(1), K)],
        "one MISSION_SET_CURRENT"
    );
    assert_eq!(bench.commands(), [SET_MODE, ARM, MISSION_START]);
    let messages = bench.link.messages();
    let MavMessage::COMMAND_LONG(mode) = &messages[0] else {
        panic!("{messages:?}")
    };
    assert_eq!((mode.param2, mode.param3), (4.0, 4.0), "PX4 MISSION");
    let MavMessage::COMMAND_LONG(start) = &messages[2] else {
        panic!("{messages:?}")
    };
    assert_eq!(
        start.param1,
        f32::from(K),
        "the mission starts at the resume item"
    );
    for sent in bench.link.sent() {
        assert_eq!(sent.by, QueuedBy::Operator, "{sent:?}");
        assert_eq!(sent.earlier, EarlierCopies::Keep, "{sent:?}");
    }

    let bench = Bench::new();
    bench.landed(PX4_MISSION).await;
    let mut task = bench.start();
    bench.confirm_set_current(&mut task).await;
    bench.armed_after(&mut task, 1).await;
    let steps = task.await.unwrap().expect("the resume went through");
    assert_eq!(
        steps,
        [
            ResumeStage::SetCurrent,
            ResumeStage::Arm,
            ResumeStage::MissionStart
        ],
        "no mode change into the mode the vehicle is in"
    );
    assert_eq!(bench.commands(), [ARM, MISSION_START]);
    assert!(
        !bench
            .commands()
            .contains(&MavCmd::MAV_CMD_DO_SET_MISSION_CURRENT),
        "PX4 refuses command 224; the current item goes as a message"
    );
}

/// S2.
#[tokio::test(start_paused = true)]
async fn resume_confirms_set_current_by_telemetry() {
    let bench = Bench::new();
    bench.landed(PX4_MISSION).await;
    bench.transfer.fail(MissionError::Busy);
    let result = stopped(bench.start().await.unwrap());
    assert_eq!(
        result,
        ResumeStopped {
            step: ResumeStage::SetCurrent,
            sent: Vec::new(),
            fault: ResumeFault::SetCurrent(MissionError::Busy),
        }
    );
    assert!(bench.link.sent().is_empty(), "{:?}", bench.link.sent());

    let bench = Bench::new();
    bench.landed(PX4_MISSION).await;
    let mut task = bench.start();
    reach(
        &mut task,
        "MISSION_SET_CURRENT",
        bench.transfer.until_called(1),
    )
    .await;
    bench.telemetry(mission_at(1));
    let result = stopped(task.await.unwrap());
    assert_eq!(
        result,
        ResumeStopped {
            step: ResumeStage::SetCurrent,
            sent: Vec::new(),
            fault: ResumeFault::SetCurrentUnconfirmed,
        }
    );
    assert!(bench.link.sent().is_empty(), "{:?}", bench.link.sent());

    let bench = Bench::new();
    bench.landed(PX4_RTL).await;
    let mut task = bench.start();
    bench.confirm_set_current(&mut task).await;
    reach(&mut task, "the mode change", bench.link.until_queued(1)).await;
    assert_eq!(
        bench.commands().first(),
        Some(&SET_MODE),
        "the next step went out"
    );
    task.abort();
}

/// S3.
#[tokio::test(start_paused = true)]
async fn resume_stops_at_a_refused_step() {
    let refused = || {
        ResumeFault::Issue(IssueError::Send(SendError::VehicleRejected(
            VehicleResult::Denied,
        )))
    };

    let bench = Bench::new();
    bench.landed(PX4_RTL).await;
    bench
        .link
        .answer(Some(Err(SendError::VehicleRejected(VehicleResult::Denied))));
    let mut task = bench.start();
    bench.confirm_set_current(&mut task).await;
    let result = stopped(task.await.unwrap());
    assert_eq!(
        result,
        ResumeStopped {
            step: ResumeStage::SetMode,
            sent: vec![ResumeStage::SetCurrent],
            fault: refused(),
        }
    );
    assert_eq!(
        bench.commands(),
        [SET_MODE],
        "nothing after it, nothing undone"
    );

    let bench = Bench::new();
    bench.landed(PX4_RTL).await;
    bench.link.answer(Some(Ok(())));
    bench
        .link
        .answer(Some(Err(SendError::VehicleRejected(VehicleResult::Denied))));
    let held = bench.link.hold_queue(sysid(1));
    let mut task = bench.start();
    bench.confirm_set_current(&mut task).await;
    bench.enter_mission(&mut task, held).await;
    let result = stopped(task.await.unwrap());
    assert_eq!(
        result,
        ResumeStopped {
            step: ResumeStage::Arm,
            sent: vec![ResumeStage::SetCurrent, ResumeStage::SetMode],
            fault: refused(),
        }
    );
    assert_eq!(
        bench.commands(),
        [SET_MODE, ARM],
        "nothing after it, nothing undone"
    );
}

/// S4.
#[tokio::test(start_paused = true)]
async fn resume_never_starts_without_a_seen_arm() {
    let bench = Bench::new();
    bench.landed(PX4_MISSION).await;
    let mut task = bench.start();
    bench.confirm_set_current(&mut task).await;
    reach(&mut task, "the arm", bench.link.until_queued(1)).await;
    let result = stopped(task.await.unwrap());

    assert_eq!(
        result,
        ResumeStopped {
            step: ResumeStage::Arm,
            sent: vec![ResumeStage::SetCurrent],
            fault: ResumeFault::ArmUnconfirmed,
        }
    );
    assert_eq!(bench.commands(), [ARM], "no mission start");
}

/// S5.
#[tokio::test(start_paused = true)]
async fn resume_yields_to_an_operator_command() {
    // An operator land while the arm waits for telemetry.
    let bench = Bench::new();
    bench.landed(PX4_MISSION).await;
    let mut task = bench.start();
    bench.confirm_set_current(&mut task).await;
    reach(&mut task, "the arm", bench.link.until_queued(1)).await;
    bench
        .commander
        .issue(sysid(1), Command::Land, CommandSource::Operator)
        .await
        .expect("the operator's land goes out");
    bench.telemetry(px4_heartbeat(PX4_MISSION, true));
    let result = stopped(task.await.unwrap());
    assert_eq!(result.fault, ResumeFault::Issue(IssueError::Overtaken));
    assert_eq!(
        bench.commands(),
        [ARM, MavCmd::MAV_CMD_NAV_LAND],
        "no mission start"
    );

    // A pad order registered while the arm waits.
    let bench = Bench::new();
    bench.landed(PX4_MISSION).await;
    let mut task = bench.start();
    bench.confirm_set_current(&mut task).await;
    reach(&mut task, "the arm", bench.link.until_queued(1)).await;
    bench.commander.register_pad_order(
        &[Layer {
            sysid: sysid(1),
            layer_m: 20.0,
        }],
        5.0,
    );
    bench.telemetry(px4_heartbeat(PX4_MISSION, true));
    let result = stopped(task.await.unwrap());
    assert_eq!(result.fault, ResumeFault::Issue(IssueError::Overtaken));
    assert!(
        !bench.commands().contains(&MISSION_START),
        "{:?}",
        bench.commands()
    );

    // An operator request refused in validation while MISSION_SET_CURRENT waits for telemetry.
    let bench = Bench::new();
    bench.landed(PX4_RTL).await;
    let mut task = bench.start();
    reach(
        &mut task,
        "MISSION_SET_CURRENT",
        bench.transfer.until_called(1),
    )
    .await;
    let refused = bench
        .commander
        .issue(
            sysid(1),
            Command::MissionStart {
                first_item: ItemNo(0),
            },
            CommandSource::Operator,
        )
        .await;
    assert!(
        matches!(refused, Err(IssueError::Rejected(_))),
        "{refused:?}"
    );
    bench.telemetry(mission_at(K));
    let result = stopped(task.await.unwrap());
    assert_eq!(result.fault, ResumeFault::Issue(IssueError::Overtaken));
    assert!(bench.link.sent().is_empty(), "{:?}", bench.link.sent());
}

/// S6.
#[tokio::test(start_paused = true)]
async fn resume_refuses_a_pad_order_vehicle() {
    let bench = Bench::new();
    bench.landed(PX4_MISSION).await;
    bench.commander.register_pad_order(
        &[Layer {
            sysid: sysid(1),
            layer_m: 20.0,
        }],
        5.0,
    );
    settle().await;
    let result = stopped(bench.start().await.unwrap());

    assert!(
        matches!(
            result.fault,
            ResumeFault::Issue(IssueError::Rejected(RejectReason::PadOrderHeld { .. }))
        ),
        "{result:?}"
    );
    assert_eq!(
        (result.step, result.sent),
        (ResumeStage::SetCurrent, Vec::new())
    );
    assert!(bench.transfer.calls().is_empty(), "no MISSION_SET_CURRENT");
    let resumed: Vec<_> = bench
        .link
        .sent()
        .into_iter()
        .filter(|sent| sent.by == QueuedBy::Operator)
        .collect();
    assert!(resumed.is_empty(), "{resumed:?}");
}

/// S7.
#[tokio::test(start_paused = true)]
async fn resume_checks_safety_before_entering_the_mission() {
    let unverified = || {
        ResumeFault::Issue(IssueError::Rejected(RejectReason::SafetyUnverified(
            UnverifiedCause::NeverPushed,
        )))
    };
    for (mode, step, sent) in [
        (PX4_RTL, ResumeStage::SetMode, vec![ResumeStage::SetCurrent]),
        (PX4_MISSION, ResumeStage::Arm, vec![ResumeStage::SetCurrent]),
    ] {
        let bench = Bench::new();
        bench.landed(mode).await;
        bench.safety.answer(Err(UnverifiedCause::NeverPushed));
        let mut task = bench.start();
        bench.confirm_set_current(&mut task).await;
        let result = stopped(task.await.unwrap());
        assert_eq!(
            result,
            ResumeStopped {
                step,
                sent,
                fault: unverified(),
            }
        );
        assert!(bench.link.sent().is_empty(), "{:?}", bench.link.sent());
    }

    let bench = Bench::new();
    bench.landed(PX4_RTL).await;
    let held = bench.link.hold_queue(sysid(1));
    let mut task = bench.start();
    bench.confirm_set_current(&mut task).await;
    bench.enter_mission(&mut task, held).await;
    bench.armed_after(&mut task, 2).await;
    task.await.unwrap().expect("the resume went through");
    let reuse: Vec<_> = bench
        .safety
        .calls()
        .iter()
        .map(|call| (call.sysid, call.reuse))
        .collect();
    assert_eq!(
        reuse,
        [
            (sysid(1), VerifyReuse::Fresh),
            (sysid(1), VerifyReuse::Fresh),
            (sysid(1), VerifyReuse::RecentPass),
        ],
        "set_mode and arm check afresh; the mission start of a vehicle seen armed reuses the pass"
    );
}

/// S8.
#[tokio::test(start_paused = true)]
async fn resume_sequencer_rechecks_the_vehicle() {
    let bench = Bench::new();
    bench.rig.identity(1, IdentityState::Ok);
    bench.telemetry(heartbeat(LOITER, false));
    bench.telemetry(home(HOME_LAT_E7));
    bench.telemetry(mission_at(1));
    settle().await;
    let ardupilot = bench.start().await.unwrap();

    let armed = Bench::new();
    armed.landed(PX4_MISSION).await;
    armed.telemetry(px4_heartbeat(PX4_MISSION, true));
    settle().await;
    let flying = armed.start().await.unwrap();

    let stale = Bench::new();
    stale.landed(PX4_MISSION).await;
    advance(STALE_AFTER).await;
    let unknown = stale.start().await.unwrap();

    for (name, bench, result) in [
        ("ArduPilot", &bench, ardupilot),
        ("armed", &armed, flying),
        ("armed unknown", &stale, unknown),
    ] {
        let result = stopped(result);
        assert_eq!(
            (result.step, result.sent),
            (ResumeStage::SetCurrent, Vec::new()),
            "{name}"
        );
        assert!(bench.transfer.calls().is_empty(), "{name}: no message");
        assert!(bench.link.sent().is_empty(), "{name}: no command");
    }
}

/// S9.
#[tokio::test(start_paused = true)]
async fn resume_yields_to_a_pilot_or_failsafe() {
    // The pilot switches to POSCTL after the mission mode showed, before the arm.
    let bench = Bench::new();
    bench.landed(PX4_RTL).await;
    let held = bench.link.hold_queue(sysid(1));
    let mut task = bench.start();
    bench.confirm_set_current(&mut task).await;
    reach(&mut task, "the mode change", held.until_reached()).await;
    bench.telemetry(px4_heartbeat(PX4_MISSION, false));
    settle().await;
    let release = bench.safety.hold();
    held.release();
    reach(&mut task, "the arm's check", bench.safety.until_calls(2)).await;
    bench.telemetry(px4_heartbeat(PX4_POSCTL, false));
    settle().await;
    release.notify_one();
    let result = stopped(task.await.unwrap());
    assert_eq!(
        (result.step, &result.sent),
        (
            ResumeStage::Arm,
            &vec![ResumeStage::SetCurrent, ResumeStage::SetMode]
        )
    );
    assert_eq!(
        taken_over_to(&result.fault),
        Some(Some("POSCTL")),
        "{result:?}"
    );
    assert_eq!(bench.commands(), [SET_MODE], "no arm, nothing undone");

    // A failsafe RTL after the arm showed, before the mission start.
    let bench = Bench::new();
    bench.landed(PX4_MISSION).await;
    let mut task = bench.start();
    bench.confirm_set_current(&mut task).await;
    reach(&mut task, "the arm", bench.link.until_queued(1)).await;
    let release = bench.safety.hold();
    bench.telemetry(px4_heartbeat(PX4_MISSION, true));
    reach(
        &mut task,
        "the mission start's check",
        bench.safety.until_calls(2),
    )
    .await;
    bench.telemetry(px4_heartbeat(PX4_RTL, true));
    settle().await;
    release.notify_one();
    let result = stopped(task.await.unwrap());
    assert_eq!(
        (result.step, &result.sent),
        (
            ResumeStage::MissionStart,
            &vec![ResumeStage::SetCurrent, ResumeStage::Arm]
        )
    );
    assert_eq!(
        taken_over_to(&result.fault),
        Some(Some("RTL")),
        "{result:?}"
    );
    assert_eq!(bench.commands(), [ARM], "no mission start, nothing undone");

    // The mode goes stale while the arm is checked.
    let bench = Bench::new();
    bench.landed(PX4_MISSION).await;
    let release = bench.safety.hold();
    let mut task = bench.start();
    bench.confirm_set_current(&mut task).await;
    reach(&mut task, "the arm's check", bench.safety.until_calls(1)).await;
    advance(STALE_AFTER).await;
    release.notify_one();
    let result = stopped(task.await.unwrap());
    assert_eq!(
        (result.step, &result.sent),
        (ResumeStage::Arm, &vec![ResumeStage::SetCurrent])
    );
    assert_eq!(taken_over_to(&result.fault), Some(None), "{result:?}");
    assert!(bench.link.sent().is_empty(), "no arm, nothing undone");
}
