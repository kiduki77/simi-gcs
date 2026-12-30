//! One actor per vehicle. Each input runs one reduce: decode, merge by source rule, derive the
//! status, publish the snapshot on the fleet `watch`, then broadcast what changed. The actor does
//! no I/O and never waits on anyone but its inputs and its own deadline.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Instant, SystemTime};

use ops_api::{
    Altitude, Armed, ArmedBasis, Availabilities, Availability, Battery, BoardId, Breach,
    ClearReason, FenceName, FleetSnapshot, Fresh, Freshness, GimbalPointing, GpsFix, Heading, Home,
    IdentityState, LandHereWait, LinkEpoch, LinkState, MavlinkFrame, MissionCurrent,
    MissionProgress, PadOrderWait, Pending, Position, PositionBasis, SensorHealth, Source,
    SourceSwitch, Stamp, SwitchReason, Sysid, TargetIntel, TelemetrySource, VehicleOrigin,
    VehicleSnapshot, VehicleStatus, Velocity,
};
use simi_mavlink::{Mode, Profile};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::sleep_until;

use crate::command::availability::availability;
use crate::decode::{DecodedTelemetry, SourceTag, Tagged, companion_mode, decode};
use crate::fence::Fences;
use crate::fence::breach::{BreachEvent, BreachWatch};
use crate::fleet::{LinkView, LinkViews, SimRun, SimRuns};
use crate::fresh::{COMPANION_SILENCE, OFFLINE_AFTER, STALE_AFTER, companion_silent, crossing};
use crate::mission_progress::{HeldMission, HeldMissions, progress};
use crate::status::derive_status;

/// Something that happened to a vehicle, for the event recorder and alerts.
#[derive(Debug, Clone, PartialEq)]
pub struct VehicleEvent {
    pub sysid: Sysid,
    pub at: Stamp,
    pub kind: VehicleEventKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum VehicleEventKind {
    ArmedChanged(Armed),
    ModeChanged(Mode),
    SourceSwitched {
        to: Source,
        reason: SwitchReason,
    },
    StatusChanged {
        from: VehicleStatus,
        to: VehicleStatus,
    },
    GeofenceBreached(Breach),
    GeofenceCleared {
        fence: FenceName,
        reason: ClearReason,
    },
    /// This server's map pointing request changed (spec OPS-10).
    GimbalPointing(GimbalPointing),
}

/// What a subscriber gets. A subscriber that falls behind loses the oldest events and learns how
/// many it lost, so a gap is never silent.
#[derive(Debug, Clone, PartialEq)]
pub enum Delivery {
    Event(VehicleEvent),
    Missed(u64),
}

pub struct VehicleEvents(pub(crate) broadcast::Receiver<VehicleEvent>);

impl VehicleEvents {
    /// `None` once the fleet is gone.
    pub async fn recv(&mut self) -> Option<Delivery> {
        match self.0.recv().await {
            Ok(event) => Some(Delivery::Event(event)),
            Err(broadcast::error::RecvError::Lagged(missed)) => Some(Delivery::Missed(missed)),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }
}

#[derive(Debug)]
pub(crate) enum Input {
    Frame(Box<MavlinkFrame>),
    Companion(Tagged),
    /// The vehicle accepted an arm or disarm at `at` with its own ACK.
    ArmAck {
        armed: Armed,
        at: Stamp,
    },
    Pointing(GimbalPointing),
    TargetIntel(Option<TargetIntel>),
    /// A land_here wait started (`Some`) or ended.
    LandHere(Option<LandHereWait>),
    /// The vehicle's place in a pad order changed, or it left the order (`None`).
    PadOrder(Option<PadOrderWait>),
}

/// Spec OPS-03 reduce step 2, as one table: the groups the companion computer reports lead from
/// the companion while it is heard. The rest always come from MAVLink.
fn companion_reports(telemetry: &DecodedTelemetry) -> bool {
    match telemetry {
        DecodedTelemetry::Profile(_)
        | DecodedTelemetry::Home(_)
        | DecodedTelemetry::Sensors(_)
        | DecodedTelemetry::Mission(_)
        | DecodedTelemetry::MissionItemReached { .. } => false,
        DecodedTelemetry::Armed(_)
        | DecodedTelemetry::Mode(_)
        | DecodedTelemetry::CompanionMode(_)
        | DecodedTelemetry::Position(_)
        | DecodedTelemetry::Altitude(_)
        | DecodedTelemetry::Heading(_)
        | DecodedTelemetry::Velocity(_)
        | DecodedTelemetry::Battery(_)
        | DecodedTelemetry::Gps(_) => true,
    }
}

pub(crate) fn now() -> Stamp {
    Stamp {
        wall: SystemTime::now(),
        mono: tokio::time::Instant::now().into_std(),
    }
}

/// The merged state of one vehicle. Pure; the task around it owns time and channels.
struct Vehicle {
    sysid: Sysid,
    link: LinkView,
    link_epoch: LinkEpoch,
    profile: Profile,
    source: TelemetrySource,
    companion_heard: Option<Stamp>,
    last_heard: Option<Stamp>,
    armed: Fresh<(Armed, ArmedBasis)>,
    mode: Fresh<Mode>,
    position: Fresh<Position>,
    altitude: Fresh<Altitude>,
    heading: Fresh<Heading>,
    velocity: Fresh<Velocity>,
    battery: Fresh<Battery>,
    gps: Fresh<GpsFix>,
    sensors: Fresh<SensorHealth>,
    home: Option<Home>,
    mission: Fresh<MissionCurrent>,
    /// What the upload records say this vehicle holds.
    held: HeldMission,
    /// The book changed since the last MISSION_CURRENT, whose seq then belongs to the old
    /// mission.
    held_changed: bool,
    /// The wire seq of the last MISSION_ITEM_REACHED under `held` and this link epoch.
    reached_seq: Option<u16>,
    target_intel: Option<TargetIntel>,
    run: Option<SimRun>,
    pointing: GimbalPointing,
    status: VehicleStatus,
    pending: Pending,
    /// The last position sample, for judging breaches again when the fences change.
    position_basis: Option<PositionBasis>,
    fences: Fences,
    breaches: BreachWatch,
}

impl Vehicle {
    fn new(sysid: Sysid, link: LinkView, fences: Fences, held: HeldMission) -> Self {
        Self {
            sysid,
            link,
            link_epoch: LinkEpoch::fresh(),
            profile: Profile::Unresolved,
            source: TelemetrySource {
                current: Source::Mavlink,
                switched: None,
            },
            companion_heard: None,
            last_heard: None,
            armed: Fresh::unknown(),
            mode: Fresh::unknown(),
            position: Fresh::unknown(),
            altitude: Fresh::unknown(),
            heading: Fresh::unknown(),
            velocity: Fresh::unknown(),
            battery: Fresh::unknown(),
            gps: Fresh::unknown(),
            sensors: Fresh::unknown(),
            home: None,
            mission: Fresh::unknown(),
            held,
            held_changed: false,
            reached_seq: None,
            target_intel: None,
            run: None,
            pointing: GimbalPointing::Unknown,
            status: VehicleStatus::Unknown,
            pending: Pending::default(),
            position_basis: None,
            fences,
            breaches: BreachWatch::default(),
        }
    }

    fn apply(&mut self, tagged: Tagged, now: Stamp, events: &mut Vec<VehicleEventKind>) {
        let at = tagged.at;
        if self.last_heard.is_none_or(|heard| heard.mono < at.mono) {
            self.last_heard = Some(at);
        }
        match tagged.source {
            SourceTag::Companion => {
                self.companion_heard = Some(at);
                self.switch(Source::Companion, SwitchReason::CompanionHeard, now, events);
            }
            SourceTag::Mavlink(_) => self.fall_back_if_companion_silent(now, events),
        }
        let mavlink_yields = matches!(tagged.source, SourceTag::Mavlink(_))
            && self.source.current == Source::Companion;
        let source = match tagged.source {
            SourceTag::Companion => Source::Companion,
            SourceTag::Mavlink(_) => Source::Mavlink,
        };
        for telemetry in tagged.telemetry {
            if mavlink_yields && companion_reports(&telemetry) {
                continue;
            }
            self.observe(telemetry, at, source, events);
        }
    }

    fn observe(
        &mut self,
        telemetry: DecodedTelemetry,
        at: Stamp,
        source: Source,
        events: &mut Vec<VehicleEventKind>,
    ) {
        match telemetry {
            DecodedTelemetry::Profile(profile) => self.profile = profile,
            DecodedTelemetry::Armed(armed) => {
                if self.armed.value().map(|(previous, _)| *previous) != Some(armed) {
                    events.push(VehicleEventKind::ArmedChanged(armed));
                }
                self.armed = Fresh::observed((armed, ArmedBasis::Telemetry), at);
            }
            DecodedTelemetry::Mode(mode) => self.observe_mode(mode, at, events),
            DecodedTelemetry::CompanionMode(name) => {
                self.observe_mode(companion_mode(&name, self.profile), at, events);
            }
            DecodedTelemetry::Position(position) => {
                self.position = Fresh::observed(position, at);
                let gps = match self.gps.as_of(at.mono) {
                    Freshness::Fresh { value, .. } => Some(*value),
                    Freshness::Stale { .. } | Freshness::Unknown => None,
                };
                let basis = PositionBasis {
                    position,
                    at,
                    source,
                    gps,
                };
                self.position_basis = Some(basis);
                self.judge_breaches(basis, events);
            }
            DecodedTelemetry::Altitude(altitude) => self.altitude = Fresh::observed(altitude, at),
            DecodedTelemetry::Heading(heading) => self.heading = Fresh::observed(heading, at),
            DecodedTelemetry::Velocity(velocity) => self.velocity = Fresh::observed(velocity, at),
            DecodedTelemetry::Battery(battery) => self.battery = Fresh::observed(battery, at),
            DecodedTelemetry::Gps(gps) => self.gps = Fresh::observed(gps, at),
            DecodedTelemetry::Sensors(sensors) => self.sensors = Fresh::observed(sensors, at),
            DecodedTelemetry::Home(home) => self.home = Some(home),
            DecodedTelemetry::Mission(mission) => {
                if self
                    .reached_seq
                    .is_some_and(|reached| mission.seq < reached)
                {
                    self.reached_seq = None;
                }
                self.held_changed = false;
                self.mission = Fresh::observed(mission, at);
            }
            DecodedTelemetry::MissionItemReached { seq } => self.reached_seq = Some(seq),
        }
    }

    fn judge_breaches(&mut self, basis: PositionBasis, events: &mut Vec<VehicleEventKind>) {
        let mut breach_events = Vec::new();
        self.breaches
            .observe(self.sysid, basis, &self.fences, &mut breach_events);
        events.extend(breach_events.into_iter().map(VehicleEventKind::from));
    }

    /// The registry changed: breaches of fences that went away clear, and the last position, if
    /// still fresh, is judged against the new fences.
    fn set_fences(&mut self, fences: Fences, now: Stamp, events: &mut Vec<VehicleEventKind>) {
        self.fences = fences;
        let mut breach_events = Vec::new();
        self.breaches
            .fences_changed(self.sysid, &self.fences, &mut breach_events);
        events.extend(breach_events.into_iter().map(VehicleEventKind::from));
        let fresh = self
            .position_basis
            .filter(|basis| now.mono.saturating_duration_since(basis.at.mono) < STALE_AFTER);
        if let Some(basis) = fresh {
            self.judge_breaches(basis, events);
        }
    }

    /// An accepted arm or disarm shows at once. Telemetry observed at the same moment or later
    /// wins, and the next telemetry replaces it.
    fn arm_ack(&mut self, armed: Armed, at: Stamp, events: &mut Vec<VehicleEventKind>) {
        if self.armed.at().is_some_and(|seen| seen.mono >= at.mono) {
            return;
        }
        if self.armed.value().map(|(previous, _)| *previous) != Some(armed) {
            events.push(VehicleEventKind::ArmedChanged(armed));
        }
        self.armed = Fresh::observed((armed, ArmedBasis::CommandAck), at);
    }

    fn point(&mut self, pointing: GimbalPointing, events: &mut Vec<VehicleEventKind>) {
        if self.pointing != pointing {
            self.pointing = pointing;
            events.push(VehicleEventKind::GimbalPointing(pointing));
        }
    }

    fn observe_mode(&mut self, mode: Mode, at: Stamp, events: &mut Vec<VehicleEventKind>) {
        if self.mode.value() != Some(&mode) {
            events.push(VehicleEventKind::ModeChanged(mode));
        }
        self.mode = Fresh::observed(mode, at);
    }

    fn fall_back_if_companion_silent(&mut self, now: Stamp, events: &mut Vec<VehicleEventKind>) {
        let silent = self
            .companion_heard
            .is_none_or(|heard| companion_silent(heard, now.mono));
        if self.source.current == Source::Companion && silent {
            self.switch(Source::Mavlink, SwitchReason::CompanionSilent, now, events);
        }
    }

    fn switch(
        &mut self,
        to: Source,
        reason: SwitchReason,
        now: Stamp,
        events: &mut Vec<VehicleEventKind>,
    ) {
        if self.source.current == to {
            return;
        }
        self.source = TelemetrySource {
            current: to,
            switched: Some(SourceSwitch { reason, at: now }),
        };
        events.push(VehicleEventKind::SourceSwitched { to, reason });
    }

    /// Applies what time alone changes: the source fallback and the status.
    fn settle(&mut self, now: Stamp, events: &mut Vec<VehicleEventKind>) {
        self.fall_back_if_companion_silent(now, events);
        let status = derive_status(
            &self.armed,
            &self.mode,
            &self.altitude,
            self.last_heard,
            now.mono,
        );
        if status != self.status {
            events.push(VehicleEventKind::StatusChanged {
                from: self.status,
                to: status,
            });
            self.status = status;
        }
    }

    /// The next instant at which time alone changes the source, the status or a command verdict.
    fn next_wake(&self, now: Instant) -> Option<Instant> {
        let companion = (self.source.current == Source::Companion)
            .then(|| crossing(self.companion_heard, COMPANION_SILENCE, now))
            .flatten();
        [
            companion,
            crossing(self.last_heard, OFFLINE_AFTER, now),
            crossing(self.armed.at(), STALE_AFTER, now),
            crossing(self.mode.at(), STALE_AFTER, now),
            crossing(self.altitude.at(), STALE_AFTER, now),
            crossing(self.position.at(), STALE_AFTER, now),
            crossing(self.heading.at(), STALE_AFTER, now),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Begins a new link epoch when the live, trusted link ends or speaks for another board.
    fn set_link(&mut self, view: LinkView) {
        let before = trusted_board(&self.link);
        if before.is_some() && before != trusted_board(&view) {
            self.link_epoch = LinkEpoch::fresh();
            self.reached_seq = None;
        }
        self.link = view;
    }

    fn snapshot(&self, updated: Stamp) -> VehicleSnapshot {
        let mut snapshot = VehicleSnapshot {
            sysid: self.sysid,
            origin: self.origin(),
            profile: self.profile,
            link: self.link.link,
            link_epoch: self.link_epoch,
            identity: self.link.identity.clone(),
            source: self.source,
            armed: self.armed,
            mode: self.mode,
            position: self.position,
            altitude: self.altitude,
            heading: self.heading,
            velocity: self.velocity,
            battery: self.battery,
            gps: self.gps,
            sensors: self.sensors,
            home: self.home,
            mission: self.mission,
            mission_progress: self.mission_progress(),
            target_intel: self.target_intel,
            pointing: self.pointing,
            status: self.status,
            pending: self.pending,
            breaches: self.breaches.breaches(),
            availability: Availabilities::from_fn(|_| Availability::Allowed),
            updated,
        };
        snapshot.availability = availability(&snapshot, &self.fences, updated.mono);
        snapshot
    }
}

impl Vehicle {
    /// Takes what the book now says this vehicle holds. A different record drops the reached
    /// item, and the next MISSION_CURRENT is the first one read against it.
    fn hold(&mut self, held: HeldMission) {
        if held != self.held {
            self.held = held;
            self.held_changed = true;
            self.reached_seq = None;
        }
    }

    /// Stamped with the MISSION_CURRENT it reads, so it is never fresher than that.
    fn mission_progress(&self) -> Fresh<MissionProgress> {
        let (Some(current), Some(at)) = (self.mission.value(), self.mission.at()) else {
            return Fresh::unknown();
        };
        let held = if self.held_changed {
            HeldMission::Unknown
        } else {
            self.held
        };
        Fresh::observed(progress(self.profile, current, &held, self.reached_seq), at)
    }

    /// Sim exactly while only sim links ever heard the vehicle, whatever run was named for it.
    fn origin(&self) -> VehicleOrigin {
        if !self.link.sim {
            return VehicleOrigin::Real;
        }
        // The sim host names the run before the link opens, so a missing one is never seen; a sim
        // link's vehicle still shows as sim without it.
        let run = self.run.clone().unwrap_or(SimRun {
            studio: String::new(),
            run_id: String::new(),
        });
        VehicleOrigin::Sim {
            studio: run.studio,
            run_id: run.run_id,
        }
    }
}

/// The board a live link with a trusted identity speaks for (`Some(None)` while no board was
/// singled out), or `None` when there is no such link.
fn trusted_board(view: &LinkView) -> Option<Option<BoardId>> {
    let live = matches!(view.link, LinkState::Alive { .. }) && view.identity.observations_trusted();
    let kept = match &view.identity {
        IdentityState::Restricted { kept, .. } => Some(*kept),
        IdentityState::Ok | IdentityState::Conflict { .. } => None,
    };
    live.then_some(kept)
}

fn view_of(views: &LinkViews, sysid: Sysid) -> Option<LinkView> {
    views.get(&sysid).cloned()
}

fn held_of(book: &HeldMissions, sysid: Sysid) -> HeldMission {
    book.get(&sysid).copied().unwrap_or(HeldMission::Unknown)
}

/// A vehicle heard only from its companion computer, before the link manager lists it.
const NEVER_SEEN: LinkView = LinkView {
    link: LinkState::NeverSeen,
    identity: IdentityState::Ok,
    sim: false,
    sole_boards: BTreeMap::new(),
};

impl From<BreachEvent> for VehicleEventKind {
    fn from(event: BreachEvent) -> Self {
        match event {
            BreachEvent::Breached(breach) => Self::GeofenceBreached(breach),
            BreachEvent::Cleared { fence, reason } => Self::GeofenceCleared { fence, reason },
        }
    }
}

pub(crate) struct Outputs {
    pub fleet: Arc<watch::Sender<FleetSnapshot>>,
    pub events: broadcast::Sender<VehicleEvent>,
}

pub(crate) async fn run(
    sysid: Sysid,
    mut inputs: mpsc::Receiver<Input>,
    mut views: watch::Receiver<Arc<LinkViews>>,
    mut runs: watch::Receiver<SimRuns>,
    mut book: watch::Receiver<HeldMissions>,
    mut fences: watch::Receiver<Fences>,
    outputs: Outputs,
) {
    let initial = view_of(&views.borrow_and_update(), sysid).unwrap_or(NEVER_SEEN);
    let mut vehicle = Vehicle::new(
        sysid,
        initial,
        fences.borrow_and_update().clone(),
        held_of(&book.borrow_and_update(), sysid),
    );
    vehicle.run = runs.borrow_and_update().get(&sysid).cloned();
    let mut views_open = true;
    let mut runs_open = true;
    let mut book_open = true;
    let mut fences_open = true;
    let mut events = Vec::new();
    loop {
        let stamp = now();
        vehicle.settle(stamp, &mut events);
        let snapshot = Arc::new(vehicle.snapshot(stamp));
        outputs.fleet.send_modify(|fleet| {
            Arc::make_mut(fleet).insert(sysid, snapshot);
        });
        for kind in events.drain(..) {
            // No subscriber is not a loss: nobody was listening.
            let _ = outputs.events.send(VehicleEvent {
                sysid,
                at: stamp,
                kind,
            });
        }

        let wake = vehicle
            .next_wake(stamp.mono)
            .map(tokio::time::Instant::from_std);
        tokio::select! {
            input = inputs.recv() => match input {
                None => {
                    outputs.fleet.send_modify(|fleet| {
                        Arc::make_mut(fleet).remove(&sysid);
                    });
                    return;
                }
                Some(Input::Frame(frame)) => {
                    if let Some(tagged) = decode(&frame) {
                        vehicle.apply(tagged, now(), &mut events);
                    }
                }
                Some(Input::Companion(tagged)) => vehicle.apply(tagged, now(), &mut events),
                Some(Input::ArmAck { armed, at }) => vehicle.arm_ack(armed, at, &mut events),
                Some(Input::Pointing(pointing)) => vehicle.point(pointing, &mut events),
                Some(Input::TargetIntel(intel)) => vehicle.target_intel = intel,
                Some(Input::LandHere(wait)) => vehicle.pending.land_here = wait,
                Some(Input::PadOrder(wait)) => vehicle.pending.pad_order = wait,
            },
            changed = views.changed(), if views_open => match changed {
                Ok(()) => {
                    if let Some(view) = view_of(&views.borrow_and_update(), sysid) {
                        vehicle.set_link(view);
                    }
                }
                Err(_) => views_open = false,
            },
            changed = runs.changed(), if runs_open => match changed {
                Ok(()) => vehicle.run = runs.borrow_and_update().get(&sysid).cloned(),
                Err(_) => runs_open = false,
            },
            changed = book.changed(), if book_open => match changed {
                Ok(()) => vehicle.hold(held_of(&book.borrow_and_update(), sysid)),
                Err(_) => book_open = false,
            },
            changed = fences.changed(), if fences_open => match changed {
                Ok(()) => {
                    let next = fences.borrow_and_update().clone();
                    vehicle.set_fences(next, now(), &mut events);
                }
                Err(_) => fences_open = false,
            },
            () = sleep_until(wake.unwrap_or_else(tokio::time::Instant::now)), if wake.is_some() => {}
        }
    }
}
