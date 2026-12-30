//! Issues #119 and #130 (spec A-15, A-19, A-26). Telemetry confirms a command from the autopilot
//! HEARTBEATs each link carried, not from the merged snapshot. Every link heard at the send must
//! agree, a slow link's old report never confirms or blocks alone, and during an identity
//! conflict rtl and land are confirmed only when both boards, each on a link only it was heard
//! on, show the requested mode twice in a row.
//!
//! Time is tokio's paused clock. Each scene scripts what each link carries at fixed offsets from
//! the send, so every interleaving is exact.

mod support;

use std::collections::VecDeque;
use std::time::Duration;

use ops_api::{BoardId, IdentityState, LinkId, PadHold, SendError};
use ops_vehicle::{
    AckGap, Command, CommandOutcome, CommandSource, Commander, Confirmation, DecodedTelemetry,
    IssueError, Layer,
};
use simi_mavlink::mavlink::dialects::ardupilotmega::{
    GLOBAL_POSITION_INT_DATA, MavCmd, MavMessage,
};
use simi_mavlink::{Firmware, Mode, mode_table};
use support::*;
use tokio::task::JoinHandle;
use tokio::time::Instant;

const LOITER: u32 = 5;
const RTL: u32 = 6;
const LAND: u32 = 9;
const BRAKE: u32 = 17;
const PX4_LOITER: u32 = (4 << 16) | (3 << 24);
const PX4_RTL: u32 = (4 << 16) | (5 << 24);
const PX4_LAND: u32 = (4 << 16) | (6 << 24);

const A: BoardId = BoardId::Uid(1);
const B: BoardId = BoardId::Uid(2);
const C: BoardId = BoardId::Uid(3);

/// The link starts its ACK deadline when it sends, a moment after the issuer reads the clock.
const LINK_DEADLINE: Duration = Duration::from_millis(3_010);
const AMBIGUOUS_AFTER: Duration = Duration::from_millis(50);

type Ended = Result<Confirmation, IssueError>;

const SEEN_AFTER_AMBIGUOUS: Ended = Ok(Confirmation::Telemetry {
    ack: AckGap::Ambiguous,
});
const SEEN_AFTER_NO_ACK: Ended = Ok(Confirmation::Telemetry { ack: AckGap::NoAck });
const AMBIGUOUS: Ended = Err(IssueError::Send(SendError::AckAmbiguous));
const NO_ACK: Ended = Err(IssueError::Send(SendError::NoAck));

fn elsewhere(ack: AckGap, mode: &str) -> Ended {
    let mode = mode_table(Firmware::ArduPilot).by_name(mode).unwrap();
    Err(IssueError::OtherMode {
        ack,
        mode: Mode::Known(mode),
    })
}

fn set_mode(name: &str) -> Command {
    Command::SetMode {
        mode: ops_vehicle::ModeName::new(name).unwrap(),
    }
}

/// An armed ArduCopter autopilot HEARTBEAT in `custom_mode`.
fn ac(custom_mode: u32) -> MavMessage {
    heartbeat(custom_mode, true)
}

/// An armed PX4 autopilot HEARTBEAT in `custom_mode`.
fn px4(custom_mode: u32) -> MavMessage {
    px4_heartbeat(custom_mode, true)
}

fn conflict(links: &[LinkId]) -> IdentityState {
    IdentityState::Conflict {
        links: links.to_vec(),
    }
}

fn kept_on(routable: &[LinkId]) -> IdentityState {
    IdentityState::Restricted {
        kept: A,
        routable: routable.to_vec(),
    }
}

/// One thing that happens in a scene.
#[derive(Debug, Clone)]
enum Act {
    /// The link delivers an autopilot HEARTBEAT it received just now.
    Beat(LinkId, MavMessage),
    /// The link delivers now a HEARTBEAT it received at `received_ms` from the send.
    Late(LinkId, MavMessage, i64),
    /// The link manager's view of vehicle 1 changes to this identity and these sole boards.
    View(IdentityState, Vec<(LinkId, BoardId)>),
    /// The companion computer reports a mode.
    Companion(&'static str),
}

/// Vehicle 1, an ArduCopter in LOITER heard on L1 with home known, until 4.5 s before the send.
/// Then the link manager's view becomes `identity` and `sole`, and `script` plays at its offsets
/// from the send, in milliseconds. The command goes out at 0 and the link answers `answer`
/// `answer_after` the send.
#[derive(Debug, Clone)]
struct Scene {
    command: Command,
    identity: IdentityState,
    sole: Vec<(LinkId, BoardId)>,
    script: Vec<(i64, Act)>,
    answer: SendError,
    answer_after: Duration,
}

impl Scene {
    /// A set_mode GUIDED whose ACK is lost, with vehicle 1's identity open.
    fn guided_ack_lost() -> Self {
        Self {
            command: set_mode("GUIDED"),
            identity: IdentityState::Ok,
            sole: Vec::new(),
            script: Vec::new(),
            answer: SendError::NoAck,
            answer_after: LINK_DEADLINE,
        }
    }

    /// Spec A-15, issue #130. Vehicle 1 in a conflict: board a is heard alone on L1 and board b
    /// alone on L2, both ArduCopters in LOITER 0.5 s before the send. The rtl answer is
    /// ambiguous at 50 ms. Both boards show RTL at 0.5 s and 1.5 s.
    fn both_boards_return() -> Self {
        Self {
            command: Command::Rtl,
            identity: conflict(&[L1, L2]),
            sole: vec![(L1, A), (L2, B)],
            script: Vec::new(),
            answer: SendError::AckAmbiguous,
            answer_after: AMBIGUOUS_AFTER,
        }
        .line(L1, ac(LOITER), &ac(RTL), &[500, 1_500])
        .line(L2, ac(LOITER), &ac(RTL), &[500, 1_500])
    }

    /// `link` shows `before` 0.5 s before the send and `after` at each of `at`.
    fn line(self, link: LinkId, before: MavMessage, after: &MavMessage, at: &[i64]) -> Self {
        let mut scene = self.at(-500, Act::Beat(link, before));
        for ms in at {
            scene = scene.at(*ms, Act::Beat(link, after.clone()));
        }
        scene
    }

    fn at(mut self, ms: i64, act: Act) -> Self {
        self.script.push((ms, act));
        self
    }

    /// Every act `link` was scripted to carry is dropped.
    fn without(mut self, link: LinkId) -> Self {
        self.script.retain(|(_, act)| match act {
            Act::Beat(on, _) | Act::Late(on, _, _) => *on != link,
            Act::View(..) | Act::Companion(_) => true,
        });
        self
    }

    /// The acts `link` was scripted to carry after the send are dropped: it goes silent.
    fn silent_after_the_send(mut self, link: LinkId) -> Self {
        self.script.retain(|(ms, act)| match act {
            Act::Beat(on, _) | Act::Late(on, _, _) => *on != link || *ms < 0,
            Act::View(..) | Act::Companion(_) => true,
        });
        self
    }

    async fn ends(self) -> Ended {
        let rig = Rig::new();
        self.start(&rig).await.end().await
    }

    /// Plays the scene up to the send and sends the command.
    async fn start(self, rig: &Rig) -> Running<'_> {
        let send_at = Instant::now() + Duration::from_millis(5_000);
        rig.identity(1, IdentityState::Ok);
        rig.send(L1, 1, ac(LOITER));
        rig.send(L1, 1, home(375_000_000));
        rig.send(L1, 1, position(375_000_000));
        settle().await;
        let mut script: Vec<(i64, Act)> = self.script;
        script.sort_by_key(|(ms, _)| *ms);
        script.insert(0, (-4_500, Act::View(self.identity, self.sole)));
        let mut running = Running {
            rig,
            send_at,
            script: script.into(),
            task: None,
        };
        running.to(-1).await;
        running.to_send().await;
        let link = FakeControl::default();
        link.delay(self.answer_after);
        link.answer(Some(Err(self.answer)));
        let commander = commander(rig, &link, None);
        let command = self.command;
        running.task = Some(tokio::spawn(async move {
            commander
                .issue(sysid(1), command, CommandSource::Operator)
                .await
        }));
        link.until_queued(1).await;
        running
    }
}

/// A scene whose command went out.
struct Running<'a> {
    rig: &'a Rig,
    send_at: Instant,
    script: VecDeque<(i64, Act)>,
    task: Option<JoinHandle<Result<CommandOutcome, IssueError>>>,
}

impl Running<'_> {
    fn instant(&self, ms: i64) -> Instant {
        let offset = Duration::from_millis(ms.unsigned_abs());
        if ms >= 0 {
            self.send_at + offset
        } else {
            self.send_at - offset
        }
    }

    async fn until(&self, at: Instant) {
        let now = Instant::now();
        if at > now {
            advance(at - now).await;
        } else {
            settle().await;
        }
    }

    async fn to_send(&self) {
        self.until(self.send_at).await;
    }

    /// Moves the clock to `ms` from the send, playing every act due by then at its own time.
    async fn to(&mut self, ms: i64) {
        while let Some((due, _)) = self.script.front() {
            if *due > ms {
                break;
            }
            let (due, act) = self.script.pop_front().expect("an act is due");
            self.until(self.instant(due)).await;
            self.play(act, due);
            settle().await;
        }
        self.until(self.instant(ms)).await;
    }

    fn play(&self, act: Act, due: i64) {
        let rig = self.rig;
        match act {
            Act::Beat(link, message) => rig.send(link, 1, message),
            Act::Late(link, message, received_ms) => {
                let mut received = now();
                received.mono = self.instant(received_ms).into_std();
                received.wall -= Duration::from_millis(due.abs_diff(received_ms));
                rig.send_late(link, 1, message, received);
            }
            Act::View(identity, sole) => rig.attributed(1, identity, &sole),
            Act::Companion(mode) => rig
                .fleet
                .companion(
                    sysid(1),
                    now(),
                    vec![DecodedTelemetry::CompanionMode(mode.to_owned())],
                )
                .unwrap(),
        }
    }

    fn finished(&self) -> bool {
        self.task.as_ref().is_some_and(JoinHandle::is_finished)
    }

    /// Plays the rest of the scene past the window and answers how the command ended.
    async fn end(mut self) -> Ended {
        self.to(6_000).await;
        let task = self.task.take().expect("the command went out");
        task.await.unwrap().map(|outcome| outcome.confirmed_by)
    }
}

/// #119. L1 already showed GUIDED. The slower L2 delivers an old LOITER just before the send, so
/// the merged snapshot says LOITER. GUIDED shown after the send proves nothing: L1 was there.
#[tokio::test(start_paused = true)]
async fn a19_a_lagging_link_never_makes_a_held_state_look_changed() {
    let mut scene = Scene::guided_ack_lost()
        .at(-1_000, Act::Beat(L1, ac(GUIDED)))
        .at(-100, Act::Beat(L2, ac(LOITER)));
    for ms in [400, 1_400, 2_400, 3_400] {
        scene = scene
            .at(ms, Act::Beat(L1, ac(GUIDED)))
            .at(ms + 100, Act::Beat(L2, ac(GUIDED)));
    }
    assert_eq!(scene.ends().await, NO_ACK);
}

/// The command never reached the vehicle. L2 delivers late a GUIDED report the vehicle made
/// before the send; L1 then shows LOITER. One link's report never confirms alone.
#[tokio::test(start_paused = true)]
async fn a19_one_links_late_report_never_confirms_alone() {
    let mut scene = Scene {
        command: set_mode("GUIDED"),
        answer: SendError::AckAmbiguous,
        answer_after: AMBIGUOUS_AFTER,
        ..Scene::guided_ack_lost()
    }
    .at(-500, Act::Beat(L1, ac(LOITER)))
    .at(-500, Act::Beat(L2, ac(LOITER)))
    .at(300, Act::Beat(L2, ac(GUIDED)));
    for ms in [500, 1_500, 2_500, 3_500] {
        scene = scene.at(ms, Act::Beat(L1, ac(LOITER)));
    }
    for ms in [1_300, 2_300, 3_300] {
        scene = scene.at(ms, Act::Beat(L2, ac(LOITER)));
    }
    assert_eq!(scene.ends().await, AMBIGUOUS);
}

/// The command took. L1 shows GUIDED at 0.9 s and L2 only at 1.6 s. The answer waits for the
/// slowest link heard at the send: an ambiguous answer ends at 1.6 s, a lost ACK at the link's
/// deadline.
#[tokio::test(start_paused = true)]
async fn a19_every_link_heard_at_the_send_must_show_it() {
    let shown = |scene: Scene| {
        scene
            .at(-500, Act::Beat(L1, ac(LOITER)))
            .at(-500, Act::Beat(L2, ac(LOITER)))
            .at(900, Act::Beat(L1, ac(GUIDED)))
            .at(1_600, Act::Beat(L2, ac(GUIDED)))
            .at(1_900, Act::Beat(L1, ac(GUIDED)))
            .at(2_600, Act::Beat(L2, ac(GUIDED)))
            .at(2_900, Act::Beat(L1, ac(GUIDED)))
    };

    let rig = Rig::new();
    let ambiguous = shown(Scene {
        answer: SendError::AckAmbiguous,
        answer_after: AMBIGUOUS_AFTER,
        ..Scene::guided_ack_lost()
    });
    let mut running = ambiguous.start(&rig).await;
    running.to(900).await;
    assert!(!running.finished(), "only L1 showed GUIDED at 0.9 s");
    running.to(1_550).await;
    assert!(!running.finished(), "L2 has not reported at 1.55 s");
    running.to(1_600).await;
    assert!(running.finished(), "both links showed GUIDED at 1.6 s");
    assert_eq!(running.end().await, SEEN_AFTER_AMBIGUOUS);

    let rig = Rig::new();
    let mut running = shown(Scene::guided_ack_lost()).start(&rig).await;
    running.to(3_000).await;
    assert!(!running.finished(), "the link has not given up at 3 s");
    running.to(3_010).await;
    assert!(running.finished(), "decided when the link gives up");
    assert_eq!(running.end().await, SEEN_AFTER_NO_ACK);
}

/// L2 was heard at the send and is silent after it. L1 shows GUIDED. The silent link is left
/// out only when the window ends.
#[tokio::test(start_paused = true)]
async fn a19_a_link_silent_after_the_send_is_left_out_when_the_window_ends() {
    let scene = Scene::guided_ack_lost()
        .line(L1, ac(LOITER), &ac(GUIDED), &[900, 1_900, 2_900, 3_900])
        .at(-500, Act::Beat(L2, ac(LOITER)));
    let rig = Rig::new();
    let mut running = scene.start(&rig).await;
    running.to(4_450).await;
    assert!(!running.finished(), "L2 may still report at 4.45 s");
    running.to(4_550).await;
    assert!(running.finished(), "decided when the window ends");
    assert_eq!(running.end().await, SEEN_AFTER_NO_ACK);
}

/// L1 shows GUIDED, then a failsafe RTL. The slower L2 shows GUIDED until the window ends. The
/// links disagree, so the link's answer stands. Both in RTL is reported as RTL.
#[tokio::test(start_paused = true)]
async fn a19_links_that_disagree_when_the_window_ends_confirm_nothing() {
    let failsafe = || {
        Scene::guided_ack_lost()
            .line(L1, ac(LOITER), &ac(RTL), &[1_400, 2_400, 3_400, 4_400])
            .at(400, Act::Beat(L1, ac(GUIDED)))
    };
    let disagree = failsafe().line(L2, ac(LOITER), &ac(GUIDED), &[2_000, 3_000, 4_000]);
    assert_eq!(disagree.ends().await, NO_ACK);

    let both_rtl = failsafe().line(L2, ac(LOITER), &ac(RTL), &[2_000, 3_000, 4_000]);
    assert_eq!(both_rtl.ends().await, elsewhere(AckGap::NoAck, "RTL"));
}

/// Spec A-15. One board kept on L1. L2 is not counted: its GUIDED before the send does not stop
/// the witness, and L1's change confirms.
#[tokio::test(start_paused = true)]
async fn a15_an_uncounted_link_never_anchors_or_confirms() {
    let scene = Scene {
        identity: kept_on(&[L1]),
        ..Scene::guided_ack_lost()
    }
    .line(L1, ac(LOITER), &ac(GUIDED), &[400, 1_400, 2_400, 3_400])
    .line(L2, ac(GUIDED), &ac(GUIDED), &[600, 1_600, 2_600, 3_600]);
    assert_eq!(scene.ends().await, SEEN_AFTER_NO_ACK);
}

/// Spec A-15. One board kept on L1, which is silent after the send. GUIDED on the uncounted L2
/// is no link that reported.
#[tokio::test(start_paused = true)]
async fn a15_an_uncounted_link_never_counts_when_the_window_ends() {
    let scene = Scene {
        identity: kept_on(&[L1]),
        ..Scene::guided_ack_lost()
    }
    .at(-500, Act::Beat(L1, ac(LOITER)))
    .line(L2, ac(LOITER), &ac(GUIDED), &[400, 1_400, 2_400, 3_400]);
    assert_eq!(scene.ends().await, NO_ACK);
}

/// Decision Q2. The companion reports GUIDED while the autopilot's own HEARTBEAT stays LOITER.
/// The witness reads only the autopilot.
#[tokio::test(start_paused = true)]
async fn a19_a_companion_report_never_confirms() {
    let mut scene =
        Scene::guided_ack_lost().line(L1, ac(LOITER), &ac(LOITER), &[500, 1_500, 2_500, 3_500]);
    for ms in [400, 1_400, 2_400, 3_400] {
        scene = scene.at(ms, Act::Companion("GUIDED"));
    }
    assert_eq!(scene.ends().await, NO_ACK);
}

/// A frame L1 received before the LOITER it already delivered never replaces it, and a frame
/// received before the send never counts inside the window.
#[tokio::test(start_paused = true)]
async fn a19_a_late_frame_never_replaces_a_newer_one_on_its_link() {
    let older_guided = Scene::guided_ack_lost()
        .line(L1, ac(LOITER), &ac(GUIDED), &[400, 1_400, 2_400, 3_400])
        .at(-300, Act::Late(L1, ac(GUIDED), -700));
    assert_eq!(
        older_guided.ends().await,
        SEEN_AFTER_NO_ACK,
        "LOITER stays the state before the send"
    );

    let before_the_send = Scene::guided_ack_lost()
        .at(-500, Act::Beat(L1, ac(LOITER)))
        .at(400, Act::Late(L1, ac(GUIDED), -100));
    assert_eq!(
        before_the_send.ends().await,
        NO_ACK,
        "received before the send"
    );
}

const HOME_LAT_E7: i32 = 375_000_000;

fn report(alt_m: f64) -> MavMessage {
    MavMessage::GLOBAL_POSITION_INT(GLOBAL_POSITION_INT_DATA {
        lat: HOME_LAT_E7,
        lon: 1_270_000_000,
        relative_alt: (alt_m * 1000.0) as i32,
        hdg: 9_000,
        ..GLOBAL_POSITION_INT_DATA::DEFAULT
    })
}

/// The set_mode custom modes sent to vehicle 2.
fn set_modes_to_2(link: &FakeControl) -> Vec<u32> {
    link.sent()
        .iter()
        .filter(|sent| sent.sysid == sysid(2))
        .filter_map(|sent| match sent.message() {
            MavMessage::COMMAND_LONG(c) if c.command == MavCmd::MAV_CMD_DO_SET_MODE => {
                Some(c.param2 as u32)
            }
            _ => None,
        })
        .collect()
}

/// Moves the clock `span` in 50 ms steps, vehicle 1 at 25 m and vehicle 2 at 18 m reporting
/// every step, so the pad order judges again at each.
async fn fly(rig: &Rig, span: Duration) {
    let step = Duration::from_millis(50);
    let mut left = span;
    while !left.is_zero() {
        advance(step.min(left)).await;
        left = left.saturating_sub(step);
        rig.send(L1, 1, report(25.0));
        rig.send(L1, 2, report(18.0));
        settle().await;
    }
}

/// Vehicle 1 flies the higher layer at 40 m and vehicle 2 the lower at 20 m. Vehicle 2 is heard
/// on L1 and L2. It reaches its layer while vehicle 1 is at 25 m, so the order pauses it, and
/// the link never gets the ACK. At 1 s L1 shows BRAKE, and L2 too when `l2_brakes`. Answers the
/// set_modes sent to vehicle 2 and its pad hold after 5 s.
async fn pad_pause_lost(l2_brakes: bool) -> (Vec<u32>, Option<PadHold>) {
    let rig = Rig::new();
    let link = FakeControl::default();
    let commander: Commander = commander(&rig, &link, None);
    link.delay(LINK_DEADLINE);
    link.answer(Some(Err(SendError::NoAck)));
    rig.identity(1, IdentityState::Ok);
    rig.identity(2, IdentityState::Ok);
    let _high = rig.pulse(L1, 1, GUIDED);
    let low = rig.pulse(L1, 2, GUIDED);
    for id in [1, 2] {
        rig.send(L1, id, home(HOME_LAT_E7));
        rig.send(L1, id, report(5.0));
    }
    rig.send(L2, 2, ac(GUIDED));
    settle().await;
    commander.register_pad_order(
        &[
            Layer {
                sysid: sysid(1),
                layer_m: 40.0,
            },
            Layer {
                sysid: sysid(2),
                layer_m: 20.0,
            },
        ],
        15.0,
    );
    settle().await;
    advance(Duration::from_millis(100)).await;
    rig.send(L1, 1, report(25.0));
    rig.send(L1, 2, report(18.0));
    settle().await;
    assert_eq!(set_modes_to_2(&link), [BRAKE], "the order paused vehicle 2");
    link.delay(Duration::ZERO);
    fly(&rig, Duration::from_millis(1_000)).await;
    low.set(BRAKE);
    rig.send(L1, 2, ac(BRAKE));
    if l2_brakes {
        rig.send(L2, 2, ac(BRAKE));
    }
    fly(&rig, Duration::from_millis(4_000)).await;
    let hold = rig.vehicle(2).pending.pad_order.and_then(|wait| wait.hold);
    (set_modes_to_2(&link), hold)
}

/// Spec A-22. A pad pause decided when the link gives up needs every link heard at the send to
/// show BRAKE by then. L2 has not reported yet, so the step fails and the next judgment pauses
/// again.
#[tokio::test(start_paused = true)]
async fn a22_a_pad_pause_needs_every_link_at_the_answer() {
    assert_eq!(
        pad_pause_lost(true).await,
        (vec![BRAKE], Some(PadHold::Held)),
        "both links showed BRAKE: confirmed"
    );
    assert_eq!(
        pad_pause_lost(false).await,
        (vec![BRAKE, BRAKE], Some(PadHold::Held)),
        "L2 silent at the answer: paused again"
    );
}

/// Spec A-15, A-26. Both boards return, each on the link only it was heard on. The same holds
/// for land, and for a PX4 board b.
#[tokio::test(start_paused = true)]
async fn a15_every_board_returning_confirms_rtl_in_a_conflict() {
    let land = |scene: Scene| Scene {
        command: Command::Land,
        ..scene
    };
    let px4_b = |scene: Scene, mode: u32| {
        scene
            .without(L2)
            .line(L2, px4(PX4_LOITER), &px4(mode), &[500, 1_500])
    };
    let base = Scene::both_boards_return();
    let land_both = land(base.clone())
        .without(L1)
        .without(L2)
        .line(L1, ac(LOITER), &ac(LAND), &[500, 1_500])
        .line(L2, ac(LOITER), &ac(LAND), &[500, 1_500]);
    let land_px4 = px4_b(land_both.clone(), PX4_LAND);
    let rtl_px4 = px4_b(base.clone(), PX4_RTL);
    for (label, scene) in [
        ("rtl", base),
        ("land", land_both),
        ("rtl, b on PX4", rtl_px4),
        ("land, b on PX4", land_px4),
    ] {
        assert_eq!(scene.ends().await, SEEN_AFTER_AMBIGUOUS, "{label}");
    }
}

#[tokio::test(start_paused = true)]
async fn a15_a_board_that_did_not_return_keeps_the_ambiguous_answer() {
    assert_eq!(
        Scene::both_boards_return().ends().await,
        SEEN_AFTER_AMBIGUOUS
    );
    let b_holds = Scene::both_boards_return().without(L2).line(
        L2,
        ac(LOITER),
        &ac(LOITER),
        &[500, 1_500, 2_500, 3_500],
    );
    assert_eq!(b_holds.ends().await, AMBIGUOUS);
}

/// A conflict needs the requested mode twice in a row on each link: the boards' HEARTBEATs may
/// interleave on a link one board's answer was lost on.
#[tokio::test(start_paused = true)]
async fn a15_one_report_per_board_is_not_enough() {
    assert_eq!(
        Scene::both_boards_return().ends().await,
        SEEN_AFTER_AMBIGUOUS
    );
    let once = Scene::both_boards_return()
        .without(L2)
        .line(L2, ac(LOITER), &ac(RTL), &[500]);
    assert_eq!(once.ends().await, AMBIGUOUS, "RTL once on L2");

    let mut alternating = Scene::both_boards_return().without(L2);
    alternating = alternating.at(-500, Act::Beat(L2, ac(LOITER)));
    for (ms, mode) in [
        (500, RTL),
        (1_000, LOITER),
        (1_500, RTL),
        (2_000, LOITER),
        (2_500, RTL),
        (3_000, LOITER),
        (3_500, RTL),
        (4_000, LOITER),
    ] {
        alternating = alternating.at(ms, Act::Beat(L2, ac(mode)));
    }
    assert_eq!(
        alternating.ends().await,
        AMBIGUOUS,
        "RTL and LOITER alternate"
    );
}

#[tokio::test(start_paused = true)]
async fn a15_a_link_both_boards_were_heard_on_confirms_nothing() {
    assert_eq!(
        Scene::both_boards_return().ends().await,
        SEEN_AFTER_AMBIGUOUS
    );
    let mixed = Scene {
        sole: vec![(L2, B)],
        ..Scene::both_boards_return()
    };
    assert_eq!(mixed.ends().await, AMBIGUOUS);
}

/// A link heard at the send that is bound to neither board: one bound to a third board, or one
/// that never named a board (no AUTOPILOT_VERSION, a discovered link).
#[tokio::test(start_paused = true)]
async fn a15_an_unattributed_link_confirms_nothing() {
    assert_eq!(
        Scene::both_boards_return().ends().await,
        SEEN_AFTER_AMBIGUOUS
    );
    let unbound = Scene {
        identity: conflict(&[L1, L2, L3]),
        ..Scene::both_boards_return()
    }
    .line(L3, ac(LOITER), &ac(RTL), &[500, 1_500]);
    assert_eq!(unbound.clone().ends().await, AMBIGUOUS, "L3 names no board");

    let third_board = Scene {
        sole: vec![(L1, A), (L2, B), (L3, C)],
        ..unbound
    };
    assert_eq!(
        third_board.ends().await,
        AMBIGUOUS,
        "L3 names a third board"
    );
}

#[tokio::test(start_paused = true)]
async fn a15_both_boards_must_be_heard_at_the_send() {
    assert_eq!(
        Scene::both_boards_return().ends().await,
        SEEN_AFTER_AMBIGUOUS
    );
    let mut b_stale = Scene::both_boards_return().without(L2);
    b_stale = b_stale.at(-3_500, Act::Beat(L2, ac(LOITER)));
    for ms in [500, 1_500] {
        b_stale = b_stale.at(ms, Act::Beat(L2, ac(RTL)));
    }
    assert_eq!(b_stale.ends().await, AMBIGUOUS);
}

/// Whose reports a link carries changed during the wait: L2 heard board a too, or the conflict
/// ended with board a kept.
#[tokio::test(start_paused = true)]
async fn a15_a_change_of_attribution_during_the_wait_confirms_nothing() {
    assert_eq!(
        Scene::both_boards_return().ends().await,
        SEEN_AFTER_AMBIGUOUS
    );
    let l2_mixed =
        Scene::both_boards_return().at(300, Act::View(conflict(&[L1, L2]), vec![(L1, A)]));
    assert_eq!(l2_mixed.ends().await, AMBIGUOUS, "L2 became a mixed link");

    let kept = Scene::both_boards_return().at(300, Act::View(kept_on(&[L1]), Vec::new()));
    assert_eq!(kept.ends().await, AMBIGUOUS, "the conflict ended");
}

#[tokio::test(start_paused = true)]
async fn a15_a_board_already_returning_confirms_nothing() {
    assert_eq!(
        Scene::both_boards_return().ends().await,
        SEEN_AFTER_AMBIGUOUS
    );
    let b_returning =
        Scene::both_boards_return()
            .without(L2)
            .line(L2, ac(RTL), &ac(RTL), &[500, 1_500]);
    assert_eq!(b_returning.ends().await, AMBIGUOUS);
}

/// Spec A-15 (regression guard). In a conflict no link's HEARTBEAT or position reaches the
/// merged snapshot, whatever the links carry.
#[tokio::test(start_paused = true)]
async fn a15_conflict_heartbeats_never_reach_the_snapshot() {
    let rig = Rig::new();
    rig.identity(1, IdentityState::Ok);
    rig.send(L1, 1, ac(LOITER));
    rig.send(L1, 1, position(375_000_000));
    settle().await;
    let before = rig.vehicle(1);
    rig.attributed(1, conflict(&[L1, L2]), &[(L1, A), (L2, B)]);
    settle().await;
    for _ in 0..3 {
        advance(Duration::from_millis(500)).await;
        for link in [L1, L2] {
            rig.send(link, 1, heartbeat(RTL, false));
            rig.send(link, 1, position(376_000_000));
        }
        settle().await;
    }
    let after = rig.vehicle(1);
    assert_eq!(after.mode.value(), before.mode.value(), "mode");
    assert_eq!(after.armed.value(), before.armed.value(), "armed");
    assert_eq!(lat_e7(&after), Some(375_000_000), "position");
}

/// Decision Q1 and design review A1, B2. In a conflict a link heard at the send that is silent
/// after it is never left out. A link first heard in the window, bound to board b, changes the
/// attribution and confirms nothing.
#[tokio::test(start_paused = true)]
async fn a15_a_board_silent_after_the_send_keeps_the_ambiguous_answer() {
    assert_eq!(
        Scene::both_boards_return().ends().await,
        SEEN_AFTER_AMBIGUOUS
    );
    let a_silent = Scene::both_boards_return().silent_after_the_send(L1);
    assert_eq!(a_silent.clone().ends().await, AMBIGUOUS, "board a silent");

    let b_on_a_new_link = a_silent
        .at(
            300,
            Act::View(conflict(&[L1, L2, L3]), vec![(L1, A), (L2, B), (L3, B)]),
        )
        .at(500, Act::Beat(L3, ac(RTL)))
        .at(1_500, Act::Beat(L3, ac(RTL)));
    assert_eq!(
        b_on_a_new_link.ends().await,
        AMBIGUOUS,
        "board b on a link first heard in the window"
    );
}

/// Spec A-19 (regression guard). The only link starts hearing a second board during the wait,
/// and that board's GUIDED follows at once. The identity of the send no longer holds.
#[tokio::test(start_paused = true)]
async fn a15_a_conflict_on_the_only_link_during_the_wait_confirms_nothing() {
    let scene = Scene::guided_ack_lost()
        .at(-500, Act::Beat(L1, ac(LOITER)))
        .at(800, Act::View(conflict(&[L1]), Vec::new()))
        .at(800, Act::Beat(L1, ac(GUIDED)))
        .at(1_800, Act::Beat(L1, ac(GUIDED)))
        .at(2_800, Act::Beat(L1, ac(GUIDED)));
    assert_eq!(scene.ends().await, NO_ACK);
}
