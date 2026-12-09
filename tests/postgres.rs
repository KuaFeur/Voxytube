use sqlx::{postgres::PgPoolOptions, Row};
use uuid::Uuid;

#[tokio::test]
async fn migrations_and_outbox_are_idempotent() {
    let database_url = std::env::var("DATABASE_URL")
        .expect("DATABASE_URL must point to the CI PostgreSQL service");
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&database_url)
        .await
        .expect("connect to PostgreSQL");

    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("apply VoxyTube migrations");

    let video_id = format!("v1test{}", Uuid::new_v4().simple());
    let channel_id = "UC1234567890123456789012";

    let inserted = sqlx::query(
        "INSERT INTO youtube_videos (video_id, channel_id, title) VALUES ($1,$2,$3) ON CONFLICT (video_id) DO NOTHING"
    )
    .bind(&video_id)
    .bind(channel_id)
    .bind("VoxyTube database integration test")
    .execute(&pool)
    .await
    .expect("insert video");
    assert_eq!(inserted.rows_affected(), 1);

    let payload = serde_json::json!({
        "event": "youtube.video.published",
        "video_id": video_id,
        "channel_id": channel_id,
        "title": "VoxyTube database integration test"
    });
    sqlx::query("INSERT INTO event_outbox (video_id, payload) VALUES ($1,$2)")
        .bind(&video_id)
        .bind(payload)
        .execute(&pool)
        .await
        .expect("enqueue event");

    let duplicate = sqlx::query(
        "INSERT INTO youtube_videos (video_id, channel_id, title) VALUES ($1,$2,$3) ON CONFLICT (video_id) DO NOTHING"
    )
    .bind(&video_id)
    .bind(channel_id)
    .bind("duplicate")
    .execute(&pool)
    .await
    .expect("deduplicate video");
    assert_eq!(duplicate.rows_affected(), 0);

    let outbox_count: i64 = sqlx::query("SELECT COUNT(*) AS count FROM event_outbox WHERE video_id=$1")
        .bind(&video_id)
        .fetch_one(&pool)
        .await
        .expect("read outbox")
        .try_get("count")
        .expect("count column");
    assert_eq!(outbox_count, 1);

    sqlx::query("UPDATE event_outbox SET status='dead', attempts=20 WHERE video_id=$1")
        .bind(&video_id)
        .execute(&pool)
        .await
        .expect("mark event dead");
    let retried = sqlx::query("UPDATE event_outbox SET status='pending', attempts=0, next_attempt_at=NOW(), locked_at=NULL, last_error=NULL WHERE video_id=$1 AND status='dead'")
        .bind(&video_id)
        .execute(&pool)
        .await
        .expect("requeue dead event");
    assert_eq!(retried.rows_affected(), 1);

    for column in ["subscription_failures", "subscription_next_attempt_at"] {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM information_schema.columns
                WHERE table_schema = current_schema()
                  AND table_name = 'websub_subscriptions'
                  AND column_name = $1
            )"
        )
        .bind(column)
        .fetch_one(&pool)
        .await
        .expect("check WebSub retry column");
        assert!(exists, "missing WebSub retry column {column}");
    }

    let channel_id = format!("UC{}", Uuid::new_v4().simple());
    let topic = format!("https://www.youtube.com/feeds/videos.xml?channel_id={channel_id}");
    sqlx::query("INSERT INTO websub_subscriptions (channel_id, topic_url, callback_url, verify_token) VALUES ($1,$2,$3,$4)")
        .bind(&channel_id)
        .bind(&topic)
        .bind("https://example.test/websub")
        .bind(Uuid::new_v4().to_string())
        .execute(&pool)
        .await
        .expect("create subscription");
    let unsubscribing = sqlx::query("UPDATE websub_subscriptions SET state='unsubscribing' WHERE channel_id=$1")
        .bind(&channel_id)
        .execute(&pool)
        .await
        .expect("allow retryable unsubscribe state");
    assert_eq!(unsubscribing.rows_affected(), 1);
    let invalid_state = sqlx::query("UPDATE websub_subscriptions SET state='invalid' WHERE channel_id=$1")
        .bind(&channel_id)
        .execute(&pool)
        .await;
    assert!(invalid_state.is_err(), "subscription state constraint must reject unknown states");

    sqlx::query("DELETE FROM websub_subscriptions WHERE channel_id=$1")
        .bind(&channel_id)
        .execute(&pool)
        .await
        .expect("cleanup subscription");
    sqlx::query("DELETE FROM youtube_videos WHERE video_id=$1")
        .bind(video_id)
        .execute(&pool)
        .await
        .expect("cleanup test data");
}

#[tokio::test]
async fn concurrent_outbox_claims_skip_locked_rows() {
    let database_url = std::env::var("DATABASE_URL")
        .expect("DATABASE_URL must point to the CI PostgreSQL service");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&database_url)
        .await
        .expect("connect to PostgreSQL");

    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("apply VoxyTube migrations");

    let channel_id = format!("UC{}", Uuid::new_v4().simple());
    let video_ids = [
        format!("claimtest{}", Uuid::new_v4().simple()),
        format!("claimtest{}", Uuid::new_v4().simple()),
    ];

    for video_id in &video_ids {
        sqlx::query("INSERT INTO youtube_videos (video_id, channel_id, title) VALUES ($1,$2,$3)")
            .bind(video_id)
            .bind(&channel_id)
            .bind("Concurrent outbox claim test")
            .execute(&pool)
            .await
            .expect("insert test video");
        sqlx::query("INSERT INTO event_outbox (video_id, payload) VALUES ($1,$2)")
            .bind(video_id)
            .bind(serde_json::json!({"video_id": video_id}))
            .execute(&pool)
            .await
            .expect("insert test outbox event");
    }

    let claim_sql = "WITH candidate AS (
        SELECT id FROM event_outbox
        WHERE status = 'pending' AND next_attempt_at <= NOW() AND video_id = ANY($1)
        ORDER BY id
        FOR UPDATE SKIP LOCKED
        LIMIT 1
    )
    UPDATE event_outbox AS events
    SET status = 'processing', locked_at = NOW(), attempts = attempts + 1
    FROM candidate
    WHERE events.id = candidate.id
    RETURNING events.id";

    let mut first_tx = pool.begin().await.expect("begin first claim transaction");
    let first_id: i64 = sqlx::query_scalar(claim_sql)
        .bind(&video_ids[..])
        .fetch_one(&mut *first_tx)
        .await
        .expect("first worker claims an event");

    let mut second_tx = pool.begin().await.expect("begin second claim transaction");
    let second_id: i64 = sqlx::query_scalar(claim_sql)
        .bind(&video_ids[..])
        .fetch_one(&mut *second_tx)
        .await
        .expect("second worker claims another event");

    assert_ne!(first_id, second_id, "workers must not claim the same event");

    first_tx.commit().await.expect("commit first claim");
    second_tx.commit().await.expect("commit second claim");

    sqlx::query("DELETE FROM youtube_videos WHERE video_id = ANY($1)")
        .bind(&video_ids[..])
        .execute(&pool)
        .await
        .expect("cleanup concurrent claim test data");
}


#[tokio::test]
async fn operational_metrics_query_handles_delivery_percentiles() {
    let database_url = std::env::var("DATABASE_URL")
        .expect("DATABASE_URL must point to the CI PostgreSQL service");
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&database_url)
        .await
        .expect("connect to PostgreSQL");

    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("apply VoxyTube migrations");

    for index_name in [
        "idx_event_outbox_pending_metrics",
        "idx_event_outbox_processing_metrics",
        "idx_event_outbox_delivered_metrics",
        "idx_event_outbox_dead_metrics",
        "idx_event_outbox_claim_order",
    ] {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                SELECT 1 FROM pg_indexes
                WHERE schemaname = current_schema() AND indexname = $1
            )"
        )
        .bind(index_name)
        .fetch_one(&pool)
        .await
        .expect("check outbox metrics index");
        assert!(exists, "missing expected index {index_name}");
    }

    let video_id = format!("metricstest{}", Uuid::new_v4().simple());
    sqlx::query("INSERT INTO youtube_videos (video_id, channel_id, title) VALUES ($1,$2,$3)")
        .bind(&video_id)
        .bind("UC1234567890123456789012")
        .bind("Operational metrics integration test")
        .execute(&pool)
        .await
        .expect("insert metrics fixture video");
    sqlx::query("INSERT INTO event_outbox (video_id, payload, status, delivered_at) VALUES ($1,$2,'delivered',NOW())")
        .bind(&video_id)
        .bind(serde_json::json!({"video_id": video_id}))
        .execute(&pool)
        .await
        .expect("insert delivered metrics fixture");

    let metrics = sqlx::query(
        "SELECT
            (SELECT COUNT(*) FROM event_outbox WHERE status = 'pending')::BIGINT AS pending,
            (SELECT COUNT(*) FROM event_outbox WHERE status = 'processing')::BIGINT AS processing,
            (SELECT COUNT(*) FROM event_outbox WHERE status = 'delivered')::BIGINT AS delivered,
            (SELECT COUNT(*) FROM event_outbox WHERE status = 'dead')::BIGINT AS dead,
            (SELECT COUNT(*) FROM event_outbox
             WHERE status = 'processing'
               AND (locked_at IS NULL OR locked_at < NOW() - INTERVAL '2 minutes'))::BIGINT AS stale_processing,
            EXTRACT(EPOCH FROM (
                NOW() - (SELECT MIN(created_at) FROM event_outbox WHERE status = 'pending')
            ))::DOUBLE PRECISION AS oldest_pending_seconds,
            (SELECT percentile_cont(0.50) WITHIN GROUP (
                ORDER BY EXTRACT(EPOCH FROM (delivered_at - created_at))::DOUBLE PRECISION
             ) FROM event_outbox
             WHERE status = 'delivered' AND delivered_at >= NOW() - INTERVAL '24 hours') AS delivery_p50_seconds,
            (SELECT percentile_cont(0.95) WITHIN GROUP (
                ORDER BY EXTRACT(EPOCH FROM (delivered_at - created_at))::DOUBLE PRECISION
             ) FROM event_outbox
             WHERE status = 'delivered' AND delivered_at >= NOW() - INTERVAL '24 hours') AS delivery_p95_seconds"
    )
    .fetch_one(&pool)
    .await
    .expect("execute operational metrics aggregate");

    let delivered: i64 = metrics.try_get("delivered").expect("delivered count");
    let p50: Option<f64> = metrics.try_get("delivery_p50_seconds").expect("p50 latency");
    let p95: Option<f64> = metrics.try_get("delivery_p95_seconds").expect("p95 latency");
    assert!(delivered >= 1);
    assert!(p50.is_some());
    assert!(p95.is_some());

    sqlx::query("DELETE FROM youtube_videos WHERE video_id=$1")
        .bind(video_id)
        .execute(&pool)
        .await
        .expect("cleanup metrics fixtures");
}


#[tokio::test]
async fn stale_delivery_attempt_cannot_overwrite_a_reclaimed_event() {
    let database_url = std::env::var("DATABASE_URL")
        .expect("DATABASE_URL must point to the CI PostgreSQL service");
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&database_url)
        .await
        .expect("connect to PostgreSQL");

    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("apply VoxyTube migrations");

    let channel_id = format!("UC{}", Uuid::new_v4().simple());
    let video_id = format!("fencetest{}", Uuid::new_v4().simple());
    sqlx::query("INSERT INTO youtube_videos (video_id, channel_id, title) VALUES ($1,$2,$3)")
        .bind(&video_id)
        .bind(&channel_id)
        .bind("Outbox fencing test")
        .execute(&pool)
        .await
        .expect("insert fixture video");
    let event_id: i64 = sqlx::query_scalar(
        "INSERT INTO event_outbox (video_id, payload, status, attempts, locked_at) VALUES ($1,$2,'processing',1,NOW()-INTERVAL '3 minutes') RETURNING id"
    )
    .bind(&video_id)
    .bind(serde_json::json!({"video_id": video_id}))
    .fetch_one(&pool)
    .await
    .expect("insert expired delivery lease");

    let reclaimed = sqlx::query(
        "UPDATE event_outbox SET attempts=attempts+1, locked_at=NOW() WHERE id=$1 AND status='processing' AND locked_at < NOW()-INTERVAL '2 minutes'"
    )
    .bind(event_id)
    .execute(&pool)
    .await
    .expect("reclaim expired lease");
    assert_eq!(reclaimed.rows_affected(), 1);

    let stale_completion = sqlx::query(
        "UPDATE event_outbox SET status='delivered', delivered_at=NOW(), locked_at=NULL WHERE id=$1 AND status='processing' AND attempts=$2"
    )
    .bind(event_id)
    .bind(1_i32)
    .execute(&pool)
    .await
    .expect("execute stale completion");
    assert_eq!(stale_completion.rows_affected(), 0, "an older worker must not complete a newer lease");

    let current_attempt: i32 = sqlx::query_scalar("SELECT attempts FROM event_outbox WHERE id=$1")
        .bind(event_id)
        .fetch_one(&pool)
        .await
        .expect("read current attempt");
    assert_eq!(current_attempt, 2);

    let stale_retry = sqlx::query(
        "UPDATE event_outbox
         SET status='pending', next_attempt_at=NOW()+INTERVAL '30 seconds', locked_at=NULL
         WHERE id=$1 AND status='processing' AND attempts=$2"
    )
    .bind(event_id)
    .bind(1_i32)
    .execute(&pool)
    .await
    .expect("execute stale retry");
    assert_eq!(stale_retry.rows_affected(), 0, "an older worker must not reschedule a newer lease");

    let current_status: String = sqlx::query_scalar("SELECT status FROM event_outbox WHERE id=$1")
        .bind(event_id)
        .fetch_one(&pool)
        .await
        .expect("read current status");
    assert_eq!(current_status, "processing");

    let null_lock_video = format!("nulllease{}", Uuid::new_v4().simple());
    sqlx::query("INSERT INTO youtube_videos (video_id, channel_id, title) VALUES ($1,$2,$3)")
        .bind(&null_lock_video)
        .bind(&channel_id)
        .bind("Null lease recovery test")
        .execute(&pool)
        .await
        .expect("insert null lease fixture video");
    let null_lock_event: i64 = sqlx::query_scalar(
        "INSERT INTO event_outbox (video_id, payload, status, attempts, locked_at) VALUES ($1,$2,'processing',3,NULL) RETURNING id"
    )
    .bind(&null_lock_video)
    .bind(serde_json::json!({"video_id": null_lock_video}))
    .fetch_one(&pool)
    .await
    .expect("insert processing event with null lease");

    let recovered_null_lock = sqlx::query(
        "UPDATE event_outbox SET attempts=attempts+1, locked_at=NOW()
         WHERE id=$1 AND status='processing' AND (locked_at IS NULL OR locked_at < NOW()-INTERVAL '2 minutes')"
    )
    .bind(null_lock_event)
    .execute(&pool)
    .await
    .expect("recover processing event with null lease");
    assert_eq!(recovered_null_lock.rows_affected(), 1);

    let recovered_attempt: i32 = sqlx::query_scalar("SELECT attempts FROM event_outbox WHERE id=$1")
        .bind(null_lock_event)
        .fetch_one(&pool)
        .await
        .expect("read recovered attempt");
    assert_eq!(recovered_attempt, 4);

    sqlx::query("DELETE FROM youtube_videos WHERE video_id=$1")
        .bind(video_id)
        .execute(&pool)
        .await
        .expect("cleanup first fencing fixture");

    sqlx::query("DELETE FROM youtube_videos WHERE video_id=$1")
        .bind(null_lock_video)
        .execute(&pool)
        .await
        .expect("cleanup null lease fixture");
}


#[tokio::test]
async fn stale_subscription_and_rss_workers_cannot_overwrite_reclaimed_leases() {
    let database_url = std::env::var("DATABASE_URL")
        .expect("DATABASE_URL must point to the CI PostgreSQL service");
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&database_url)
        .await
        .expect("connect to PostgreSQL");

    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("apply VoxyTube migrations");

    let channel_id = format!("UC{}", Uuid::new_v4().simple());
    let topic = format!("https://www.youtube.com/feeds/videos.xml?channel_id={channel_id}");
    let initial_verify_token = Uuid::new_v4().to_string();
    let initial_secret = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO websub_subscriptions
         (channel_id, topic_url, callback_url, verify_token, secret, state, next_poll_at)
         VALUES ($1,$2,$3,$4,$5,'active',NOW())"
    )
    .bind(&channel_id)
    .bind(&topic)
    .bind("https://example.test/websub")
    .bind(&initial_verify_token)
    .bind(&initial_secret)
    .execute(&pool)
    .await
    .expect("insert lease fencing subscription");

    let first_rss_generation: i64 = sqlx::query_scalar(
        "UPDATE websub_subscriptions
         SET rss_lease_generation = rss_lease_generation + 1,
             rss_locked_until = NOW() + INTERVAL '90 seconds'
         WHERE channel_id=$1
         RETURNING rss_lease_generation"
    )
    .bind(&channel_id)
    .fetch_one(&pool)
    .await
    .expect("claim first RSS lease");

    let second_rss_generation: i64 = sqlx::query_scalar(
        "UPDATE websub_subscriptions
         SET rss_lease_generation = rss_lease_generation + 1,
             rss_locked_until = NOW() + INTERVAL '90 seconds'
         WHERE channel_id=$1
         RETURNING rss_lease_generation"
    )
    .bind(&channel_id)
    .fetch_one(&pool)
    .await
    .expect("simulate reclaiming RSS lease");
    assert_eq!(second_rss_generation, first_rss_generation + 1);

    let stale_rss_cursor = sqlx::query(
        "UPDATE websub_subscriptions
         SET etag='stale-etag', rss_locked_until=NULL
         WHERE channel_id=$1 AND rss_lease_generation=$2"
    )
    .bind(&channel_id)
    .bind(first_rss_generation)
    .execute(&pool)
    .await
    .expect("attempt stale RSS cursor update");
    assert_eq!(stale_rss_cursor.rows_affected(), 0);

    let current_rss_cursor = sqlx::query(
        "UPDATE websub_subscriptions
         SET etag='current-etag', rss_locked_until=NULL
         WHERE channel_id=$1 AND rss_lease_generation=$2"
    )
    .bind(&channel_id)
    .bind(second_rss_generation)
    .execute(&pool)
    .await
    .expect("update cursor from current RSS lease");
    assert_eq!(current_rss_cursor.rows_affected(), 1);

    let first_subscription_generation: i64 = sqlx::query_scalar(
        "UPDATE websub_subscriptions
         SET subscription_lease_generation = subscription_lease_generation + 1,
             subscription_locked_until = NOW() + INTERVAL '1 minute',
             verify_token = gen_random_uuid()::text,
             rss_locked_until = NULL,
             rss_lease_generation = rss_lease_generation + 1
         WHERE channel_id=$1
         RETURNING subscription_lease_generation"
    )
    .bind(&channel_id)
    .fetch_one(&pool)
    .await
    .expect("claim first subscription lease");

    let rotated_verify_token: String = sqlx::query_scalar(
        "SELECT verify_token FROM websub_subscriptions WHERE channel_id=$1"
    )
    .bind(&channel_id)
    .fetch_one(&pool)
    .await
    .expect("read rotated WebSub challenge token");
    assert_ne!(rotated_verify_token, initial_verify_token);

    let delayed_old_challenge = sqlx::query(
        "UPDATE websub_subscriptions
         SET lease_expires_at=NOW()+INTERVAL '1 day'
         WHERE channel_id=$1 AND state='active' AND verify_token=$2"
    )
    .bind(&channel_id)
    .bind(&initial_verify_token)
    .execute(&pool)
    .await
    .expect("attempt delayed old WebSub challenge");
    assert_eq!(delayed_old_challenge.rows_affected(), 0);

    // WebSub notifications are authenticated by the stable HMAC secret, not
    // the rotating Hub challenge token. A legitimate in-flight notification
    // must remain acceptable during subscription renewal.
    let signed_notification_subscription = sqlx::query_scalar::<_, String>(
        "SELECT state FROM websub_subscriptions
         WHERE channel_id=$1 AND state='active'
           AND ($2::TEXT IS NULL OR verify_token IS NOT DISTINCT FROM $2)
           AND ($3::TEXT IS NULL OR secret IS NOT DISTINCT FROM $3)
           AND ($4::BIGINT IS NULL OR rss_lease_generation=$4)"
    )
    .bind(&channel_id)
    .bind(None::<String>)
    .bind(Some(initial_secret.clone()))
    .bind(None::<i64>)
    .fetch_optional(&pool)
    .await
    .expect("check signed WebSub notification after challenge-token rotation");
    assert_eq!(signed_notification_subscription.as_deref(), Some("active"));

    // Re-registering a channel rotates its HMAC secret, so an old in-flight
    // notification from the previous subscription incarnation is rejected.
    let replacement_secret = Uuid::new_v4().to_string();
    sqlx::query("UPDATE websub_subscriptions SET secret=$2 WHERE channel_id=$1")
        .bind(&channel_id)
        .bind(&replacement_secret)
        .execute(&pool)
        .await
        .expect("rotate WebSub secret for new subscription incarnation");
    let stale_signed_notification = sqlx::query_scalar::<_, String>(
        "SELECT state FROM websub_subscriptions
         WHERE channel_id=$1 AND state='active'
           AND ($2::TEXT IS NULL OR verify_token IS NOT DISTINCT FROM $2)
           AND ($3::TEXT IS NULL OR secret IS NOT DISTINCT FROM $3)
           AND ($4::BIGINT IS NULL OR rss_lease_generation=$4)"
    )
    .bind(&channel_id)
    .bind(None::<String>)
    .bind(Some(initial_secret))
    .bind(None::<i64>)
    .fetch_optional(&pool)
    .await
    .expect("check stale signed WebSub notification after secret rotation");
    assert!(stale_signed_notification.is_none());

    let second_subscription_generation: i64 = sqlx::query_scalar(
        "UPDATE websub_subscriptions
         SET subscription_lease_generation = subscription_lease_generation + 1,
             subscription_locked_until = NOW() + INTERVAL '1 minute'
         WHERE channel_id=$1
         RETURNING subscription_lease_generation"
    )
    .bind(&channel_id)
    .fetch_one(&pool)
    .await
    .expect("simulate reclaiming subscription lease");
    assert_eq!(second_subscription_generation, first_subscription_generation + 1);

    let stale_subscription_release = sqlx::query(
        "UPDATE websub_subscriptions
         SET subscription_locked_until=NULL, last_error='stale worker'
         WHERE channel_id=$1 AND subscription_lease_generation=$2"
    )
    .bind(&channel_id)
    .bind(first_subscription_generation)
    .execute(&pool)
    .await
    .expect("attempt stale subscription release");
    assert_eq!(stale_subscription_release.rows_affected(), 0);

    let current_error: Option<String> = sqlx::query_scalar(
        "SELECT last_error FROM websub_subscriptions WHERE channel_id=$1"
    )
    .bind(&channel_id)
    .fetch_one(&pool)
    .await
    .expect("read subscription error after stale release");
    assert_ne!(current_error.as_deref(), Some("stale worker"));

    sqlx::query("DELETE FROM websub_subscriptions WHERE channel_id=$1")
        .bind(&channel_id)
        .execute(&pool)
        .await
        .expect("cleanup lease fencing subscription");
}
