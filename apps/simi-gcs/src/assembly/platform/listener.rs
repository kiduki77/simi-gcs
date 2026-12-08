//! The main API listener, and what happens when it is lost. A GCS whose listener stopped
//! accepting still flies vehicles over its links, but no screen can reach it. It keeps retrying
//! the accept, and serves again as soon as one succeeds. While it cannot, it exits so its service
//! starts it again, unless a vehicle may be flying: then it holds (spec appendix B,
//! `ListenerLostHold`) and exits once [`ArmedGuard`] passes.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::extract::ConnectInfo;
use hyper::body::Incoming;
use hyper_util::rt::{TokioIo, TokioTimer};
use ops_api::{ArmedGuard, Blocker, GuardDecision, GuardScope, GuardSite};
use ops_link::{FIRST_HEARTBEAT_TIMEOUT, VehicleLinks};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::time::Instant;
use tower::ServiceExt;

/// How long accepts must keep failing, with no connection in between, before the listener counts
/// as lost.
pub const LOST_AFTER: Duration = Duration::from_secs(5);

/// How often a held shutdown asks the guard again. Staleness changes with time alone, so this is
/// a poll and not a wait on the fleet.
pub const HOLD_RECHECK: Duration = Duration::from_secs(1);

const RETRY_ACCEPT: Duration = Duration::from_secs(1);

/// Open connections, WebSockets included. Further clients wait in the OS backlog. A browser
/// screen opens up to six connections and its stream, so this leaves room for a station's
/// screens, the installer and a metrics collector, and bounds the sockets a flood can hold. The
/// studio-link listener allows 32 for one Studio.
pub const MAX_CONNECTIONS: usize = 128;

/// A client must send each request head within this, and a keep-alive connection that sends no
/// next request closes after it. The studio-link listener's idle timeout.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// What the main API listener is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListenerState {
    Serving,
    /// Lost, and the guard blocks shutdown for these vehicles, in sysid order.
    HoldingForFlight(Vec<Blocker>),
    /// Lost, and the links have not run for a first heartbeat window, so an empty or disarmed
    /// fleet may only mean that a flying vehicle is not heard yet.
    HoldingForLinks,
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

/// Where connections come from. A trait so a test can make accepts fail.
pub trait Accept: Send + 'static {
    type Io: AsyncRead + AsyncWrite + Send + Unpin + 'static;

    fn accept(&mut self) -> impl Future<Output = io::Result<(Self::Io, SocketAddr)>> + Send;
}

impl Accept for TcpListener {
    type Io = TcpStream;

    fn accept(&mut self) -> impl Future<Output = io::Result<(TcpStream, SocketAddr)>> + Send {
        TcpListener::accept(self)
    }
}

/// A listener that caps open connections, retries failed accepts forever, and reports in its
/// watch whether it is lost: failing for [`LOST_AFTER`] with no connection in between. The first
/// accepted connection clears that.
pub struct WatchedListener<A> {
    inner: A,
    failures: AcceptFailures,
    lost: watch::Sender<bool>,
    open: Arc<Semaphore>,
}

impl<A: Accept> WatchedListener<A> {
    pub fn new(inner: A, max_connections: usize) -> (WatchedListener<A>, watch::Receiver<bool>) {
        let (lost, seen) = watch::channel(false);
        let watched = WatchedListener {
            inner,
            failures: AcceptFailures::default(),
            lost,
            open: Arc::new(Semaphore::new(max_connections)),
        };
        (watched, seen)
    }

    /// Waits for a free connection slot, then for a connection.
    pub async fn accept(&mut self) -> (Connection<A::Io>, SocketAddr) {
        let permit = Arc::clone(&self.open)
            .acquire_owned()
            .await
            .expect("the semaphore is never closed");
        loop {
            match self.inner.accept().await {
                Ok((io, addr)) => {
                    self.failures.accepted();
                    self.lost.send_if_modified(|lost| {
                        if *lost {
                            tracing::warn!("main API listener accepts again");
                        }
                        std::mem::replace(lost, false)
                    });
                    return (
                        Connection {
                            io,
                            _permit: permit,
                        },
                        addr,
                    );
                }
                Err(error) if is_connection_error(&error) => {}
                Err(error) => {
                    if self.failures.failed(&error, Instant::now()) {
                        self.lost.send_if_modified(|lost| {
                            if !*lost {
                                tracing::error!(%error, "main API listener lost");
                            }
                            !std::mem::replace(lost, true)
                        });
                    } else {
                        tracing::warn!(%error, "main API listener accept failed");
                    }
                    tokio::time::sleep(RETRY_ACCEPT).await;
                }
            }
        }
    }
}

/// One accepted connection. Holds its share of the listener's connection cap until dropped, so a
/// WebSocket counts for as long as it is open.
pub struct Connection<Io> {
    io: Io,
    _permit: OwnedSemaphorePermit,
}

impl<Io: AsyncRead + Unpin> AsyncRead for Connection<Io> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl<Io: AsyncWrite + Unpin> AsyncWrite for Connection<Io> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

/// Serves `router` over HTTP/1.1 until `stop` resolves, then waits for the requests in flight.
/// Handlers read the peer as `ConnectInfo<SocketAddr>`. A connection that upgraded to a
/// WebSocket belongs to its handler from then on. axum's own `serve` cannot set
/// [`HEADER_READ_TIMEOUT`], so this stands in for it.
pub async fn serve<A: Accept>(
    mut listener: WatchedListener<A>,
    router: Router,
    stop: impl Future<Output = ()>,
) {
    let (shutting_down, shutdown) = watch::channel(());
    let (finished, connections) = watch::channel(());
    tokio::pin!(stop);
    loop {
        let (io, addr) = tokio::select! {
            accepted = listener.accept() => accepted,
            () = &mut stop => break,
        };
        let router = router.clone();
        let service = hyper::service::service_fn(move |mut request: hyper::Request<Incoming>| {
            request.extensions_mut().insert(ConnectInfo(addr));
            router.clone().oneshot(request)
        });
        let shutting_down = shutting_down.clone();
        let connections = connections.clone();
        tokio::spawn(async move {
            let connection = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT)
                .serve_connection(TokioIo::new(io), service)
                .with_upgrades();
            tokio::pin!(connection);
            tokio::select! {
                result = connection.as_mut() => {
                    if let Err(error) = result {
                        tracing::debug!(%error, %addr, "connection ended");
                    }
                }
                () = shutting_down.closed() => {
                    connection.as_mut().graceful_shutdown();
                    let _ = connection.await;
                }
            }
            drop(connections);
        });
    }
    drop(shutdown);
    drop(connections);
    finished.closed().await;
}

/// Whether the links have run long enough that the fleet holds every vehicle that is flying.
pub struct LinksHeard {
    /// The link manager holds the sending half, so a closed watch is a stopped manager.
    manager: watch::Receiver<VehicleLinks>,
    since: Instant,
}

impl LinksHeard {
    /// `since` is when the link manager started.
    pub fn new(manager: watch::Receiver<VehicleLinks>, since: Instant) -> LinksHeard {
        LinksHeard { manager, since }
    }

    fn settled(&self) -> bool {
        self.manager.has_changed().is_ok() && self.since.elapsed() >= FIRST_HEARTBEAT_TIMEOUT
    }
}

/// Holds shutdown while `ArmedGuard(ListenerLostHold, AllVehicles)` blocks or the links are not
/// settled, publishing the hold in `state`, and returns once neither holds, with `state` at
/// [`ListenerState::Stopping`].
async fn hold_while_blocked(
    guard: &ArmedGuard,
    links: &LinksHeard,
    state: &watch::Sender<ListenerState>,
    recheck: Duration,
) {
    let mut held = false;
    loop {
        let hold = match guard.check(GuardSite::ListenerLostHold, &GuardScope::AllVehicles) {
            GuardDecision::Blocked(blockers) => ListenerState::HoldingForFlight(blockers),
            GuardDecision::Clear if !links.settled() => ListenerState::HoldingForLinks,
            GuardDecision::Clear => {
                tracing::error!("main API listener lost; exiting so the service restarts the GCS");
                state.send_replace(ListenerState::Stopping);
                return;
            }
        };
        if !held {
            held = true;
            tracing::error!(
                ?hold,
                "main API listener lost; holding shutdown while a vehicle may be flying"
            );
        }
        state.send_if_modified(|current| {
            let changed = *current != hold;
            *current = hold;
            changed
        });
        tokio::time::sleep(recheck).await;
    }
}

/// Why [`supervise`] returned.
#[derive(Debug, PartialEq, Eq)]
pub enum Stop {
    Signal,
    ListenerLost,
}

/// Waits for `signal` or a lost listener that may stop the process. A lost listener that accepts
/// again ends its hold and the GCS serves on. A stop signal, an operator's own act, stops it even
/// during the hold, as in the old GCS.
pub async fn supervise(
    signal: impl Future<Output = ()>,
    mut lost: watch::Receiver<bool>,
    guard: &ArmedGuard,
    links: &LinksHeard,
    state: &watch::Sender<ListenerState>,
    recheck: Duration,
) -> Stop {
    tokio::pin!(signal);
    loop {
        tokio::select! {
            () = &mut signal => return Stop::Signal,
            Ok(_) = lost.wait_for(|lost| *lost) => {}
        }
        tokio::select! {
            () = &mut signal => return Stop::Signal,
            () = hold_while_blocked(guard, links, state, recheck) => return Stop::ListenerLost,
            Ok(_) = lost.wait_for(|lost| !*lost) => {
                state.send_replace(ListenerState::Serving);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use ops_api::{
        Armed, ArmedBasis, Availabilities, Availability, BlockReason, FleetSnapshot, Fresh,
        IdentityState, LinkId, LinkState, Priority, RouteSummary, Stamp, Sysid, SystemClock,
        VehicleOrigin, VehicleSnapshot, VehicleStates,
    };
    use tokio::io::DuplexStream;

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

    fn fleet(vehicles: Vec<(Sysid, Arc<VehicleSnapshot>)>) -> Arc<Fleet> {
        let fleet = Arc::new(Fleet(watch::channel(FleetSnapshot::default()).0));
        put(&fleet, vehicles);
        fleet
    }

    fn put(fleet: &Fleet, vehicles: Vec<(Sysid, Arc<VehicleSnapshot>)>) {
        fleet
            .0
            .send_replace(Arc::new(vehicles.into_iter().collect::<BTreeMap<_, _>>()));
    }

    /// Links whose manager runs and that started `ago`.
    fn links_started(ago: Duration) -> (watch::Sender<VehicleLinks>, LinksHeard) {
        let (manager, running) = watch::channel(VehicleLinks::default());
        let since = Instant::now().checked_sub(ago).unwrap();
        (manager, LinksHeard::new(running, since))
    }

    fn settled_links() -> (watch::Sender<VehicleLinks>, LinksHeard) {
        links_started(FIRST_HEARTBEAT_TIMEOUT)
    }

    const RECHECK: Duration = Duration::from_millis(10);

    #[tokio::test]
    async fn b_site_listener_lost_hold() {
        let fleet = fleet(vec![vehicle(1, Armed::Armed), vehicle(2, Armed::Disarmed)]);
        let guard = ArmedGuard::new(fleet.clone(), Arc::new(SystemClock));
        let (_manager, links) = settled_links();
        let (state, mut seen) = watch::channel(ListenerState::Serving);

        let hold =
            tokio::spawn(async move { hold_while_blocked(&guard, &links, &state, RECHECK).await });
        seen.changed().await.unwrap();
        assert_eq!(
            *seen.borrow_and_update(),
            ListenerState::HoldingForFlight(vec![Blocker {
                sysid: Sysid::new(1).unwrap(),
                reason: BlockReason::Armed,
            }]),
            "an armed vehicle holds the shutdown, and only it is named"
        );
        tokio::time::sleep(RECHECK * 5).await;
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
        let (sysid, known) = vehicle(3, Armed::Disarmed);
        let unknown = VehicleSnapshot {
            armed: Fresh::unknown(),
            ..(*known).clone()
        };
        let guard = ArmedGuard::new(
            fleet(vec![(sysid, Arc::new(unknown))]),
            Arc::new(SystemClock),
        );
        let (_manager, links) = settled_links();
        let (state, mut seen) = watch::channel(ListenerState::Serving);
        let hold =
            tokio::spawn(async move { hold_while_blocked(&guard, &links, &state, RECHECK).await });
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

    #[tokio::test]
    async fn an_empty_fleet_holds_until_the_links_had_a_first_heartbeat_window() {
        let guard = ArmedGuard::new(fleet(Vec::new()), Arc::new(SystemClock));
        let (_manager, links) = links_started(FIRST_HEARTBEAT_TIMEOUT - Duration::from_millis(300));
        let (state, mut seen) = watch::channel(ListenerState::Serving);
        let hold =
            tokio::spawn(async move { hold_while_blocked(&guard, &links, &state, RECHECK).await });
        seen.changed().await.unwrap();
        assert_eq!(
            *seen.borrow(),
            ListenerState::HoldingForLinks,
            "right after a start, no vehicle heard does not mean none flies"
        );
        tokio::time::timeout(Duration::from_secs(5), hold)
            .await
            .expect("the hold ends once the window has passed")
            .unwrap();
        assert_eq!(*seen.borrow(), ListenerState::Stopping);
    }

    #[tokio::test]
    async fn a_stopped_link_manager_holds() {
        let guard = ArmedGuard::new(fleet(Vec::new()), Arc::new(SystemClock));
        let (manager, links) = settled_links();
        drop(manager);
        let (state, mut seen) = watch::channel(ListenerState::Serving);
        let hold =
            tokio::spawn(async move { hold_while_blocked(&guard, &links, &state, RECHECK).await });
        seen.changed().await.unwrap();
        assert_eq!(*seen.borrow(), ListenerState::HoldingForLinks);
        tokio::time::sleep(RECHECK * 5).await;
        assert!(!hold.is_finished());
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

    /// Fails every accept while `failing` is set. Otherwise hands out `clients` in-memory
    /// connections, then waits.
    struct Flaky {
        failing: watch::Receiver<bool>,
        clients: usize,
    }

    impl Accept for Flaky {
        type Io = DuplexStream;

        async fn accept(&mut self) -> io::Result<(DuplexStream, SocketAddr)> {
            loop {
                if *self.failing.borrow_and_update() {
                    return Err(io::Error::other("too many open files"));
                }
                if self.clients > 0 {
                    self.clients -= 1;
                    let (io, _client) = tokio::io::duplex(64);
                    return Ok((io, SocketAddr::from(([127, 0, 0, 1], 9))));
                }
                if self.failing.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_api_serves_again_after_an_accept_error_burst_during_a_hold() {
        let (failing_now, failing) = watch::channel(true);
        let (mut listener, lost) = WatchedListener::new(
            Flaky {
                failing,
                clients: 1,
            },
            MAX_CONNECTIONS,
        );
        let accepts = tokio::spawn(async move {
            loop {
                let _connection = listener.accept().await;
            }
        });

        let fleet = fleet(vec![vehicle(1, Armed::Armed)]);
        let guard = ArmedGuard::new(fleet.clone(), Arc::new(SystemClock));
        let (_manager, links) = settled_links();
        let (state, mut seen) = watch::channel(ListenerState::Serving);
        let supervisor = tokio::spawn(async move {
            supervise(
                std::future::pending(),
                lost,
                &guard,
                &links,
                &state,
                RECHECK,
            )
            .await
        });

        seen.wait_for(|state| matches!(state, ListenerState::HoldingForFlight(_)))
            .await
            .unwrap();
        failing_now.send_replace(false);
        seen.wait_for(|state| *state == ListenerState::Serving)
            .await
            .expect("an accepted connection ends the hold");
        tokio::time::sleep(LOST_AFTER * 3).await;
        assert_eq!(*seen.borrow(), ListenerState::Serving);
        assert!(!supervisor.is_finished(), "the GCS serves on");

        failing_now.send_replace(true);
        seen.wait_for(|state| matches!(state, ListenerState::HoldingForFlight(_)))
            .await
            .expect("a second loss holds again");
        put(&fleet, vec![vehicle(1, Armed::Disarmed)]);
        assert_eq!(supervisor.await.unwrap(), Stop::ListenerLost);
        assert_eq!(*seen.borrow(), ListenerState::Stopping);
        accepts.abort();
    }

    #[tokio::test]
    async fn the_connection_cap_holds_further_clients_until_one_closes() {
        let (_failing_now, failing) = watch::channel(false);
        let (mut listener, _lost) = WatchedListener::new(
            Flaky {
                failing,
                clients: 10,
            },
            2,
        );
        let first = listener.accept().await;
        let _second = listener.accept().await;
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "a third client waits"
        );
        drop(first);
        tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("a closed connection frees its slot");
    }
}
