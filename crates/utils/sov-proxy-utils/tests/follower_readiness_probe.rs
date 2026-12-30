//! Integration tests for the follower readiness probe that gates the
//! advertised cluster view.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::http::StatusCode;
use axum::routing::get;
use axum::Router;
use sov_proxy_utils::{ClusterInfo, ClusterUpdateNotifier};
use sov_test_utils::sov_toxi_proxi_image::ToxiProxySetup;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;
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

    async fn wait_until_has_follower(&mut self, node_id: &str) -> ClusterInfo {
        loop {
            let info = self.next().await;
            if info.has_follower(node_id) {
                return info;
            }
        }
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
    hits: Arc<AtomicUsize>,
    hits_rx: watch::Receiver<usize>,
}

impl ReadyEndpoint {
    async fn start(status: StatusCode) -> Self {
        Self::start_on("127.0.0.1:0", status).await
    }

    async fn start_on(bind_addr: &str, status: StatusCode) -> Self {
        let status = Arc::new(AtomicU16::new(status.as_u16()));
        let hits = Arc::new(AtomicUsize::new(0));
        let (hits_tx, hits_rx) = watch::channel(0usize);
        let status_for_handler = status.clone();
        let hits_for_handler = hits.clone();
        let app = Router::new().route(
            "/sequencer/ready",
            get(move || {
                let status_for_handler = status_for_handler.clone();
                let hits_for_handler = hits_for_handler.clone();
                let hits_tx = hits_tx.clone();
                async move {
                    let count = hits_for_handler.fetch_add(1, Ordering::SeqCst) + 1;
                    let _ = hits_tx.send(count);
                    StatusCode::from_u16(status_for_handler.load(Ordering::SeqCst))
                        .expect("Status stored in AtomicU16 must be a valid HTTP status code")
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind(bind_addr)
            .await
            .expect("Failed to bind ready endpoint");
        let address = listener.local_addr().expect("local_addr failed");
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            address,
            handle,
            status,
            hits,
            hits_rx,
        }
    }

    fn address(&self) -> SocketAddr {
        self.address
    }

    fn set_status(&self, status: StatusCode) {
        self.status.store(status.as_u16(), Ordering::SeqCst);
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    async fn wait_for_hits(&mut self, min_hits: usize) -> usize {
        let current = *self.hits_rx.borrow_and_update();
        if current >= min_hits {
            return current;
        }
        loop {
            self.hits_rx
                .changed()
                .await
                .expect("hits watch channel closed");
            let current = *self.hits_rx.borrow_and_update();
            if current >= min_hits {
                return current;
            }
        }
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

/// The leader is never readiness-probed: a leader whose `/sequencer/ready`
/// endpoint reports not-ready is still advertised as the cluster leader,
/// unlike followers which are gated on the probe.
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

/// Regression test for #3238 / #3247: while a follower readiness probe is slow,
/// `NodeDiscovery` must keep draining PostgreSQL notifications and coalesce a
/// burst on `nodes_changes` / `leader_changes` into a single pending refresh
/// rather than running one poll cycle per notification.
#[tokio::test(flavor = "multi_thread")]
async fn drains_and_coalesces_notifications_while_readiness_probes_are_slow() {
    let Some((_container, connection_string, writer)) = setup().await else {
        return; // Docker unavailable — skip.
    };

    const SLOW_FOLLOWER: &str = "slow_follower";
    const SENTINEL_FOLLOWER: &str = "sentinel_follower";
    const AFTER_BURST_FOLLOWER: &str = "after_burst_follower";
    const BURST_SIZE: usize = 12;
    let probe_latency = Duration::from_millis(600);

    // Bind on 0.0.0.0 so the toxiproxy container can reach the host via host.docker.internal.
    let mut ready_endpoint = ReadyEndpoint::start_on("0.0.0.0:0", StatusCode::OK).await;
    let toxiproxy = ToxiProxySetup::start_for_postgres_and_readiness(
        &connection_string,
        ready_endpoint.address().port(),
    )
    .await;

    let (notifier, mut recorder) = ClusterUpdateRecorder::new();

    // Effectively disable periodic polling so only NOTIFY events drive refreshes.
    let mut task = start_discovery(
        toxiproxy.proxied_postgres_connection_string(),
        Duration::from_secs(60),
        Some(notifier),
    )
    .await;

    // Baseline: register the follower behind toxiproxy and wait until it is advertised.
    insert_node(
        &writer,
        SLOW_FOLLOWER,
        &toxiproxy.proxied_readiness_addr().to_string(),
    )
    .await;
    recorder.wait_until_has_follower(SLOW_FOLLOWER).await;
    let baseline_hits = ready_endpoint.hits();
    assert!(baseline_hits >= 1, "expected at least one baseline probe");

    // Slow down /sequencer/ready responses so each poll cycle takes much longer
    // than the gap between notifications (still well below READY_REQUEST_TIMEOUT).
    toxiproxy.set_readiness_latency(Some(probe_latency)).await;

    // Trigger one refresh and deterministically wait until the probe hits the
    // upstream endpoint. Once the handler responds, toxiproxy holds the
    // downstream response for `probe_latency`, so the probe is guaranteed in flight.
    sqlx::query("SELECT pg_notify('nodes_changes', '')")
        .execute(&writer)
        .await
        .expect("Failed to send initial notification");
    tokio::time::timeout(
        Duration::from_secs(5),
        ready_endpoint.wait_for_hits(baseline_hits + 1),
    )
    .await
    .expect("Timed out waiting for in-flight readiness probe to start");

    // Send a burst of notifications on both channels while the probe is in flight,
    // followed by a real membership change so we can deterministically observe
    // when the coalesced refresh completes.
    for i in 0..BURST_SIZE {
        let channel = if i % 2 == 0 {
            "nodes_changes"
        } else {
            "leader_changes"
        };
        sqlx::query("SELECT pg_notify($1, '')")
            .bind(channel)
            .execute(&writer)
            .await
            .expect("Failed to send burst notification");
    }
    insert_node(&writer, SENTINEL_FOLLOWER, "127.0.0.1:1").await;

    // Confirm the entire burst was sent while the first slow probe was still in flight.
    assert_eq!(
        ready_endpoint.hits(),
        baseline_hits + 1,
        "burst should finish while the first slow readiness probe is still in flight"
    );

    // Wait for the coalesced refresh to pick up SENTINEL_FOLLOWER.
    loop {
        wait_for_change(&mut task).await;
        if task
            .receiver
            .borrow_and_update()
            .has_follower(SENTINEL_FOLLOWER)
        {
            break;
        }
    }

    // With #3238, the listener drained the entire burst while probe #1 was in flight
    // and coalesced it into at most one pending refresh (probe #2, or at most #3 if
    // the sentinel notification arrived right as probe #2 started). Without #3238,
    // each queued notification triggers its own full slow poll cycle, rapidly
    // pushing probe hits past baseline_hits + 3.
    let extra_probe_fired = tokio::time::timeout(
        probe_latency * 3,
        ready_endpoint.wait_for_hits(baseline_hits + 4),
    )
    .await;
    assert!(
        extra_probe_fired.is_err(),
        "expected burst of {BURST_SIZE} notifications to coalesce into a single pending refresh (at most 3 probes above baseline {baseline_hits}), but observed {} hits",
        ready_endpoint.hits()
    );

    let hits_after_burst = ready_endpoint.hits();
    assert!(
        hits_after_burst <= baseline_hits + 3,
        "expected at most 3 probes above baseline ({baseline_hits}), got {hits_after_burst}"
    );

    // Verify zero leftover backlog: a subsequent change is picked up in a single refresh.
    insert_node(&writer, AFTER_BURST_FOLLOWER, "127.0.0.1:2").await;
    loop {
        wait_for_change(&mut task).await;
        if task
            .receiver
            .borrow_and_update()
            .has_follower(AFTER_BURST_FOLLOWER)
        {
            break;
        }
    }
    assert!(
        ready_endpoint.hits() <= hits_after_burst + 1,
        "expected at most one additional probe for the post-burst change (before={hits_after_burst}, after={})",
        ready_endpoint.hits()
    );

    task.abort();
    toxiproxy.shutdown();
}
