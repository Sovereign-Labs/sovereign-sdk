use super::*;
use time::OffsetDateTime;

#[tokio::test(flavor = "multi_thread")]
async fn test_db_elected_resolution_returns_replica_when_leader_exists() {
    let Some(postgres) = setup_test_postgres().await else {
        return;
    };

    let leader = DB::new(
        &postgres,
        String::from("node_id_1"),
        ConfiguredNodeRole::Leader,
    )
    .await;
    let _ = leader.maybe_update_leader().await.unwrap();

    let postgres_config = config_from_postgres_container(
        &postgres,
        String::from("node_id_2"),
        ConfiguredNodeRole::DbElected,
    )
    .await
    .unwrap();

    let storage_dir = tempfile::tempdir().unwrap();
    let bind_addr = SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0));
    let primary_shutdown = sov_shutdown::PrimaryShutdownController::new();
    let (_db, role) = crate::preferred::db::PreferredSequencerDb::new(
        primary_shutdown,
        storage_dir.path(),
        &Some(postgres_config),
        bind_addr,
    )
    .await
    .unwrap();

    assert!(role.is_replica());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_sequencer_leader_election() {
    let Some(postgres) = setup_test_postgres().await else {
        return;
    };

    let db_1 = &mut DB::new(
        &postgres,
        String::from("node_id_1"),
        ConfiguredNodeRole::Leader,
    )
    .await;
    let db_2 = &mut DB::new(
        &postgres,
        String::from("node_id_2"),
        ConfiguredNodeRole::Replica,
    )
    .await;

    {
        // Updating the same node_id should change the last updated time in the db.
        let leader_1 = db_1.maybe_update_leader().await.unwrap();
        let updated_leader_1 = db_1.maybe_update_leader().await.unwrap();

        assert_eq!(leader_1.node_id, db_1.node_id);
        assert_eq!(leader_1.node_id, updated_leader_1.node_id);
        assert!(
            leader_1.last_updated < updated_leader_1.last_updated,
            "Leader timestamp should increase on refresh"
        );

        // Updating a different node id shouldn't change anything as the time delta is too big.
        let leader_2 = db_2.maybe_update_leader().await;
        assert!(
            leader_2.is_none(),
            "Replica should not become leader within timeout"
        );

        let leader_node_id = db_2.get_sequencer_leader().await.unwrap().unwrap();
        assert_eq!(updated_leader_1.node_id, leader_node_id);
    }

    {
        db_2.override_leader_timeout(Duration::ZERO);
        // Now we should be able to update db as the leader_timeout is zero.
        let leader_2 = db_2.maybe_update_leader().await.unwrap();
        assert_eq!(leader_2.node_id, db_2.node_id);
    }

    {
        db_1.override_leader_timeout(Duration::from_millis(100));
        let leader_1 = db_1.maybe_update_leader().await;
        assert!(
            leader_1.is_none(),
            "Old leader should not reclaim within timeout"
        );

        // Wait for more than 100ms and update the leader.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let leader_1 = db_1.maybe_update_leader().await.unwrap();
        assert_eq!(leader_1.node_id, db_1.node_id);
    }
}

/// Waits for the next notification on any channel `listener` is subscribed to.
/// `what` names the expected notification in the timeout panic message.
async fn recv_notification(
    listener: &mut sqlx::postgres::PgListener,
    what: &str,
) -> sqlx::postgres::PgNotification {
    tokio::time::timeout(Duration::from_secs(5), listener.recv())
        .await
        .unwrap_or_else(|_| panic!("Timed out waiting for {what}"))
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn test_nodes_table_notifications() {
    let Some(postgres) = setup_test_postgres().await else {
        return;
    };

    let node_id = "node_1";

    let mut db = DB::new(&postgres, String::from(node_id), ConfiguredNodeRole::Leader).await;
    let expected_addr = &db.node_address;

    let mut listener = sqlx::postgres::PgListener::connect_with(&db.backend.pool)
        .await
        .unwrap();

    listener.listen("nodes_changes").await.unwrap();

    // Test INSERT notification via heartbeat
    db.maybe_update_leader().await.unwrap();

    let notification = recv_notification(&mut listener, "INSERT notification").await;

    assert_eq!(notification.channel(), "nodes_changes");
    let parts: Vec<&str> = notification.payload().split(',').collect();
    assert_eq!(parts, vec![node_id, expected_addr, "INSERT"]);

    // A heartbeat updates both tables but must be silent on both channels.
    // The next notification must be the address change, even with a heartbeat in between.
    listener.listen("leader_changes").await.unwrap();
    db.maybe_update_leader().await.unwrap();

    let new_addr = "127.0.0.1:9001";
    db.backend.node_address = new_addr.to_string();
    db.maybe_update_leader().await.unwrap();

    let notification = recv_notification(&mut listener, "UPDATE notification").await;

    assert_eq!(notification.channel(), "nodes_changes");
    let parts: Vec<&str> = notification.payload().split(',').collect();
    assert_eq!(parts, vec![node_id, new_addr, "UPDATE"]);

    sqlx::query("UPDATE sequencer_leader SET node_id = 'node_2'")
        .execute(&db.backend.pool)
        .await
        .unwrap();

    let notification = recv_notification(&mut listener, "leader change").await;
    assert_eq!(notification.channel(), "leader_changes");
    assert!(notification.payload().starts_with("node_2,"));
}

#[tokio::test(flavor = "multi_thread")]
async fn test_leader_acquired_at() {
    let Some(postgres) = setup_test_postgres().await else {
        return;
    };

    let db_1 = &mut DB::new(
        &postgres,
        String::from("node_1"),
        ConfiguredNodeRole::Leader,
    )
    .await;
    let db_2 = &mut DB::new(
        &postgres,
        String::from("node_2"),
        ConfiguredNodeRole::Replica,
    )
    .await;

    // Node 1 becomes leader
    db_1.maybe_update_leader().await.unwrap();

    let (initial_leader_acquired_at,): (OffsetDateTime,) =
        sqlx::query_as("SELECT leader_acquired_at FROM sequencer_leader WHERE singleton = 1")
            .fetch_one(&db_1.backend.pool)
            .await
            .unwrap();

    // Small delay to ensure time difference
    tokio::time::sleep(Duration::from_millis(10)).await;

    // Same node refreshes leadership (heartbeat)
    db_1.maybe_update_leader().await.unwrap();

    let (after_refresh_leader_acquired_at,): (OffsetDateTime,) =
        sqlx::query_as("SELECT leader_acquired_at FROM sequencer_leader WHERE singleton = 1")
            .fetch_one(&db_1.backend.pool)
            .await
            .unwrap();

    assert_eq!(
        initial_leader_acquired_at, after_refresh_leader_acquired_at,
        "leader_acquired_at should not change when same node refreshes leadership"
    );

    // Different node takes over leadership after timeout
    db_2.override_leader_timeout(Duration::ZERO);
    db_2.maybe_update_leader().await.unwrap();

    let (after_takeover_leader_acquired_at,): (OffsetDateTime,) =
        sqlx::query_as("SELECT leader_acquired_at FROM sequencer_leader WHERE singleton = 1")
            .fetch_one(&db_2.backend.pool)
            .await
            .unwrap();

    assert!(
        after_takeover_leader_acquired_at > initial_leader_acquired_at,
        "leader_acquired_at should be updated when a different node takes over leadership"
    );
}

/// Tests the grace period behavior for leadership takeover.
///
/// Takeover requires BOTH conditions to be met:
/// 1. Leader must have timed out (no heartbeat within leader_timeout)
/// 2. Grace period since leader_acquired_at must have passed
///
/// The same node can always refresh its heartbeat regardless of these timeouts.
#[tokio::test(flavor = "multi_thread")]
async fn test_leader_grace_period() {
    let Some(postgres) = setup_test_postgres().await else {
        return;
    };

    let db_1 = &mut DB::new(
        &postgres,
        String::from("node_1"),
        ConfiguredNodeRole::Leader,
    )
    .await;
    let db_2 = &mut DB::new(
        &postgres,
        String::from("node_2"),
        ConfiguredNodeRole::Replica,
    )
    .await;

    // Node 1 becomes leader
    let leader_1 = db_1.maybe_update_leader().await.unwrap();

    // Same node can always refresh regardless of timeout settings
    db_1.override_timeouts(
        Duration::from_millis(100_000),
        Duration::from_millis(100_000),
    );
    let leader_1_refreshed = db_1.maybe_update_leader().await.unwrap();
    assert_eq!(leader_1.node_id, leader_1_refreshed.node_id);
    assert!(
        leader_1_refreshed.last_updated > leader_1.last_updated,
        "Same node should always be able to refresh its heartbeat"
    );

    // Takeover fails: grace_period passed but leader still active
    db_2.override_timeouts(Duration::from_millis(100_000), Duration::ZERO);
    assert!(
        db_2.maybe_update_leader().await.is_none(),
        "Takeover should fail: grace period passed but leader is still active"
    );

    // Takeover fails: leader timed out but grace_period NOT passed
    db_2.override_timeouts(Duration::ZERO, Duration::from_millis(100_000));
    assert!(
        db_2.maybe_update_leader().await.is_none(),
        "Takeover should fail: leader timed out but grace period still active"
    );

    // Takeover succeeds: BOTH leader_timeout AND grace_period passed
    db_2.override_timeouts(Duration::ZERO, Duration::ZERO);
    let result = db_2.maybe_update_leader().await;
    assert!(
        result.is_some(),
        "Takeover should succeed: both conditions met"
    );
    assert_eq!(result.unwrap().node_id, "node_2");
}
