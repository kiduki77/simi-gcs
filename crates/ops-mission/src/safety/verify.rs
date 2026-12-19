//! The last verified push of each vehicle, and the check every GCS mission entry runs against it
//! (spec C-8): the recorded names read again, by name, and compared within what each records, and
//! the onboard fence and rally points downloaded and compared with the record (G4-37). The
//! downloads share one mission transfer slot and run beside the reads, inside the same deadline.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ops_api::{LinkEpoch, MissionError, OnboardItem, ParamName, Sysid, UnverifiedCause};
use simi_mavlink::ParamValue;
use simi_store::rusqlite::OptionalExtension;
use simi_store::{Store, StoreError};
use tokio::time::{Instant, timeout_at};

use super::{
    AppliedBuild, Compared, FirmwareName, Holder, ReadCause, SafetyApplied, SafetyField,
    SafetyReader, VehicleTurns, push, read_names, version_text,
};

/// The whole check, turn and reads included.
pub const VERIFY_DEADLINE: Duration = Duration::from_secs(13);
/// How long a pad order's resume may reuse a pass.
pub const PASS_REUSE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reuse {
    Fresh,
    /// Only a pad order's resume of an armed vehicle.
    RecentPass,
}

/// Recent passes of `RecentPass` checks, by sysid, with the epoch they passed in. A push forgets
/// the vehicle's pass whenever it clears or replaces the record, so a kept pass is always of the
/// current record.
/// Cheap to clone; clones share it.
#[derive(Clone, Default)]
pub struct PassCache {
    passes: Arc<Mutex<HashMap<Sysid, Pass>>>,
}

#[derive(Debug, Clone, Copy)]
struct Pass {
    epoch: LinkEpoch,
    at: Instant,
}

impl PassCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn forget(&self, sysid: Sysid) {
        self.lock().remove(&sysid);
    }

    fn recent(&self, sysid: Sysid, epoch: LinkEpoch) -> bool {
        self.lock()
            .get(&sysid)
            .is_some_and(|pass| pass.epoch == epoch && pass.at.elapsed() < PASS_REUSE)
    }

    fn keep(&self, sysid: Sysid, pass: Pass) {
        self.lock().insert(sysid, pass);
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<Sysid, Pass>> {
        self.passes.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub async fn verify_safety(
    reader: &dyn SafetyReader,
    turns: &VehicleTurns,
    store: &Store,
    cache: &PassCache,
    sysid: Sysid,
    reuse: Reuse,
) -> Result<(), UnverifiedCause> {
    let deadline = Instant::now() + VERIFY_DEADLINE;
    if reuse == Reuse::RecentPass
        && let Some(identity) = reader.identity(sysid)
        && cache.recent(sysid, identity.epoch)
    {
        return Ok(());
    }
    let _turn = turns
        .take(
            sysid,
            Holder::Verify,
            deadline.saturating_duration_since(Instant::now()),
        )
        .await
        .map_err(|_| UnverifiedCause::Busy)?;
    let applied = timeout_at(deadline, load(store, sysid))
        .await
        .map_err(|_| UnverifiedCause::Timeout)??
        .ok_or(UnverifiedCause::NeverPushed)?;
    let identity = reader
        .identity(sysid)
        .ok_or(UnverifiedCause::Unreadable { name: None })?;
    if FirmwareName::of(identity.firmware) != applied.firmware {
        return Err(UnverifiedCause::BoardChanged);
    }
    let version = identity
        .version
        .ok_or(UnverifiedCause::Unreadable { name: None })?;
    if version_text(version) != applied.firmware_version {
        return Err(UnverifiedCause::BoardChanged);
    }
    // The same release built from another commit, or as another build type (V6d).
    let build = identity
        .build
        .ok_or(UnverifiedCause::Unreadable { name: None })?;
    if AppliedBuild::from(build) != applied.firmware_build {
        return Err(UnverifiedCause::BoardChanged);
    }
    let expected = expected(&applied).ok_or(UnverifiedCause::NeverPushed)?;
    let names: Vec<ParamName> = expected.iter().map(|(name, ..)| name.clone()).collect();
    let downloads = async {
        let fence = reader.download_fence(sysid).await?;
        Ok::<_, MissionError>((fence, reader.download_rally(sysid).await))
    };
    let (read, onboard) = timeout_at(deadline, async {
        tokio::join!(read_names(reader, sysid, &names, Some(deadline)), downloads)
    })
    .await
    .map_err(|_| UnverifiedCause::Timeout)?;
    let read = read.map_err(|failure| match failure.cause {
        ReadCause::Deadline => UnverifiedCause::Timeout,
        ReadCause::NoResponse | ReadCause::Link(_) => UnverifiedCause::Unreadable {
            name: Some(failure.name),
        },
    })?;
    for (name, wanted, compared) in &expected {
        let matches = read
            .0
            .get(name)
            .is_some_and(|got| compared.matches(*wanted, *got));
        if !matches {
            return Err(UnverifiedCause::Differs { name: name.clone() });
        }
    }
    let unreadable = |item| UnverifiedCause::OnboardUnreadable { item };
    let differs = |item| UnverifiedCause::OnboardDiffers { item };
    let (fence, rally) = onboard.map_err(|_| unreadable(OnboardItem::Fence))?;
    if fence.hash.as_str() != applied.fence_sha256 {
        return Err(differs(OnboardItem::Fence));
    }
    let rally = rally.map_err(|_| unreadable(OnboardItem::Rally))?;
    if !push::same_rally(&rally, &applied.rally.value) {
        return Err(differs(OnboardItem::Rally));
    }
    let reserve = applied
        .params
        .iter()
        .any(|param| param.fields.contains(&SafetyField::Battery));
    if reserve && !reader.battery_remaining_reported(sysid) {
        return Err(UnverifiedCause::BatteryMonitorUnsuitable);
    }
    if reuse == Reuse::RecentPass {
        cache.keep(
            sysid,
            Pass {
                epoch: identity.epoch,
                at: Instant::now(),
            },
        );
    }
    Ok(())
}

/// Every recorded name with the value and part compared. `None` when the record does not parse,
/// which only a record no push wrote can do.
fn expected(applied: &SafetyApplied) -> Option<Vec<(ParamName, ParamValue, Compared)>> {
    let params = applied.params.iter().map(|param| {
        Some((
            ParamName::new(&param.name)?,
            param.value.parse()?,
            param.compared,
        ))
    });
    let premises = applied.premises.iter().map(|premise| {
        Some((
            ParamName::new(&premise.name)?,
            premise.value.parse()?,
            Compared::Whole,
        ))
    });
    params.chain(premises).collect()
}

/// The vehicle's verification record. One that does not parse reads as none: no push wrote it.
async fn load(store: &Store, sysid: Sysid) -> Result<Option<SafetyApplied>, UnverifiedCause> {
    let id = i64::from(sysid.get());
    let json = store
        .read(move |conn| {
            conn.query_row(
                "SELECT applied_json FROM mission_safety_verified WHERE sysid = ?1",
                [id],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(StoreError::from)
        })
        .await
        .map_err(|_| UnverifiedCause::Unreadable { name: None })?;
    Ok(json.and_then(|json| serde_json::from_str(&json).ok()))
}
