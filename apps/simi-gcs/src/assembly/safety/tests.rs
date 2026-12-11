use std::sync::Arc;
use std::time::Duration;

use ops_api::{LinkAdminError, LinkId, LinkSpec, LinkStatus, SendError, TargetComponent};
use ops_mission::safety::{Holder, TURN_WAIT};
use simi_mavlink::{IntType, MavCommand, ParamType, ParamValue};

use super::*;

/// A link manager that answers every parameter read at once.
struct Answering;

impl LinkControl for Answering {
    fn add_link(&self, _: LinkSpec) -> BoxFuture<'_, Result<LinkId, LinkAdminError>> {
        unreachable!("reads only")
    }

    fn remove_link(&self, _: LinkId) -> BoxFuture<'_, Result<(), LinkAdminError>> {
        unreachable!("reads only")
    }

    fn link_statuses(&self) -> Vec<LinkStatus> {
        Vec::new()
    }

    fn send_command(
        &self,
        _: Sysid,
        _: TargetComponent,
        _: MavCommand,
    ) -> BoxFuture<'_, Result<(), SendError>> {
        unreachable!("reads only")
    }

    fn queue_command(
        &self,
        _: Sysid,
        _: TargetComponent,
        _: MavCommand,
        _: ops_api::QueuedBy,
        _: ops_api::EarlierCopies,
    ) -> BoxFuture<'_, ops_api::link::CommandAnswer> {
        unreachable!("reads only")
    }

    fn stop_resends(&self, _: Sysid, _: Option<MavCommand>) -> BoxFuture<'_, ()> {
        unreachable!("reads only")
    }

    fn read_param(
        &self,
        _: Sysid,
        name: ParamName,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        Box::pin(async move {
            Ok(ParamReading {
                name,
                value: ParamValue::Int(1),
                ty: ParamType::Int(IntType::I8),
                index: 0,
                count: 1,
            })
        })
    }

    fn write_param(
        &self,
        _: Sysid,
        _: ParamName,
        _: f64,
        _: ParamType,
    ) -> BoxFuture<'_, Result<ParamReading, ParamError>> {
        unreachable!("reads only")
    }

    fn fetch_params(&self, _: Sysid) -> BoxFuture<'_, Result<Vec<ParamReading>, ParamError>> {
        unreachable!("reads only")
    }
}

fn name(text: &str) -> ParamName {
    ParamName::new(text).unwrap()
}

/// V32. The start check reads while it holds the vehicle's turn, so its reads must not queue
/// behind that turn; readiness reads must.
#[tokio::test(start_paused = true)]
async fn safety_reader_reads_while_holding_turn() {
    let s1 = Sysid::new(1).unwrap();
    let turns = VehicleTurns::new();
    let links = safety_links(Arc::new(Answering), turns.clone());

    let turn = turns.take(s1, Holder::Verify, TURN_WAIT).await.unwrap();
    let read = tokio::time::timeout(
        Duration::from_secs(3),
        links.safety.read_param(s1, name("RTL_ALT")),
    )
    .await;
    assert!(
        matches!(read, Ok(Ok(_))),
        "a safety read answered while its caller holds the turn: {read:?}"
    );

    let queued = tokio::time::timeout(
        Duration::from_secs(5),
        links.readiness.read_param(s1, name("FS_GCS_ENABLE")),
    )
    .await;
    assert!(
        queued.is_err(),
        "a readiness read waits while a safety job holds the turn: {queued:?}"
    );

    drop(turn);
    let after = tokio::time::timeout(
        Duration::from_secs(3),
        links.readiness.read_param(s1, name("FS_GCS_ENABLE")),
    )
    .await;
    assert!(
        matches!(after, Ok(Ok(_))),
        "the readiness read goes once the turn is free: {after:?}"
    );
}
