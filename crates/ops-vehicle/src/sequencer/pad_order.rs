//! Spec FLT-11 and A-22. Vehicles that share a pad are registered with the layer each climbs and
//! descends in. Higher layers leave first: a vehicle that reached its layer is paused until every
//! higher one is clear above it. Lower layers land first: a vehicle at its mission end is paused
//! until every lower one is at its mission end or on the ground. The order pauses and resumes
//! with its own commands (`CommandSource::PadOrder`) and never starts a vehicle.
//!
//! Operator commands meet the order just before they are sent ([`PadOrders::gate`]). A
//! mission_start to a vehicle the order holds is refused, and any other command that is not
//! neutral takes the vehicle out of the order, so the operator flies it.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use ops_api::{
    Armed, FleetSnapshot, PadBlocker, PadHold, PadOrderId, PadOrderWait, PadPhase, RejectReason,
    Sysid, VehicleStates, Verb, WaitReason,
};
use simi_mavlink::ModeCategory;
use tokio::task::AbortHandle;

use super::{Seen, horizontal_distance_m};
use crate::actor::{Input, now};
use crate::command::issue::{CommandSource, Commander};
use crate::command::types::Command;
use crate::fleet::Fleet;

/// A climbing vehicle this close under its layer counts as there. Pausing at the layer itself
/// would come too late: by then the mission has moved on to the next item.
pub const CLIMB_HOLD_BELOW_M: f64 = 3.0;
/// Within this of home, the item before the last counts as the mission end.
pub const PAD_ARRIVAL_RADIUS_M: f64 = 15.0;

/// Commands that change neither altitude nor path. Arm and the motor commands are accepted only
/// on the ground, so they cannot change a vehicle in the air.
fn neutral(verb: Verb) -> bool {
    matches!(
        verb,
        Verb::Arm
            | Verb::Capture
            | Verb::Gimbal
            | Verb::PointGimbalAt
            | Verb::PointGimbalClear
            | Verb::StopTracking
            | Verb::ChangeSpeed
            | Verb::MotorTest
            | Verb::MotorStop
    )
}

/// One vehicle of a registered order.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layer {
    pub sysid: Sysid,
    pub layer_m: f64,
}

#[derive(Debug, Clone, PartialEq)]
struct Member {
    sysid: Sysid,
    layer_m: f64,
    /// The order still flies it. A released member stays in the list: it still blocks the others.
    controlled: bool,
    departed: bool,
    hold: Option<PadHold>,
    /// A pause with no answer may still have reached the vehicle, so leaving sends a resume.
    pause_tried: bool,
    waiting_for: Option<PadBlocker>,
    /// What the vehicle's snapshot was last told.
    shown: Option<PadOrderWait>,
}

impl Member {
    fn new(layer: Layer) -> Self {
        Self {
            sysid: layer.sysid,
            layer_m: layer.layer_m,
            controlled: true,
            departed: false,
            hold: None,
            pause_tried: false,
            waiting_for: None,
            shown: None,
        }
    }

    fn phase(&self) -> PadPhase {
        if self.departed {
            PadPhase::Landing
        } else {
            PadPhase::Climb
        }
    }

    fn release(&mut self, why: &str) {
        if self.controlled {
            tracing::info!(
                sysid = self.sysid.get(),
                why,
                "pad order released the vehicle"
            );
        }
        self.controlled = false;
        self.hold = None;
        self.waiting_for = None;
    }

    fn wait(&self, order: PadOrderId) -> Option<PadOrderWait> {
        self.controlled.then_some(PadOrderWait {
            order,
            layer_m: self.layer_m,
            phase: self.phase(),
            hold: self.hold,
            waiting_for: self.waiting_for,
        })
    }
}

#[derive(Debug)]
struct Order {
    vertical_minimum_m: f64,
    members: Vec<Member>,
    task: Option<AbortHandle>,
}

#[derive(Debug, Default)]
struct Orders {
    next: u64,
    orders: BTreeMap<PadOrderId, Order>,
}

impl Orders {
    fn member(&mut self, sysid: Sysid) -> Option<(PadOrderId, &mut Member)> {
        self.orders.iter_mut().find_map(|(id, order)| {
            order
                .members
                .iter_mut()
                .find(|m| m.sysid == sysid && m.controlled)
                .map(|m| (*id, m))
        })
    }

    /// Tells each vehicle's snapshot what changed in `id`.
    fn show(&mut self, fleet: &Fleet, id: PadOrderId) {
        let Some(order) = self.orders.get_mut(&id) else {
            return;
        };
        for member in &mut order.members {
            let wait = member.wait(id);
            if wait != member.shown {
                member.shown = wait;
                fleet.try_input(member.sysid, Input::PadOrder(wait));
            }
        }
    }
}

/// Every registered pad order.
#[derive(Debug, Default)]
pub(crate) struct PadOrders(Mutex<Orders>);

/// What the order does next for one member.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Decision {
    Depart,
    Land,
    Finish,
    Wait(PadBlocker),
}

/// A command the order sends, decided under the lock and sent outside it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Step {
    Pause(Sysid),
    Resume(Sysid, Decision),
}

impl PadOrders {
    fn lock(&self) -> std::sync::MutexGuard<'_, Orders> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers vehicles that share a pad. A vehicle already in another order leaves it, and a
    /// hold that order placed carries over, so leaving the hold later still sends a resume.
    pub fn register(
        &self,
        commander: &Commander,
        layers: &[Layer],
        vertical_minimum_m: f64,
    ) -> PadOrderId {
        let mut orders = self.lock();
        orders.next += 1;
        let id = PadOrderId(orders.next);
        let mut members = Vec::with_capacity(layers.len());
        for layer in layers {
            let mut member = Member::new(*layer);
            if let Some((_, previous)) = orders.member(layer.sysid) {
                member.hold = previous.hold.map(|_| PadHold::Held);
                member.pause_tried = previous.pause_tried;
                member.shown = previous.shown.take();
                previous.release("a new pad order");
            }
            members.push(member);
        }
        orders.orders.insert(
            id,
            Order {
                vertical_minimum_m,
                members,
                task: None,
            },
        );
        let task = tokio::spawn(run(commander.clone(), id));
        if let Some(order) = orders.orders.get_mut(&id) {
            order.task = Some(task.abort_handle());
        }
        orders.show(commander.fleet(), id);
        tracing::info!(order = id.0, ?layers, "pad order registered");
        id
    }

    /// Ends an order. Every vehicle stays as it is; a held one stays held until the operator
    /// commands it. False for an unknown id.
    pub fn delete(&self, fleet: &Fleet, id: PadOrderId) -> bool {
        let mut orders = self.lock();
        let Some(order) = orders.orders.get_mut(&id) else {
            return false;
        };
        if let Some(task) = order.task.take() {
            task.abort();
        }
        for member in &mut order.members {
            member.release("pad order deleted");
        }
        orders.show(fleet, id);
        orders.orders.remove(&id);
        true
    }

    /// Spec A-22 for a command that passed validation and is about to be sent. The order's own
    /// commands go only to a vehicle it still flies; an operator's mission_start to a held vehicle
    /// is refused; any other operator command that is not neutral releases the vehicle.
    pub fn gate(
        &self,
        fleet: &Fleet,
        sysid: Sysid,
        verb: Verb,
        source: CommandSource,
    ) -> Result<(), Gate> {
        let mut orders = self.lock();
        if source == CommandSource::PadOrder {
            return match orders.member(sysid) {
                Some(_) => Ok(()),
                None => Err(Gate::Released),
            };
        }
        if neutral(verb) {
            return Ok(());
        }
        let Some((id, member)) = orders.member(sysid) else {
            return Ok(());
        };
        if verb == Verb::MissionStart {
            if member.hold.is_some() {
                return Err(Gate::Held(RejectReason::PadOrderHeld {
                    waiting_for: member.waiting_for.map(|blocker| blocker.sysid),
                }));
            }
            if !member.departed {
                return Ok(());
            }
        }
        member.release(verb_name(verb));
        orders.show(fleet, id);
        Ok(())
    }

    /// Judges every member of `id` against `fleet` and marks the pauses it is about to send.
    /// `None` once the order flies no vehicle.
    fn plan(
        &self,
        fleet: &Fleet,
        id: PadOrderId,
        vehicles: &FleetSnapshot,
        now: Instant,
    ) -> Option<Vec<Step>> {
        let mut orders = self.lock();
        let order = orders.orders.get_mut(&id)?;
        let seen = |sysid: Sysid| {
            vehicles
                .get(&sysid)
                .map_or_else(Seen::default, |vehicle| Seen::of(vehicle, now))
        };
        // Once everyone that left is down, a vehicle that never took off has nothing to wait for.
        let any_departed = order.members.iter().any(|m| m.departed);
        let any_flying = order.members.iter().any(|m| m.departed && m.controlled);
        if any_departed && !any_flying {
            for member in order.members.iter_mut().filter(|m| m.controlled) {
                if seen(member.sysid).armed == Some(Armed::Disarmed) {
                    member.release("everyone that took off has landed");
                }
            }
        }
        let mut steps = Vec::new();
        for index in 0..order.members.len() {
            let member = &order.members[index];
            if !member.controlled {
                continue;
            }
            if taken_over(member, &seen(member.sysid)) {
                order.members[index].release("a failsafe or the pilot took the vehicle");
                continue;
            }
            match next_action(member, &order.members, &seen, order.vertical_minimum_m) {
                None => {}
                Some(Decision::Finish) => order.members[index].release("landed and disarmed"),
                Some(Decision::Wait(blocker)) => {
                    let member = &mut order.members[index];
                    member.waiting_for = Some(blocker);
                    if member.hold.is_none() {
                        // Marked before sending, so a mission_start while the pause flies is refused.
                        member.hold = Some(PadHold::Pausing);
                        member.pause_tried = true;
                        steps.push(Step::Pause(member.sysid));
                    }
                }
                Some(decision) => steps.push(Step::Resume(member.sysid, decision)),
            }
        }
        let flying = order.members.iter().any(|m| m.controlled);
        orders.show(fleet, id);
        if !flying {
            orders.orders.remove(&id);
            tracing::info!(order = id.0, "pad order finished");
            return None;
        }
        Some(steps)
    }

    /// Whether a resume is needed before `decision` takes effect for `sysid`.
    fn needs_resume(&self, id: PadOrderId, sysid: Sysid) -> Option<bool> {
        let mut orders = self.lock();
        let order = orders.orders.get_mut(&id)?;
        let member = order
            .members
            .iter()
            .find(|m| m.sysid == sysid && m.controlled)?;
        Some(member.pause_tried)
    }

    fn paused(&self, fleet: &Fleet, id: PadOrderId, sysid: Sysid, sent: bool) {
        self.update(fleet, id, sysid, |member| {
            if member.hold == Some(PadHold::Pausing) {
                member.hold = sent.then_some(PadHold::Held);
                if sent {
                    tracing::info!(sysid = sysid.get(), waiting_for = ?member.waiting_for, "pad order holds the vehicle");
                }
            }
        });
    }

    fn resumed(&self, fleet: &Fleet, id: PadOrderId, sysid: Sysid, decision: Decision) {
        self.update(fleet, id, sysid, |member| {
            member.hold = None;
            member.pause_tried = false;
            member.waiting_for = None;
            match decision {
                Decision::Depart => member.departed = true,
                _ => member.release("its turn to land"),
            }
        });
    }

    fn update(
        &self,
        fleet: &Fleet,
        id: PadOrderId,
        sysid: Sysid,
        change: impl FnOnce(&mut Member),
    ) {
        let mut orders = self.lock();
        let Some(order) = orders.orders.get_mut(&id) else {
            return;
        };
        if let Some(member) = order
            .members
            .iter_mut()
            .find(|m| m.sysid == sysid && m.controlled)
        {
            change(member);
        }
        orders.show(fleet, id);
    }
}

/// Why the order stops a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Gate {
    Held(RejectReason),
    /// The order's own command, for a vehicle it no longer flies.
    Released,
}

fn verb_name(verb: Verb) -> &'static str {
    match verb {
        Verb::MissionStart => "an operator mission_start after departure",
        _ => "an operator command",
    }
}

/// A vehicle in return or landing mode while held, or before it left, was taken by a failsafe or
/// the pilot. Resuming it would put it back in the mission over that return.
fn taken_over(member: &Member, seen: &Seen) -> bool {
    matches!(
        seen.mode,
        Some(ModeCategory::Return | ModeCategory::Landing)
    ) && (member.hold.is_some() || !member.departed)
}

/// Disarmed after leaving with this order, or disarmed just now. A vehicle that went quiet
/// disarmed without having left may only have lost its downlink and could take off.
fn on_ground(peer: &Member, seen: &Seen) -> bool {
    seen.armed_last == Some(Armed::Disarmed) && (peer.departed || seen.armed.is_some())
}

fn climb_blocker(peer: &Member, seen: &Seen, clear_above_m: f64) -> Option<WaitReason> {
    if on_ground(peer, seen) {
        return None;
    }
    match (seen.armed, seen.alt_m) {
        (Some(_), Some(alt)) if alt >= clear_above_m => None,
        (Some(_), Some(_)) => Some(WaitReason::PeerInTheWay),
        _ => Some(WaitReason::PeerUnknown),
    }
}

fn near_pad(seen: &Seen) -> bool {
    match (seen.position, seen.home) {
        (Some(here), Some(home)) => horizontal_distance_m(home, here) <= PAD_ARRIVAL_RADIUS_M,
        _ => false,
    }
}

/// On the last item, or on the one before it within 15 m of home.
fn at_mission_end(seen: &Seen) -> bool {
    let Some(mission) = seen.mission else {
        return false;
    };
    mission.seq >= mission.last || (mission.seq + 1 == mission.last && near_pad(seen))
}

fn landing_blocker(peer: &Member, seen: &Seen) -> Option<WaitReason> {
    if on_ground(peer, seen) {
        None
    } else if seen.armed.is_none() {
        Some(WaitReason::PeerUnknown)
    } else if at_mission_end(seen) {
        None
    } else {
        Some(WaitReason::PeerInTheWay)
    }
}

/// The blocker the operator must clear comes first.
fn first_blocker(found: &[PadBlocker]) -> Option<PadBlocker> {
    found
        .iter()
        .find(|b| b.reason == WaitReason::PeerUnknown)
        .or(found.first())
        .copied()
}

fn next_action(
    member: &Member,
    members: &[Member],
    seen: &impl Fn(Sysid) -> Seen,
    vertical_minimum_m: f64,
) -> Option<Decision> {
    let state = seen(member.sysid);
    let armed = state.armed?;
    let others = members.iter().filter(|m| m.sysid != member.sysid);
    if armed == Armed::Disarmed {
        return member.departed.then_some(Decision::Finish);
    }
    if !member.departed {
        let alt = state.alt_m?;
        if alt < member.layer_m - CLIMB_HOLD_BELOW_M {
            return None;
        }
        let clear_above_m = member.layer_m + vertical_minimum_m;
        let above: Vec<PadBlocker> = others
            .filter(|peer| peer.layer_m > member.layer_m)
            .filter_map(|peer| {
                climb_blocker(peer, &seen(peer.sysid), clear_above_m).map(|reason| PadBlocker {
                    sysid: peer.sysid,
                    reason,
                })
            })
            .collect();
        return Some(first_blocker(&above).map_or(Decision::Depart, Decision::Wait));
    }
    if !at_mission_end(&state) {
        return None;
    }
    let below: Vec<PadBlocker> = others
        .filter(|peer| peer.layer_m < member.layer_m)
        .filter_map(|peer| {
            landing_blocker(peer, &seen(peer.sysid)).map(|reason| PadBlocker {
                sysid: peer.sysid,
                reason,
            })
        })
        .collect();
    Some(first_blocker(&below).map_or(Decision::Land, Decision::Wait))
}

/// Judges the order on every fleet change and sends what it decided. Between the judgment and
/// the send the only waits are the commands themselves; an operator command in between meets the
/// gate, which sends the order's command only to a vehicle the order still flies.
async fn run(commander: Commander, id: PadOrderId) {
    let mut fleet = commander.fleet().subscribe();
    let orders: &PadOrders = commander.pad_orders();
    loop {
        let vehicles: FleetSnapshot = Arc::clone(&fleet.borrow_and_update());
        let Some(steps) = orders.plan(commander.fleet(), id, &vehicles, now().mono) else {
            return;
        };
        for step in steps {
            match step {
                Step::Pause(sysid) => {
                    let sent = commander
                        .issue(sysid, Command::Pause, CommandSource::PadOrder)
                        .await;
                    if let Err(error) = &sent {
                        tracing::warn!(sysid = sysid.get(), ?error, "pad order pause failed");
                    }
                    orders.paused(commander.fleet(), id, sysid, sent.is_ok());
                }
                Step::Resume(sysid, decision) => {
                    if orders.needs_resume(id, sysid) == Some(true) {
                        let sent = commander
                            .issue(sysid, Command::Continue, CommandSource::PadOrder)
                            .await;
                        if let Err(error) = sent {
                            // Tried again on the next judgment.
                            tracing::warn!(sysid = sysid.get(), ?error, "pad order resume failed");
                            continue;
                        }
                    }
                    orders.resumed(commander.fleet(), id, sysid, decision);
                }
            }
        }
        if fleet.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sequencer::{MissionProgress, Speed};

    fn sysid(n: u8) -> Sysid {
        Sysid::new(n).unwrap()
    }

    fn member(n: u8, layer_m: f64) -> Member {
        Member::new(Layer {
            sysid: sysid(n),
            layer_m,
        })
    }

    fn flying(alt_m: f64) -> Seen {
        Seen {
            armed: Some(Armed::Armed),
            armed_last: Some(Armed::Armed),
            alt_m: Some(alt_m),
            speed: Speed::Unknown,
            ..Seen::default()
        }
    }

    fn table(states: Vec<(u8, Seen)>) -> impl Fn(Sysid) -> Seen {
        let states: BTreeMap<Sysid, Seen> =
            states.into_iter().map(|(n, s)| (sysid(n), s)).collect();
        move |id| states.get(&id).copied().unwrap_or_default()
    }

    #[test]
    fn a_lower_layer_waits_at_its_layer_until_the_higher_one_is_clear_above() {
        let members = [member(1, 40.0), member(2, 20.0)];
        let low = &members[1];
        let below_layer = table(vec![(1, flying(10.0)), (2, flying(16.0))]);
        assert_eq!(next_action(low, &members, &below_layer, 15.0), None);
        let blocked = table(vec![(1, flying(30.0)), (2, flying(18.0))]);
        assert_eq!(
            next_action(low, &members, &blocked, 15.0),
            Some(Decision::Wait(PadBlocker {
                sysid: sysid(1),
                reason: WaitReason::PeerInTheWay
            }))
        );
        let clear = table(vec![(1, flying(35.0)), (2, flying(20.0))]);
        assert_eq!(
            next_action(low, &members, &clear, 15.0),
            Some(Decision::Depart)
        );
        let unknown = table(vec![(2, flying(20.0))]);
        assert_eq!(
            next_action(low, &members, &unknown, 15.0),
            Some(Decision::Wait(PadBlocker {
                sysid: sysid(1),
                reason: WaitReason::PeerUnknown
            })),
            "a peer nobody can see is never taken as out of the way"
        );
        let top = &members[0];
        let top_at_layer = table(vec![(1, flying(38.0)), (2, flying(18.0))]);
        assert_eq!(
            next_action(top, &members, &top_at_layer, 15.0),
            Some(Decision::Depart),
            "nothing is above the top layer"
        );
    }

    #[test]
    fn a_higher_layer_lands_after_the_lower_ones_reach_their_mission_end() {
        let mut members = [member(1, 40.0), member(2, 20.0)];
        members.iter_mut().for_each(|m| m.departed = true);
        let at_end = |seq| Seen {
            mission: Some(MissionProgress { seq, last: 4 }),
            ..flying(30.0)
        };
        let lower_busy = table(vec![(1, at_end(4)), (2, at_end(2))]);
        assert_eq!(
            next_action(&members[0], &members, &lower_busy, 15.0),
            Some(Decision::Wait(PadBlocker {
                sysid: sysid(2),
                reason: WaitReason::PeerInTheWay
            }))
        );
        assert_eq!(next_action(&members[1], &members, &lower_busy, 15.0), None);
        let both_done = table(vec![(1, at_end(4)), (2, at_end(4))]);
        assert_eq!(
            next_action(&members[0], &members, &both_done, 15.0),
            Some(Decision::Land)
        );
        assert_eq!(
            next_action(&members[1], &members, &both_done, 15.0),
            Some(Decision::Land)
        );
        let landed = Seen {
            armed: Some(Armed::Disarmed),
            armed_last: Some(Armed::Disarmed),
            ..Seen::default()
        };
        let lower_down = table(vec![(1, at_end(4)), (2, landed)]);
        assert_eq!(
            next_action(&members[0], &members, &lower_down, 15.0),
            Some(Decision::Land)
        );
        assert_eq!(
            next_action(&members[1], &members, &lower_down, 15.0),
            Some(Decision::Finish)
        );
    }

    #[test]
    fn a_return_while_held_or_before_departure_is_a_takeover() {
        let mut held = member(1, 20.0);
        let returning = Seen {
            mode: Some(ModeCategory::Return),
            ..flying(20.0)
        };
        assert!(taken_over(&held, &returning), "before departure");
        held.departed = true;
        assert!(!taken_over(&held, &returning), "a mission that ends in RTL");
        held.hold = Some(PadHold::Held);
        assert!(taken_over(&held, &returning));
    }
}
