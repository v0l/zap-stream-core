//! Integration tests for stream DB operations against a real MariaDB.
//!
//! Run with: `cargo test -p zap-stream-db`

use chrono::{Duration, Utc};
use zap_stream_db::{UserStream, UserStreamState, ZapStreamDb};
use zap_stream_test_db::TestDb;

async fn migrated(test: &TestDb) -> ZapStreamDb {
    let db = ZapStreamDb::from_pool(test.pool.clone());
    db.migrate().await.expect("run migrations");
    db
}

/// Build a Live stream owned by `user_id` with the given external video id.
fn live_stream(user_id: u64, external_video_id: Option<&str>) -> UserStream {
    UserStream {
        id: uuid::Uuid::new_v4().to_string(),
        user_id,
        starts: Utc::now(),
        state: UserStreamState::Live,
        node_name: Some("test-node".to_string()),
        external_video_id: external_video_id.map(|s| s.to_string()),
        ..Default::default()
    }
}

/// Regression test for the 30311 relay-spam bug (issue #83).
///
/// `update_stream` had its last two parameter binds swapped, so the query
/// effectively became `... SET external_id = <id> WHERE id = <external_id>`.
/// With a NULL `external_id` (the common case) the WHERE matched no rows and
/// the update was a silent no-op — a stream could never transition to Ended,
/// so the background worker re-ended and re-published it forever.
#[tokio::test]
async fn ending_stream_with_null_external_id_persists() {
    let test = TestDb::new().await;
    let db = &migrated(&test).await;

    let user_id = db.upsert_user(&[1u8; 32]).await.unwrap();

    let mut stream = live_stream(user_id, None);
    db.insert_stream(&stream).await.unwrap();

    let id = uuid::Uuid::parse_str(&stream.id).unwrap();
    assert_eq!(
        db.list_live_streams_by_node("test-node").await.unwrap().len(),
        1,
        "stream should be live after insert"
    );

    // End the stream, exactly like ZapStreamOverseer::on_end
    stream.state = UserStreamState::Ended;
    stream.ends = Some(Utc::now());
    db.update_stream(&stream).await.unwrap();

    let persisted = db.get_stream(&id).await.unwrap();
    assert_eq!(
        persisted.state,
        UserStreamState::Ended,
        "state=Ended must persist (was the no-op bug)"
    );
    assert!(persisted.ends.is_some(), "ends timestamp must persist");

    assert!(
        db.list_live_streams_by_node("test-node")
            .await
            .unwrap()
            .is_empty(),
        "ended stream must drop out of the live-streams query"
    );
}

/// The update must also work (and target the right row) when the external ids
/// are set. Exercises both external columns to guard against column/bind
/// mismatches.
#[tokio::test]
async fn update_stream_round_trips_external_ids() {
    let test = TestDb::new().await;
    let db = &migrated(&test).await;

    let user_id = db.upsert_user(&[2u8; 32]).await.unwrap();

    let mut stream = live_stream(user_id, Some("vid-123"));
    db.insert_stream(&stream).await.unwrap();
    let id = uuid::Uuid::parse_str(&stream.id).unwrap();

    stream.title = Some("updated title".to_string());
    stream.external_video_id = Some("vid-456".to_string());
    stream.external_input_id = Some("input-789".to_string());
    db.update_stream(&stream).await.unwrap();

    let persisted = db.get_stream(&id).await.unwrap();
    assert_eq!(persisted.title.as_deref(), Some("updated title"));
    assert_eq!(
        persisted.external_video_id.as_deref(),
        Some("vid-456"),
        "external_video_id must be written to the external_video_id column"
    );
    assert_eq!(
        persisted.external_input_id.as_deref(),
        Some("input-789"),
        "external_input_id must be written to the external_input_id column"
    );
}

/// Updating one stream must not touch a sibling whose `id` happens to equal
/// the first stream's `external_id` — guards against the swapped-bind class of
/// bug where the WHERE clause matched on the wrong column.
#[tokio::test]
async fn update_stream_only_affects_target_row() {
    let test = TestDb::new().await;
    let db = &migrated(&test).await;

    let user_id = db.upsert_user(&[3u8; 32]).await.unwrap();

    let mut a = live_stream(user_id, None);
    let b = live_stream(user_id, None);
    // Make A's external video id collide with B's id.
    a.external_video_id = Some(b.id.clone());

    db.insert_stream(&a).await.unwrap();
    db.insert_stream(&b).await.unwrap();

    let a_id = uuid::Uuid::parse_str(&a.id).unwrap();
    let b_id = uuid::Uuid::parse_str(&b.id).unwrap();

    a.state = UserStreamState::Ended;
    a.ends = Some(Utc::now() - Duration::seconds(1));
    db.update_stream(&a).await.unwrap();

    assert_eq!(
        db.get_stream(&a_id).await.unwrap().state,
        UserStreamState::Ended,
        "target row A must update"
    );
    assert_eq!(
        db.get_stream(&b_id).await.unwrap().state,
        UserStreamState::Live,
        "sibling row B must be untouched"
    );
}

#[tokio::test]
async fn update_stream_does_not_overwrite_billing_counters() {
    let test = TestDb::new().await;
    let db = &migrated(&test).await;

    let user_id = db.upsert_user(&[9u8; 32]).await.unwrap();
    let stale = live_stream(user_id, None);
    db.insert_stream(&stale).await.unwrap();
    let id = uuid::Uuid::parse_str(&stale.id).unwrap();

    db.tick_stream(&id, user_id, 30.0, 500).await.unwrap();

    let mut other = stale.clone();
    other.title = Some("viewer count update".to_string());
    db.update_stream(&other).await.unwrap();

    let persisted = db.get_stream(&id).await.unwrap();
    assert_eq!(persisted.duration, 30.0);
    assert_eq!(persisted.cost, 500);
    assert_eq!(persisted.title.as_deref(), Some("viewer count update"));
}

#[tokio::test]
async fn reset_stream_billing_zeroes_counters() {
    let test = TestDb::new().await;
    let db = &migrated(&test).await;

    let user_id = db.upsert_user(&[10u8; 32]).await.unwrap();
    let stream = live_stream(user_id, None);
    db.insert_stream(&stream).await.unwrap();
    let id = uuid::Uuid::parse_str(&stream.id).unwrap();

    db.tick_stream(&id, user_id, 30.0, 500).await.unwrap();
    db.reset_stream_billing(&id).await.unwrap();

    let persisted = db.get_stream(&id).await.unwrap();
    assert_eq!(persisted.duration, 0.0);
    assert_eq!(persisted.cost, 0);
}
