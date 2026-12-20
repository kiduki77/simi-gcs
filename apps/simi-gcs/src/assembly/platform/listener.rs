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
use std::task::{Context, Poll, ready};
use std::time::Duration;

use axum::Router;
use axum::extract::ConnectInfo;
use hyper::body::Incoming;
use hyper_util::rt::{TokioIo, TokioTimer};
use ops_api::{ArmedGuard, Blocker, GuardDecision, GuardScope, GuardSite};
use ops_link::{FIRST_HEARTBEAT_TIMEOUT, VehicleLinks};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, ReadBuf};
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

/// After a stop, how long both listeners wait for connections whose handler has returned (idle,
/// or still writing a response body) before they drop them. A running handler is never cut.
pub const DRAIN_DEADLINE: Duration = Duration::from_secs(5);

/// After a stop, a request body that delivers no frame for this long, counted from the later of
/// the stop and its last frame, ends with an error.
pub const UPLOAD_STALL_AFTER_STOP: Duration = Duration::from_secs(10);

/// After a connection closes, how long the main listener still reads and discards what the client
/// sends, until the client closes too.
pub const LINGER: Duration = Duration::from_secs(5);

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

/// Serves `router` over HTTP/1.1 until `stop` resolves, then drains the connections (see
/// [`Connections`]). Handlers read the peer as `ConnectInfo<SocketAddr>`. A connection that
/// upgraded to a WebSocket belongs to its handler from then on. axum's own `serve` cannot set
/// [`HEADER_READ_TIMEOUT`], so this stands in for it.
pub async fn serve<A: Accept>(
    mut listener: WatchedListener<A>,
    router: Router,
    stop: impl Future<Output = ()>,
) {
    let connections = Connections::new();
    tokio::pin!(stop);
    loop {
        let (io, addr) = tokio::select! {
            accepted = listener.accept() => accepted,
            () = &mut stop => break,
        };
        connections.spawn(Lingering(Some(io)), addr, router.clone());
    }
    connections.drain().await;
}

/// A connection that, once dropped, still reads and discards for up to [`LINGER`]. A handler may
/// refuse a request before it reads the body, and a socket closed with bytes still unread is
/// reset, so a client that sends its whole body before it reads would lose the refusal.
struct Lingering<Io: AsyncRead + AsyncWrite + Send + Unpin + 'static>(Option<Io>);

impl<Io: AsyncRead + AsyncWrite + Send + Unpin + 'static> Lingering<Io> {
    fn io(&mut self) -> Pin<&mut Io> {
        Pin::new(self.0.as_mut().expect("present until dropped"))
    }
}

impl<Io: AsyncRead + AsyncWrite + Send + Unpin + 'static> Drop for Lingering<Io> {
    fn drop(&mut self) {
        let (Some(mut io), Ok(runtime)) = (self.0.take(), tokio::runtime::Handle::try_current())
        else {
            return;
        };
        runtime.spawn(async move {
            let _ = io.shutdown().await;
            let mut sink = vec![0; 16 * 1024];
            let _ = tokio::time::timeout(LINGER, async {
                while matches!(io.read(&mut sink).await, Ok(1..)) {}
            })
            .await;
        });
    }
}

impl<Io: AsyncRead + AsyncWrite + Send + Unpin + 'static> AsyncRead for Lingering<Io> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.get_mut().io().poll_read(cx, buf)
    }
}

impl<Io: AsyncRead + AsyncWrite + Send + Unpin + 'static> AsyncWrite for Lingering<Io> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut().io().poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().io().poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().io().poll_shutdown(cx)
    }
}

/// Where a listener's connections are in a stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Serving,
    /// Stopped at this instant; connections finish their current request and close.
    Draining(Instant),
    /// [`DRAIN_DEADLINE`] passed: a connection whose handler has returned is dropped.
    Forced(Instant),
}

impl Phase {
    fn stopped_at(self) -> Option<Instant> {
        match self {
            Phase::Serving => None,
            Phase::Draining(at) | Phase::Forced(at) => Some(at),
        }
    }
}

/// The open connections of one listener, served over HTTP/1.1, and how they end at a stop. The
/// drain never cuts a running request handler. It drops a connection whose handler has returned
/// (idle, or still writing a response body) once [`DRAIN_DEADLINE`] has passed since the stop, or
/// since its handler returned when that was later.
pub(crate) struct Connections {
    phase: watch::Sender<Phase>,
    open: watch::Sender<()>,
}

impl Connections {
    pub(crate) fn new() -> Connections {
        Connections {
            phase: watch::channel(Phase::Serving).0,
            open: watch::channel(()).0,
        }
    }

    /// Serves `io` on its own task until it closes or the drain drops it. Handlers read `peer` as
    /// `ConnectInfo<P>`.
    pub(crate) fn spawn<Io, P>(&self, io: Io, peer: P, router: Router)
    where
        Io: AsyncRead + AsyncWrite + Send + Unpin + 'static,
        P: Clone + Send + Sync + 'static,
    {
        let phase = self.phase.subscribe();
        let open = self.open.subscribe();
        let (handling, handled) = watch::channel(false);
        let bodies = phase.clone();
        let service = hyper::service::service_fn(move |request: hyper::Request<Incoming>| {
            let mut request =
                request.map(|body| axum::body::Body::new(StallGuard::new(body, bodies.clone())));
            request.extensions_mut().insert(ConnectInfo(peer.clone()));
            handling.send_replace(true);
            let handling = handling.clone();
            let response = router.clone().oneshot(request);
            async move {
                let response = response.await;
                handling.send_replace(false);
                response
            }
        });
        tokio::spawn(async move {
            let connection = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT)
                .serve_connection(TokioIo::new(io), service)
                .with_upgrades();
            if let Err(error) = drive(connection, phase, handled).await {
                tracing::debug!(%error, "connection ended");
            }
            drop(open);
        });
    }

    /// Stops the connections: each closes after its current request, those still open after
    /// [`DRAIN_DEADLINE`] are dropped as described on [`Connections`]. Returns once every
    /// connection task has ended.
    pub(crate) async fn drain(self) {
        let Connections { phase, open } = self;
        let stopped = Instant::now();
        phase.send_replace(Phase::Draining(stopped));
        if tokio::time::timeout_at(stopped + DRAIN_DEADLINE, open.closed())
            .await
            .is_err()
        {
            phase.send_replace(Phase::Forced(stopped));
            open.closed().await;
        }
    }
}

/// Runs one connection through the stop phases. `handled` is `true` while a request handler
/// runs. `Ok` when the connection was dropped by the drain.
async fn drive<Io, S>(
    connection: hyper::server::conn::http1::UpgradeableConnection<Io, S>,
    mut phase: watch::Receiver<Phase>,
    mut handled: watch::Receiver<bool>,
) -> hyper::Result<()>
where
    Io: hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
    S: hyper::service::HttpService<Incoming>,
    S::ResBody: hyper::body::Body + Send + 'static,
    <S::ResBody as hyper::body::Body>::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    tokio::pin!(connection);
    tokio::select! {
        result = connection.as_mut() => return result,
        _ = phase.wait_for(|phase| *phase != Phase::Serving) => {}
    }
    connection.as_mut().graceful_shutdown();
    tokio::select! {
        result = connection.as_mut() => return result,
        _ = phase.wait_for(|phase| matches!(phase, Phase::Forced(_))) => {}
    }
    if *handled.borrow_and_update() {
        tokio::select! {
            result = connection.as_mut() => return result,
            _ = handled.wait_for(|handling| !*handling) => {}
        }
        if let Ok(result) = tokio::time::timeout(DRAIN_DEADLINE, connection.as_mut()).await {
            return result;
        }
    }
    Ok(())
}

/// A request body that, after a stop, ends with an error once it delivers no frame for
/// [`UPLOAD_STALL_AFTER_STOP`], counted from the later of the stop and its last frame. Before a
/// stop it is the inner body unchanged.
struct StallGuard<B> {
    inner: B,
    last_frame: Instant,
    stopped: Pin<Box<dyn Future<Output = Instant> + Send>>,
    stall: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<B> StallGuard<B> {
    fn new(inner: B, mut phase: watch::Receiver<Phase>) -> StallGuard<B> {
        StallGuard {
            inner,
            last_frame: Instant::now(),
            stopped: Box::pin(async move {
                let stopped = match phase.wait_for(|phase| phase.stopped_at().is_some()).await {
                    Ok(phase) => phase.stopped_at(),
                    Err(_) => None,
                };
                match stopped {
                    Some(at) => at,
                    None => std::future::pending().await,
                }
            }),
            stall: None,
        }
    }
}

impl<B> hyper::body::Body for StallGuard<B>
where
    B: hyper::body::Body + Unpin,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    type Data = B::Data;
    type Error = Box<dyn std::error::Error + Send + Sync>;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<B::Data>, Self::Error>>> {
        let this = self.get_mut();
        if let Poll::Ready(frame) = Pin::new(&mut this.inner).poll_frame(cx) {
            this.last_frame = Instant::now();
            if let Some(stall) = &mut this.stall {
                stall
                    .as_mut()
                    .reset(this.last_frame + UPLOAD_STALL_AFTER_STOP);
            }
            return Poll::Ready(frame.map(|frame| frame.map_err(Into::into)));
        }
        if this.stall.is_none()
            && let Poll::Ready(stopped) = this.stopped.as_mut().poll(cx)
        {
            let from = stopped.max(this.last_frame);
            this.stall = Some(Box::pin(tokio::time::sleep_until(
                from + UPLOAD_STALL_AFTER_STOP,
            )));
        }
        match &mut this.stall {
            Some(stall) => {
                ready!(stall.as_mut().poll(cx));
                Poll::Ready(Some(Err(
                    "the request body sent nothing after the server stopped".into(),
                )))
            }
            None => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.inner.size_hint()
    }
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

    pub(crate) fn settled(&self) -> bool {
        self.manager.has_changed().is_ok() && self.since.elapsed() >= FIRST_HEARTBEAT_TIMEOUT
    }

    /// How long until [`LinksHeard::settled`] can turn true.
    pub(crate) fn settles_in(&self) -> Duration {
        FIRST_HEARTBEAT_TIMEOUT.saturating_sub(self.since.elapsed())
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
    use tokio::sync::{mpsc, oneshot};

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

    /// One scheduling tick on the paused clock: the margin a deadline may take to land.
    const TICK: Duration = Duration::from_millis(10);

    /// A response body larger than any in-memory pipe the tests open.
    const LARGE_BODY: usize = 1 << 20;

    /// Hands out in-memory connections the test dials, so the test keeps each client end.
    struct Dialed(mpsc::UnboundedReceiver<DuplexStream>);

    impl Accept for Dialed {
        type Io = DuplexStream;

        async fn accept(&mut self) -> io::Result<(DuplexStream, SocketAddr)> {
            match self.0.recv().await {
                Some(io) => Ok((io, SocketAddr::from(([127, 0, 0, 1], 9)))),
                None => std::future::pending().await,
            }
        }
    }

    /// `serve` over [`Dialed`] connections until [`InMemory::stop`].
    struct InMemory {
        dial: mpsc::UnboundedSender<DuplexStream>,
        stop: Option<oneshot::Sender<()>>,
        serve: tokio::task::JoinHandle<()>,
    }

    impl InMemory {
        fn start(router: Router) -> InMemory {
            let (dial, dialed) = mpsc::unbounded_channel();
            let (stop, stopped) = oneshot::channel::<()>();
            let (listener, _lost) = WatchedListener::new(Dialed(dialed), MAX_CONNECTIONS);
            let serve = tokio::spawn(serve(listener, router, async move {
                let _ = stopped.await;
            }));
            InMemory {
                dial,
                stop: Some(stop),
                serve,
            }
        }

        /// A new client connection whose pipe holds `capacity` bytes each way.
        fn connect(&self, capacity: usize) -> DuplexStream {
            let (server, client) = tokio::io::duplex(capacity);
            self.dial.send(server).unwrap();
            client
        }

        /// Fires the stop and answers when it fired.
        fn stop(&mut self) -> Instant {
            self.stop.take().unwrap().send(()).unwrap();
            Instant::now()
        }
    }

    /// The response head, `None` when the connection ended before a whole head came.
    async fn response_head(client: &mut DuplexStream) -> Option<String> {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            match client.read(&mut byte).await {
                Ok(1) => head.push(byte[0]),
                _ => return None,
            }
        }
        Some(String::from_utf8(head).unwrap())
    }

    /// Everything the connection still delivers until it ends.
    async fn rest_of(client: &mut DuplexStream) -> Vec<u8> {
        let mut bytes = Vec::new();
        let _ = client.read_to_end(&mut bytes).await;
        bytes
    }

    /// `GET /work` tells `entered` it started, works for `work` on the tokio clock, then answers
    /// `answer`.
    fn working(entered: mpsc::UnboundedSender<()>, work: Duration, answer: Vec<u8>) -> Router {
        Router::new().route(
            "/work",
            axum::routing::get(move || {
                let entered = entered.clone();
                let answer = answer.clone();
                async move {
                    entered.send(()).unwrap();
                    tokio::time::sleep(work).await;
                    answer
                }
            }),
        )
    }

    /// A client that sends its whole body before it reads still gets a refusal the handler gave
    /// before it read the body.
    #[tokio::test]
    async fn a_refusal_before_the_body_reaches_a_client_still_sending() {
        let router = Router::new().route(
            "/upload",
            axum::routing::post(|| async { (axum::http::StatusCode::CONFLICT, "busy") }),
        );
        let server = InMemory::start(router);
        let mut client = server.connect(64 * 1024);
        let body = vec![b'x'; LARGE_BODY];
        let head = format!(
            "POST /upload HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n",
            body.len()
        );
        client.write_all(head.as_bytes()).await.unwrap();
        client
            .write_all(&body)
            .await
            .expect("the server reads what it was sent");
        let head = response_head(&mut client).await.expect("a response");
        assert!(head.starts_with("HTTP/1.1 409"), "{head}");
        assert_eq!(rest_of(&mut client).await, b"busy");
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_that_ends_within_the_deadline_completes() {
        let (entered, mut started) = mpsc::unbounded_channel();
        let work = DRAIN_DEADLINE - Duration::from_secs(2);
        let mut server = InMemory::start(working(entered, work, b"done".to_vec()));
        let mut client = server.connect(64 * 1024);
        client
            .write_all(b"GET /work HTTP/1.1\r\nHost: gcs\r\n\r\n")
            .await
            .unwrap();
        started.recv().await.unwrap();

        let stopped = server.stop();
        let head = response_head(&mut client)
            .await
            .expect("a handler that ends within the deadline answers");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(
            head.to_ascii_lowercase().contains("content-length: 4\r\n"),
            "{head}"
        );
        assert_eq!(
            rest_of(&mut client).await,
            b"done",
            "the whole body is written"
        );
        assert!(stopped.elapsed() >= work, "the work ran after the stop");
        tokio::time::timeout_at(stopped + DRAIN_DEADLINE + TICK, &mut server.serve)
            .await
            .expect("serve returns once the request completed")
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_still_open_after_the_drain_deadline_is_dropped() {
        let router = Router::new()
            .route("/small", axum::routing::get(|| async { "ok" }))
            .route(
                "/large",
                axum::routing::get(|| async { vec![b'x'; LARGE_BODY] }),
            );
        let mut server = InMemory::start(router);

        let mut idle = server.connect(64 * 1024);
        idle.write_all(b"GET /small HTTP/1.1\r\nHost: gcs\r\n\r\n")
            .await
            .unwrap();
        let head = response_head(&mut idle).await.unwrap();
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let mut body = [0u8; 2];
        idle.read_exact(&mut body).await.unwrap();
        assert_eq!(&body, b"ok", "the keep-alive connection is idle now");

        let mut stalled = server.connect(1024);
        stalled
            .write_all(b"GET /large HTTP/1.1\r\nHost: gcs\r\n\r\n")
            .await
            .unwrap();
        let head = response_head(&mut stalled)
            .await
            .expect("the handler returned its head");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");

        let stopped = server.stop();
        tokio::time::timeout_at(stopped + DRAIN_DEADLINE + TICK, &mut server.serve)
            .await
            .expect(
                "serve returns within DRAIN_DEADLINE of the stop although a client stopped \
                 reading its body",
            )
            .unwrap();
        let delivered = rest_of(&mut stalled).await;
        assert!(
            delivered.len() < LARGE_BODY,
            "the stalled body was cut, not finished: {} bytes",
            delivered.len()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_running_handler_is_never_cut_by_the_deadline() {
        let (entered, mut started) = mpsc::unbounded_channel();
        let work = Duration::from_secs(12);
        let mut server = InMemory::start(working(entered, work, vec![b'x'; LARGE_BODY]));
        let mut client = server.connect(1024);
        client
            .write_all(b"GET /work HTTP/1.1\r\nHost: gcs\r\n\r\n")
            .await
            .unwrap();
        started.recv().await.unwrap();

        let stopped = server.stop();
        let head = response_head(&mut client)
            .await
            .expect("the running handler's connection is not cut");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let answered = Instant::now();
        assert!(
            answered.duration_since(stopped) >= DRAIN_DEADLINE,
            "the handler ran past the deadline and still answered"
        );

        tokio::time::timeout_at(answered + DRAIN_DEADLINE + TICK, &mut server.serve)
            .await
            .expect(
                "after the handler answered, its body gets one more DRAIN_DEADLINE, then serve \
                 returns",
            )
            .unwrap();
        let delivered = rest_of(&mut client).await;
        assert!(
            delivered.len() < LARGE_BODY,
            "the body nobody read was dropped: {} bytes",
            delivered.len()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_body_that_stalls_after_stop_errors() {
        let (entered, mut started) = mpsc::unbounded_channel::<()>();
        let (read, mut body_read) = mpsc::unbounded_channel::<Result<usize, String>>();
        let router = Router::new().route(
            "/upload",
            axum::routing::post(move |body: axum::body::Body| {
                let entered = entered.clone();
                let read = read.clone();
                async move {
                    entered.send(()).unwrap();
                    let result = axum::body::to_bytes(body, usize::MAX)
                        .await
                        .map(|bytes| bytes.len())
                        .map_err(|error| error.to_string());
                    let status = if result.is_ok() {
                        axum::http::StatusCode::OK
                    } else {
                        axum::http::StatusCode::BAD_REQUEST
                    };
                    read.send(result).unwrap();
                    status
                }
            }),
        );
        let mut server = InMemory::start(router);
        let mut client = server.connect(64 * 1024);
        client
            .write_all(b"POST /upload HTTP/1.1\r\nHost: gcs\r\nContent-Length: 100\r\n\r\n")
            .await
            .unwrap();
        client.write_all(&[b'y'; 10]).await.unwrap();
        started.recv().await.unwrap();

        assert!(
            tokio::time::timeout(UPLOAD_STALL_AFTER_STOP * 2, body_read.recv())
                .await
                .is_err(),
            "before a stop a silent body is left alone"
        );

        let stopped = server.stop();
        tokio::time::sleep(Duration::from_secs(3)).await;
        client.write_all(&[b'y'; 10]).await.unwrap();
        let last_frame = Instant::now();
        assert!(last_frame > stopped);
        assert!(
            tokio::time::timeout_at(
                last_frame + UPLOAD_STALL_AFTER_STOP - TICK,
                body_read.recv()
            )
            .await
            .is_err(),
            "the stall counts from the later of the stop and the last frame"
        );
        let result = tokio::time::timeout_at(
            last_frame + UPLOAD_STALL_AFTER_STOP + TICK,
            body_read.recv(),
        )
        .await
        .expect("a body silent for UPLOAD_STALL_AFTER_STOP after the stop ends")
        .expect("the handler ran to its own end");
        assert!(
            result.is_err(),
            "the silent body ends with an error, not as data: {result:?}"
        );
        drop(client);
        server.serve.abort();
    }
}
