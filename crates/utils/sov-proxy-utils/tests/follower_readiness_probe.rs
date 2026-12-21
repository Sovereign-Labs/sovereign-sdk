//! Integration tests for the readiness probes that gate the advertised
//! cluster view.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use sov_proxy_utils::{ClusterInfo, ClusterUpdateNotifier};
use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

mod common;
use common::{insert_node, set_leader, setup, start_discovery, wait_for_change};

const READY_NODE: &str = "ready_node";
const LATE_READY_NODE: &str = "late_ready_node";
const LEADER_NODE: &str = "leader_node";

/// Records every advertised cluster update so a test can assert on the
/// sequence of advertised views.
///
/// The companion [`Sender`] implements [`ClusterUpdateNotifier`] and pushes
/// updates into an mpsc channel; this struct owns the receiver and exposes
/// helpers for draining it.
struct ClusterUpdateRecorder {
    rx: UnboundedReceiver<ClusterInfo>,
}

impl ClusterUpdateRecorder {
    fn new() -> (Box<dyn ClusterUpdateNotifier>, Self) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Box::new(Sender { tx }), Self { rx })
    }

    async fn next(&mut self) -> ClusterInfo {
        tokio::time::timeout(Duration::from_secs(10), self.rx.recv())
            .await
            .expect("Timed out waiting for an advertised cluster update")
            .expect("Notifier channel closed")
    }

    async fn wait_until(&mut self, matches: impl Fn(&ClusterInfo) -> bool) -> ClusterInfo {
        loop {
            let info = self.next().await;
            if matches(&info) {
                return info;
            }
        }
    }

    async fn wait_until_has_follower(&mut self, node_id: &str) -> ClusterInfo {
        self.wait_until(|info| info.has_follower(node_id)).await
    }
}

struct Sender {
    tx: UnboundedSender<ClusterInfo>,
}

#[async_trait]
impl ClusterUpdateNotifier for Sender {
    async fn on_cluster_update(&mut self, cluster_info: &ClusterInfo) -> anyhow::Result<()> {
        let _ = self.tx.send(cluster_info.clone());
        Ok(())
    }
}

/// A tiny axum server whose `/sequencer/ready` route returns the currently configured status code.
struct ReadyEndpoint {
    address: SocketAddr,
    handle: JoinHandle<()>,
    status: Arc<AtomicU16>,
    /// Number of upcoming requests that will never be answered.
    stalled_requests: Arc<AtomicUsize>,
    /// Number of requests received so far, stalled ones included.
    requests: watch::Sender<usize>,
}

impl ReadyEndpoint {
    async fn start(status: StatusCode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Failed to bind ready endpoint");
        Self::serve(listener, status)
    }

    fn serve(listener: TcpListener, status: StatusCode) -> Self {
        let status = Arc::new(AtomicU16::new(status.as_u16()));
        let status_for_handler = status.clone();
        let stalled_requests = Arc::new(AtomicUsize::new(0));
        let stalled_for_handler = stalled_requests.clone();
        let (requests, _) = watch::channel(0);
        let requests_for_handler = requests.clone();
        let app = Router::new().route(
            "/sequencer/ready",
            get(move || {
                let status_for_handler = status_for_handler.clone();
                let stalled_for_handler = stalled_for_handler.clone();
                requests_for_handler.send_modify(|count| *count += 1);
                async move {
                    let stall = stalled_for_handler
                        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                        .is_ok();
                    if stall {
                        std::future::pending::<()>().await;
                    }
                    StatusCode::from_u16(status_for_handler.load(Ordering::SeqCst))
                        .expect("Status stored in AtomicU16 must be a valid HTTP status code")
                }
            }),
        );
        let address = listener.local_addr().expect("local_addr failed");
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            address,
            handle,
            status,
            stalled_requests,
            requests,
        }
    }

    /// Leaves the next `count` requests unanswered, so their probes time out.
    fn stall_requests(&self, count: usize) {
        self.stalled_requests.store(count, Ordering::SeqCst);
    }

    /// Waits until `count` more requests have been received.
    async fn wait_for_requests(&self, count: usize) {
        let mut requests = self.requests.subscribe();
        let target = *requests.borrow() + count;
        tokio::time::timeout(
            Duration::from_secs(10),
            requests.wait_for(|received| *received >= target),
        )
        .await
        .expect("Timed out waiting for the endpoint to be probed")
        .expect("Ready endpoint was dropped");
    }

    fn address(&self) -> SocketAddr {
        self.address
    }

    fn set_status(&self, status: StatusCode) {
        self.status.store(status.as_u16(), Ordering::SeqCst);
    }
}

impl Drop for ReadyEndpoint {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// A follower whose `/sequencer/ready` endpoint returns a non-success status
/// is filtered out of the advertised cluster, while still appearing in the
/// raw watch channel.
#[tokio::test(flavor = "multi_thread")]
async fn not_ready_follower_is_excluded_from_advertised_cluster() {
    let Some((_container, connection_string, writer)) = setup().await else {
        return; // Docker unavailable — skip.
    };

    let ready_endpoint = ReadyEndpoint::start(StatusCode::OK).await;
    let late_ready_endpoint = ReadyEndpoint::start(StatusCode::SERVICE_UNAVAILABLE).await;

    let (notifier, mut recorder) = ClusterUpdateRecorder::new();

    // Short poll interval keeps the test fast; the readiness probe runs as
    // part of each poll cycle.
    let mut task = start_discovery(
        &connection_string,
        Duration::from_millis(500),
        Some(notifier),
    )
    .await;

    insert_node(&writer, READY_NODE, &ready_endpoint.address().to_string()).await;
    insert_node(
        &writer,
        LATE_READY_NODE,
        &late_ready_endpoint.address().to_string(),
    )
    .await;

    // Wait for the raw watch channel to publish a snapshot that includes both
    // followers, confirming both have been registered in the DB before we
    // assert on how the readiness probe filters the advertised view.
    loop {
        wait_for_change(&mut task).await;
        let info = task.receiver.borrow_and_update().clone();
        if info.has_follower(READY_NODE) && info.has_follower(LATE_READY_NODE) {
            break;
        }
    }

    // Drain advertised updates until the ready follower has been observed.
    // The discovery task may emit an intermediate snapshot before both nodes
    // are visible; in steady state the not-ready node is always filtered.
    let advertised = recorder.wait_until_has_follower(READY_NODE).await;

    assert!(
        advertised.has_follower(READY_NODE),
        "ready follower should be advertised"
    );
    assert!(
        !advertised.has_follower(LATE_READY_NODE),
        "follower returning 503 from /sequencer/ready must be excluded from the advertised cluster"
    );

    late_ready_endpoint.set_status(StatusCode::OK);
    let advertised = recorder.wait_until_has_follower(LATE_READY_NODE).await;

    assert!(
        advertised.has_follower(READY_NODE) && advertised.has_follower(LATE_READY_NODE),
        "after the previously not-ready follower starts returning 200, both followers should be advertised"
    );

    task.abort();
}

/// The leader only has to answer its probe: a leader whose `/sequencer/ready`
/// endpoint reports not-ready is still advertised as the cluster leader,
/// unlike followers which must report ready.
#[tokio::test(flavor = "multi_thread")]
async fn not_ready_leader_is_still_advertised() {
    let Some((_container, connection_string, writer)) = setup().await else {
        return; // Docker unavailable — skip.
    };

    // The leader reports not-ready for the entire test; the follower is the
    // ready positive control that proves a readiness probe cycle ran.
    let leader_endpoint = ReadyEndpoint::start(StatusCode::SERVICE_UNAVAILABLE).await;
    let follower_endpoint = ReadyEndpoint::start(StatusCode::OK).await;

    let (notifier, mut recorder) = ClusterUpdateRecorder::new();

    let task = start_discovery(
        &connection_string,
        Duration::from_millis(500),
        Some(notifier),
    )
    .await;

    // Register and elect the leader *before* inserting the follower so that any
    // poll which observes the follower also observes the already-committed
    // leader row: the snapshot we assert on is guaranteed to carry the leader.
    insert_node(&writer, LEADER_NODE, &leader_endpoint.address().to_string()).await;
    set_leader(&writer, LEADER_NODE).await;
    insert_node(
        &writer,
        READY_NODE,
        &follower_endpoint.address().to_string(),
    )
    .await;

    // Wait for the ready follower to appear, confirming the probe cycle ran.
    let advertised = recorder.wait_until_has_follower(READY_NODE).await;

    assert!(
        advertised.has_leader(LEADER_NODE),
        "leader returning 503 from /sequencer/ready must still be advertised as leader"
    );

    task.abort();
}

/// The database names the last leader for as long as no other node takes over.
/// A leader that refuses connections is withheld from the advertised cluster,
/// and advertised again once it answers, even before it reports ready.
#[tokio::test(flavor = "multi_thread")]
async fn unreachable_leader_is_withheld_until_it_answers() {
    let Some((_container, connection_string, writer)) = setup().await else {
        return; // Docker unavailable — skip.
    };

    // A socket that is bound but not listening refuses connections, while
    // keeping its port owned until the leader starts answering on it.
    let leader_socket = TcpSocket::new_v4().unwrap();
    leader_socket
        .bind("127.0.0.1:0".parse().unwrap())
        .expect("Failed to bind leader socket");
    let leader_address = leader_socket.local_addr().unwrap();
    let follower_endpoint = ReadyEndpoint::start(StatusCode::OK).await;

    let (notifier, mut recorder) = ClusterUpdateRecorder::new();

    let mut task = start_discovery(
        &connection_string,
        Duration::from_millis(500),
        Some(notifier),
    )
    .await;

    // The leader is committed before the follower, so any poll that observes
    // the follower also observes the leader.
    insert_node(&writer, LEADER_NODE, &leader_address.to_string()).await;
    set_leader(&writer, LEADER_NODE).await;
    insert_node(
        &writer,
        READY_NODE,
        &follower_endpoint.address().to_string(),
    )
    .await;

    let advertised = recorder.wait_until_has_follower(READY_NODE).await;
    assert!(
        advertised.leader.is_none(),
        "leader refusing connections must not be advertised, got {:?}",
        advertised.leader
    );

    // The raw view still reports what the database says.
    loop {
        let info = task.receiver.borrow_and_update().clone();
        if info.has_follower(READY_NODE) {
            assert!(
                info.has_leader(LEADER_NODE),
                "the raw cluster info must keep the database's leader"
            );
            break;
        }
        wait_for_change(&mut task).await;
    }

    let leader_listener = leader_socket
        .listen(1024)
        .expect("Failed to listen on leader socket");
    let _leader_endpoint = ReadyEndpoint::serve(leader_listener, StatusCode::SERVICE_UNAVAILABLE);
    let advertised = recorder
        .wait_until(|info| info.has_leader(LEADER_NODE))
        .await;
    assert!(
        advertised.has_follower(READY_NODE),
        "the follower should stay advertised when the leader returns"
    );

    task.abort();
}

/// A leader whose socket accepts connections but closes them without sending
/// an HTTP response has not answered. It is withheld for as long as that
/// lasts, and advertised once it returns a response, even a not-ready one.
#[tokio::test(flavor = "multi_thread")]
async fn leader_closing_connections_without_response_is_withheld() {
    let Some((_container, connection_string, writer)) = setup().await else {
        return; // Docker unavailable — skip.
    };

    let leader_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("Failed to bind leader listener");
    let leader_address = leader_listener.local_addr().unwrap();
    let (closed_connections, mut closed_connections_rx) = watch::channel(0usize);
    let (stop_closing, mut stopped) = oneshot::channel::<()>();
    // Hands the listener back once stopped, so the leader can start answering
    // on the same address.
    let closing = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stopped => return leader_listener,
                accepted = leader_listener.accept() => {
                    // Dropping the stream closes it before any response.
                    drop(accepted.expect("Failed to accept a connection"));
                    closed_connections.send_modify(|count| *count += 1);
                }
            }
        }
    });
    let follower_endpoint = ReadyEndpoint::start(StatusCode::OK).await;

    let (notifier, mut recorder) = ClusterUpdateRecorder::new();

    let task = start_discovery(
        &connection_string,
        Duration::from_millis(500),
        Some(notifier),
    )
    .await;

    // The leader is committed before the follower, so any poll that observes
    // the follower also observes the leader.
    insert_node(&writer, LEADER_NODE, &leader_address.to_string()).await;
    set_leader(&writer, LEADER_NODE).await;
    insert_node(
        &writer,
        READY_NODE,
        &follower_endpoint.address().to_string(),
    )
    .await;

    let advertised = recorder.wait_until_has_follower(READY_NODE).await;
    assert_eq!(
        advertised.leader, None,
        "a leader that closes connections without responding must not be advertised"
    );

    // A poll makes two attempts and polls run one at a time, so four more
    // connections prove that a later poll has completed: it must not have
    // advertised the leader.
    let target = *closed_connections_rx.borrow() + 4;
    tokio::time::timeout(
        Duration::from_secs(10),
        closed_connections_rx.wait_for(|closed| *closed >= target),
    )
    .await
    .expect("Timed out waiting for the leader to be probed")
    .expect("The closing task stopped");
    assert_eq!(
        recorder.rx.try_recv().unwrap_err(),
        TryRecvError::Empty,
        "a withheld leader must stay withheld until it returns an HTTP response"
    );

    stop_closing.send(()).expect("The closing task stopped");
    let leader_listener = closing.await.expect("The closing task panicked");
    let _leader_endpoint = ReadyEndpoint::serve(leader_listener, StatusCode::SERVICE_UNAVAILABLE);
    recorder
        .wait_until(|info| info.has_leader(LEADER_NODE))
        .await;

    task.abort();
}

/// A leader that accepts connections but stops answering is withheld, but only
/// once consecutive probes time out: a single slow response does not evict it.
#[tokio::test(flavor = "multi_thread")]
async fn unresponsive_leader_is_withheld_after_repeated_timeouts() {
    let Some((_container, connection_string, writer)) = setup().await else {
        return; // Docker unavailable — skip.
    };

    let leader_endpoint = ReadyEndpoint::start(StatusCode::OK).await;

    let (notifier, mut recorder) = ClusterUpdateRecorder::new();

    let task = start_discovery(
        &connection_string,
        Duration::from_millis(500),
        Some(notifier),
    )
    .await;

    insert_node(&writer, LEADER_NODE, &leader_endpoint.address().to_string()).await;
    set_leader(&writer, LEADER_NODE).await;
    recorder
        .wait_until(|info| info.has_leader(LEADER_NODE))
        .await;

    // One probe times out and its retry succeeds. Polls run one at a time, so
    // a third request (the next poll's probe) proves that the poll with the
    // stalled probe has completed: discovery must not have advertised any change.
    leader_endpoint.stall_requests(1);
    leader_endpoint.wait_for_requests(3).await;
    let error = recorder
        .rx
        .try_recv()
        .expect_err("a single probe timeout must not change the advertised cluster");
    assert_eq!(
        error,
        TryRecvError::Empty,
        "the notifier channel must stay open"
    );

    // Exactly `LEADER_PROBE_ATTEMPTS` (2) probes time out. They are consecutive
    // requests starting with a poll's first attempt, so that poll withholds
    // the leader, and the next poll's probe is answered and restores it.
    leader_endpoint.stall_requests(2);
    let advertised = recorder.next().await;
    assert_eq!(
        advertised.leader, None,
        "two consecutive probe timeouts must withhold the leader"
    );
    let advertised = recorder.next().await;
    assert!(
        advertised.has_leader(LEADER_NODE),
        "the leader must be advertised again once it answers, got {:?}",
        advertised.leader
    );

    task.abort();
}
