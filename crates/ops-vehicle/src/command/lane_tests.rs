//! The lane on its own (design 104, section 3.3).

use std::sync::Arc;

use ops_api::link::{BoxFuture, CommandAnswer};
use ops_api::{
    EarlierCopies, LinkAdminError, LinkControl, LinkId, LinkSpec, LinkStatus, ParamError,
    ParamName, ParamReading, QueuedBy, Sysid, TargetComponent,
};
use simi_mavlink::{MavCommand, ParamType};

use super::{Arrival, Holds, Lanes};
use crate::command::issue::IssueError;
use crate::command::samples::every_command;
use crate::command::types::{AltM, Command, Lat, Lon};

/// A link manager whose copy stop returns at once. The lane never queues.
struct StopOnly;

impl LinkControl for StopOnly {
    fn add_link(&self, _: LinkSpec) -> BoxFuture<'_, Result<LinkId, LinkAdminError>> {
        unreachable!("the lane only stops copies")
    }

    fn remove_link(&self, _: LinkId) -> BoxFuture<'_, Result<(), LinkAdminError>> {
        unreachable!("the lane only stops copies")
    }

    fn link_statuses(&self) -> Vec<LinkStatus> {
        Vec::new()
    }

    fn queue_command(
        &self,
        _: Sysid,
        _: TargetComponent,
        _: MavCommand,
        _: QueuedBy,
        _: EarlierCopies,
    ) -> BoxFuture<'_, CommandAnswer> {
        unreachable!("the lane only stops copies")
    }

    fn stop_resends(&self, _: Sysid, _: Option<MavCommand>) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }

    fn read_param(
        &self,
        _: Sysid,
        _: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        unreachable!("the lane only stops copies")
    }

    fn write_param(
        &self,
        _: Sysid,
        _: ParamName,
        _: f64,
        _: ParamType,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        unreachable!("the lane only stops copies")
    }

    fn fetch_params(&self, _: Sysid) -> BoxFuture<'_, Result<Vec<ParamReading>, ParamError>> {
        unreachable!("the lane only stops copies")
    }
}

fn sysid() -> Sysid {
    Sysid::new(1).unwrap()
}

fn goto() -> Command {
    Command::Goto {
        lat: Lat::new(37.51).unwrap(),
        lon: Lon::new(127.01).unwrap(),
        alt_m: AltM::new(30.0).unwrap(),
        permit: None,
    }
}

/// Spec A-26 with A-19. An emergency request is dropped only when a later operator request was
/// already queued to the link. A later request that took a ticket and never reached the link (a
/// fence or validation refused it) leaves the emergency request to go out.
#[tokio::test]
async fn an_emergency_ticket_is_dropped_only_by_a_later_admitted_one() {
    let lanes = Lanes::default();
    let link = StopOnly;
    let rtl = Command::Rtl;
    let goto = goto();

    for later_admitted in [true, false] {
        let lane = lanes.get(sysid());
        let mut turn = Arc::clone(&lane).enter(false).await.unwrap();
        let emergency = turn
            .arrive(
                sysid(),
                Arrival::Flight {
                    command: &rtl,
                    keep: None,
                },
                Holds::One,
                &link,
            )
            .await
            .unwrap()
            .expect("a flight request takes a ticket");
        drop(turn);

        let mut turn = lane.enter(true).await.unwrap();
        let later = turn
            .arrive(
                sysid(),
                Arrival::Flight {
                    command: &goto,
                    keep: None,
                },
                Holds::Two,
                &link,
            )
            .await
            .unwrap()
            .expect("a flight request takes a ticket");
        if later_admitted {
            assert_eq!(turn.admit(&later), Ok(()), "the later goto is the newest");
        }
        drop(turn);

        let mut turn = lane.enter(false).await.unwrap();
        let admitted = turn.admit(&emergency);
        if later_admitted {
            assert_eq!(
                admitted,
                Err(IssueError::Overtaken),
                "the goto went to the link first, so the return would follow it"
            );
        } else {
            assert_eq!(
                admitted,
                Ok(()),
                "the goto never reached the link, so the return still goes out"
            );
        }
        drop(turn);
    }
}

/// Spec A-26. No emergency verb waits between arrival and admission: none is fenced and none is
/// an arm, so none can be overtaken while it waits and none holds an RTL behind a clamp.
#[test]
fn every_emergency_verb_runs_in_one_hold() {
    let emergency: Vec<Command> = every_command()
        .into_iter()
        .filter(Command::emergency)
        .collect();
    assert_eq!(
        emergency.iter().map(Command::verb).collect::<Vec<_>>(),
        [
            ops_api::Verb::Land,
            ops_api::Verb::Rtl,
            ops_api::Verb::SetMode,
            ops_api::Verb::ChangeSpeed,
            ops_api::Verb::Pause,
            ops_api::Verb::Continue,
        ],
        "the A-26 set"
    );
    for command in &emergency {
        for yields in [false, true] {
            assert_eq!(
                Holds::of(command, yields),
                Holds::One,
                "{command:?} with a log-yield hook {yields}"
            );
        }
        assert!(command.fenced_target().is_none(), "{command:?} is fenced");
    }
    assert_eq!(
        Holds::of(&goto(), false),
        Holds::Two,
        "a goto waits for its clamp"
    );
    assert_eq!(
        Holds::of(&Command::Arm, true),
        Holds::Two,
        "an arm waits for the yield"
    );
    assert_eq!(
        Holds::of(&Command::Arm, false),
        Holds::One,
        "no hook, no wait"
    );
}

/// Spec C-9, A-26. Every command that sets an altitude reads the limit between two holds, so the
/// settings read never holds the turn. No emergency verb sets one.
#[test]
fn every_altitude_verb_reads_the_limit_between_two_holds() {
    for command in every_command() {
        let sets_altitude = command.altitude().is_some();
        assert!(
            !(sets_altitude && command.emergency()),
            "{command:?} would read the limit"
        );
        if sets_altitude {
            assert_eq!(Holds::of(&command, false), Holds::Two, "{command:?}");
        }
    }
    assert_eq!(
        every_command()
            .iter()
            .filter(|command| command.altitude().is_some())
            .map(Command::verb)
            .collect::<Vec<_>>(),
        [
            ops_api::Verb::Takeoff,
            ops_api::Verb::Goto,
            ops_api::Verb::ChangeAltitude,
        ],
        "the C-9 set"
    );
}
