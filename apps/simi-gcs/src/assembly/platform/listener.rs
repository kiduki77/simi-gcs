//! The main API listener, and what happens when it is lost. A GCS whose listener stopped
//! accepting still flies vehicles over its links, but no screen can reach it. It exits so its
//! service starts it again, unless a vehicle may be flying: then it holds (spec appendix B,
//! `ListenerLostHold`) and exits once [`ArmedGuard`] passes.

use std::io;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use ops_api::{ArmedGuard, Blocker, GuardDecision, GuardScope, GuardSite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};

/// How long accepts must keep failing, with no connection in between, before the listener counts
/// as lost.
pub const LOST_AFTER: Duration = Duration::from_secs(5);

/// How often a held shutdown asks the guard again. Staleness changes with time alone, so this is
/// a poll and not a wait on the fleet.
pub const HOLD_RECHECK: Duration = Duration::from_secs(1);

const RETRY_ACCEPT: Duration = Duration::from_secs(1);

/// What the main API listener is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListenerState {
    Serving,
    /// Lost, and the guard blocks shutdown for these vehicles, in sysid order.
    HoldingForFlight(Vec<Blocker>),
    /// Lost, and nothing blocks: the process is exiting so its service restarts it.
    Stopping,
}

/// A run of accept failures that are not one client's connection going away.
#[derive(Debug, Default)]
struct AcceptFailures {
    since: Option<Instant>,
}

impl AcceptFailures {
    /// Whether the listener counts as lost after a failure at `now`.
    fn failed(&mut self, error: &io::Error, now: Instant) -> bool {
        if is_connection_error(error) {
            return false;
        }
        let since = *self.since.get_or_insert(now);
        now.duration_since(since) >= LOST_AFTER
    }

    fn accepted(&mut self) {
        self.since = None;
    }
}

fn is_connection_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

/// A TCP listener that reports, once, when it is lost, and then accepts nothing more. Connections
/// already open keep being served.
pub struct WatchedListener {
    listener: TcpListener,
    failures: AcceptFailures,
    lost: Option<oneshot::Sender<()>>,
}

impl WatchedListener {
    /// `lost` resolves when the listener is lost.
    pub fn new(listener: TcpListener) -> (WatchedListener, oneshot::Receiver<()>) {
        let (lost, on_lost) = oneshot::channel();
        let watched = WatchedListener {
            listener,
            failures: AcceptFailures::default(),
            lost: Some(lost),
        };
        (watched, on_lost)
    }
}

impl axum::serve::Listener for WatchedListener {
    type Io = TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (TcpStream, SocketAddr) {
        loop {
            if self.lost.is_none() {
                return std::future::pending().await;
            }
            match self.listener.accept().await {
                Ok(accepted) => {
                    self.failures.accepted();
                    return accepted;
                }
                Err(error) => {
                    if self.failures.failed(&error, Instant::now()) {
                        tracing::error!(%error, "main API listener lost");
                        if let Some(lost) = self.lost.take() {
                            let _ = lost.send(());
                        }
                        continue;
                    }
                    if !is_connection_error(&error) {
                        tracing::warn!(%error, "main API listener accept failed");
                        tokio::time::sleep(RETRY_ACCEPT).await;
                    }
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

/// Holds shutdown while `ArmedGuard(ListenerLostHold, AllVehicles)` blocks, publishing the hold
/// in `state`, and returns once it passes, with `state` at [`ListenerState::Stopping`].
pub async fn hold_while_blocked(
    guard: &ArmedGuard,
    state: &watch::Sender<ListenerState>,
    recheck: Duration,
) {
    let mut held = false;
    loop {
        match guard.check(GuardSite::ListenerLostHold, &GuardScope::AllVehicles) {
            GuardDecision::Clear => {
                tracing::error!("main API listener lost; exiting so the service restarts the GCS");
                state.send_replace(ListenerState::Stopping);
                return;
            }
            GuardDecision::Blocked(blockers) => {
                if !held {
                    held = true;
                    tracing::error!(
                        vehicles = blockers.len(),
                        "main API listener lost; holding shutdown while a vehicle may be flying"
                    );
                }
                state.send_if_modified(|current| {
                    let holding = ListenerState::HoldingForFlight(blockers);
                    let changed = *current != holding;
                    *current = holding;
                    changed
                });
            }
        }
        tokio::time::sleep(recheck).await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use ops_api::{
        Armed, ArmedBasis, Availabilities, Availability, BlockReason, FleetSnapshot, Fresh,
        IdentityState, LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid, SystemClock,
        VehicleOrigin, VehicleSnapshot, VehicleStates,
    };

    use super::*;

    struct Fleet(watch::Sender<FleetSnapshot>);

    impl VehicleStates for Fleet {
        fn snapshot(&self, sysid: Sysid) -> Option<Arc<VehicleSnapshot>> {
            self.0.borrow().get(&sysid).cloned()
        }

        fn subscribe(&self) -> watch::Receiver<FleetSnapshot> {
            self.0.subscribe()
        }
    }

    fn vehicle(id: u8, armed: Armed) -> (Sysid, Arc<VehicleSnapshot>) {
        let sysid = Sysid::new(id).unwrap();
        let now = Stamp::now();
        let link = LinkState::Alive {
            route: RouteSummary {
                link: LinkId::new(1),
                autopilot_component: 1,
                priority: Priority(10),
                signed: false,
            },
            last_heartbeat: now,
        };
        let snapshot = VehicleSnapshot {
            armed: Fresh::observed((armed, ArmedBasis::Telemetry), now),
            ..VehicleSnapshot::unobserved(
                sysid,
                VehicleOrigin::Real,
                link,
                IdentityState::Ok,
                Availabilities::from_fn(|_| Availability::Allowed),
                now,
            )
        };
        (sysid, Arc::new(snapshot))
    }

    fn put(fleet: &Fleet, vehicles: Vec<(Sysid, Arc<VehicleSnapshot>)>) {
        fleet
            .0
            .send_replace(Arc::new(vehicles.into_iter().collect::<BTreeMap<_, _>>()));
    }

    #[tokio::test]
    async fn b_site_listener_lost_hold() {
        let (fleet, _) = watch::channel(FleetSnapshot::default());
        let fleet = Arc::new(Fleet(fleet));
        put(
            &fleet,
            vec![vehicle(1, Armed::Armed), vehicle(2, Armed::Disarmed)],
        );
        let guard = ArmedGuard::new(fleet.clone(), Arc::new(SystemClock));
        let (state, mut seen) = watch::channel(ListenerState::Serving);

        let recheck = Duration::from_millis(10);
        let hold = tokio::spawn(async move { hold_while_blocked(&guard, &state, recheck).await });
        seen.changed().await.unwrap();
        assert_eq!(
            *seen.borrow_and_update(),
            ListenerState::HoldingForFlight(vec![Blocker {
                sysid: Sysid::new(1).unwrap(),
                reason: BlockReason::Armed,
            }]),
            "an armed vehicle holds the shutdown, and only it is named"
        );
        tokio::time::sleep(recheck * 5).await;
        assert!(!hold.is_finished(), "still held while the vehicle is armed");

        put(
            &fleet,
            vec![vehicle(1, Armed::Disarmed), vehicle(2, Armed::Disarmed)],
        );
        tokio::time::timeout(Duration::from_secs(5), hold)
            .await
            .expect("the hold ends once every vehicle is disarmed")
            .unwrap();
        assert_eq!(*seen.borrow(), ListenerState::Stopping);
    }

    #[tokio::test]
    async fn a_vehicle_of_unknown_armed_state_holds_too() {
        let (fleet, _) = watch::channel(FleetSnapshot::default());
        let fleet = Arc::new(Fleet(fleet));
        let (sysid, known) = vehicle(3, Armed::Disarmed);
        let unknown = VehicleSnapshot {
            armed: Fresh::unknown(),
            ..(*known).clone()
        };
        put(&fleet, vec![(sysid, Arc::new(unknown))]);
        let guard = ArmedGuard::new(fleet, Arc::new(SystemClock));
        let (state, mut seen) = watch::channel(ListenerState::Serving);
        let hold = tokio::spawn(async move {
            hold_while_blocked(&guard, &state, Duration::from_millis(10)).await;
        });
        seen.changed().await.unwrap();
        assert_eq!(
            *seen.borrow(),
            ListenerState::HoldingForFlight(vec![Blocker {
                sysid,
                reason: BlockReason::ArmedUnknown,
            }])
        );
        hold.abort();
    }

    #[test]
    fn listener_counts_as_lost_only_after_failing_for_a_while() {
        let start = Instant::now();
        let fatal = io::Error::other("too many open files");
        let mut failures = AcceptFailures::default();
        assert!(!failures.failed(&fatal, start));
        assert!(!failures.failed(&fatal, start + LOST_AFTER / 2));
        assert!(
            !failures.failed(
                &io::Error::from(io::ErrorKind::ConnectionReset),
                start + LOST_AFTER * 2
            ),
            "one client hanging up says nothing about the listener"
        );
        assert!(failures.failed(&fatal, start + LOST_AFTER));

        failures.accepted();
        assert!(
            !failures.failed(&fatal, start + LOST_AFTER * 3),
            "a connection in between starts the count again"
        );
    }
}
