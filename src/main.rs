mod settings;
mod websub;
mod workers;

use axum::{
    extract::State,
    http::StatusCode,
    routing::{delete, get, post},
    Json, Router,
};
use chrono::Utc;
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sqlx::{postgres::PgPoolOptions, FromRow};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::{watch, Notify};
use tower_http::{limit::RequestBodyLimitLayer, trace::TraceLayer};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

#[derive(Clone)]
pub struct AppState {
    pub db: sqlx::PgPool,
    pub config: settings::Settings,
    pub http: reqwest::Client,
    pub delivery_notify: Arc<Notify>,
    pub shutdown_rx: watch::Receiver<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoEvent {
    pub event: String,
    pub video_id: String,
    pub channel_id: String,
    pub channel_title: Option<String>,
    pub title: String,
    pub url: String,
    pub published_at: Option<chrono::DateTime<Utc>>,
    pub source: String,
}

#[derive(Debug, Deserialize)]
struct AddChannel {
    channel_id: String,
}

#[derive(Debug, Serialize, FromRow)]
struct Channel {
    channel_id: String,
    topic_url: String,
    state: String,
    lease_expires_at: Option<chrono::DateTime<Utc>>,
    created_at: chrono::DateTime<Utc>,
    last_error: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new("voxytube=info,tower_http=info")))
        .init();

    let config = settings::Settings::from_env()?;
    let db = PgPoolOptions::new()
        .max_connections(config.database_max_connections)
        .connect(&config.database_url).await?;
    sqlx::migrate!("./migrations").run(&db).await?;

    let http = reqwest::Client::builder()
        .user_agent(concat!("VoxyTube/", env!("CARGO_PKG_VERSION"), " (+https://github.com/KuaFeur/Voxytube)"))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(25))
        .build()?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let state = AppState { db, config, http, delivery_notify: Arc::new(Notify::new()), shutdown_rx };
    let app = Router::new()
        .route("/healthz", get(liveness))
        .route("/readyz", get(health))
        .route("/websub", get(websub::challenge).post(websub::notification))
        .route("/api/v1/channels", get(list_channels).post(add_channel))
        .route("/api/v1/channels/{channel_id}", delete(remove_channel))
        .route("/api/v1/events", get(list_events))
        .route("/api/v1/metrics", get(metrics))
        .route("/api/v1/events/{event_id}/retry", post(retry_event))
        .with_state(state.clone())
        .layer(RequestBodyLimitLayer::new(256 * 1024))
        .layer(TraceLayer::new_for_http());

    let address = SocketAddr::from(([0, 0, 0, 0], state.config.port));
    let listener = tokio::net::TcpListener::bind(address).await?;
    let mut worker_handles = vec![
        tokio::spawn(workers::subscription_worker(state.clone())),
        tokio::spawn(workers::rss_worker(state.clone())),
    ];
    for worker_id in 0..4 {
        worker_handles.push(tokio::spawn(workers::delivery_worker(state.clone(), worker_id)));
    }

    info!(%address, "VoxyTube HTTP server started");
    let server_result = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await;

    let _ = shutdown_tx.send(true);
    info!("waiting for background workers to finish");
    for handle in worker_handles {
        if let Err(err) = handle.await {
            error!(error = %err, "background worker failed during shutdown");
        }
    }
    info!("all background workers stopped");
    server_result?;
    Ok(())
}

fn authorized(state: &AppState, headers: &axum::http::HeaderMap) -> bool {
    use subtle::ConstantTimeEq;
    let Some(value) = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else { return false };
    let Some(token) = value.strip_prefix("Bearer ") else { return false };
    token.as_bytes().ct_eq(state.config.api_token.as_bytes()).into()
}

async fn liveness() -> (StatusCode, &'static str) {
    (StatusCode::OK, "ok")
}

async fn health(State(state): State<AppState>) -> Result<(StatusCode, &'static str), StatusCode> {
    sqlx::query("SELECT 1").execute(&state.db).await
        .map(|_| (StatusCode::OK, "ok"))
        .map_err(|err| { error!(error = %err, "database health check failed"); StatusCode::SERVICE_UNAVAILABLE })
}

async fn add_channel(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(input): Json<AddChannel>,
) -> Result<(StatusCode, Json<serde_json::Value>), StatusCode> {
    if !authorized(&state, &headers) { return Err(StatusCode::UNAUTHORIZED); }
    let channel_id = input.channel_id.trim();
    if !channel_id.starts_with("UC") || channel_id.len() < 10 || channel_id.len() > 64
        || !channel_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err(StatusCode::BAD_REQUEST);
    }

    let mut random = [0u8; 32];
    OsRng.fill_bytes(&mut random);
    let secret = hex::encode(random);
    let mut verify = [0u8; 24];
    OsRng.fill_bytes(&mut verify);
    let verify_token = hex::encode(verify);
    let topic = format!("https://www.youtube.com/xml/feeds/videos.xml?channel_id={channel_id}");

    let inserted = sqlx::query(
        "INSERT INTO websub_subscriptions (channel_id, topic_url, callback_url, secret, verify_token, state, created_at, updated_at) VALUES ($1,$2,$3,$4,$5,'pending',NOW(),NOW()-INTERVAL '5 minutes') ON CONFLICT (channel_id) DO UPDATE SET topic_url=EXCLUDED.topic_url, callback_url=EXCLUDED.callback_url, secret=EXCLUDED.secret, verify_token=EXCLUDED.verify_token, state='pending', lease_expires_at=NULL, updated_at=NOW()-INTERVAL '5 minutes', last_error=NULL, subscription_locked_until=NULL, subscription_next_attempt_at=NULL, subscription_failures=0, rss_locked_until=NULL, next_poll_at=NULL, poll_failures=0 WHERE websub_subscriptions.state IN ('expired','failed','unsubscribing') RETURNING state"
    ).bind(channel_id).bind(&topic).bind(&state.config.callback_url).bind(&secret).bind(&verify_token)
     .fetch_optional(&state.db).await.map_err(|e| { error!(error=%e,"failed to store channel"); StatusCode::INTERNAL_SERVER_ERROR })?;

    let current_state = match inserted {
        Some(row) => sqlx::Row::try_get::<String, _>(&row, "state").unwrap_or_else(|_| "pending".into()),
        None => sqlx::query_scalar::<_, String>("SELECT state FROM websub_subscriptions WHERE channel_id=$1")
            .bind(channel_id).fetch_one(&state.db).await
            .map_err(|e| { error!(error=%e,"failed to read existing channel"); StatusCode::INTERNAL_SERVER_ERROR })?,
    };
    Ok((StatusCode::ACCEPTED, Json(serde_json::json!({
        "channel_id": channel_id, "state": current_state,
        "topic_url": topic, "message": "Subscription is queued or already exists; WebSub verification is asynchronous."
    }))))
}

async fn list_channels(State(state): State<AppState>, headers: axum::http::HeaderMap)
    -> Result<Json<Vec<Channel>>, StatusCode> {
    if !authorized(&state, &headers) { return Err(StatusCode::UNAUTHORIZED); }
    let rows = sqlx::query_as::<_, Channel>(
        "SELECT channel_id, topic_url, state, lease_expires_at, created_at, last_error FROM websub_subscriptions ORDER BY created_at"
    ).fetch_all(&state.db).await.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(rows))
}

async fn remove_channel(
    State(state): State<AppState>, headers: axum::http::HeaderMap,
    axum::extract::Path(channel_id): axum::extract::Path<String>,
) -> Result<StatusCode, StatusCode> {
    if !authorized(&state, &headers) { return Err(StatusCode::UNAUTHORIZED); }
    let result = sqlx::query("UPDATE websub_subscriptions SET state='unsubscribing', updated_at=NOW()-INTERVAL '5 minutes', subscription_locked_until=NULL, subscription_next_attempt_at=NOW(), rss_locked_until=NULL, last_error=NULL WHERE channel_id=$1")
        .bind(&channel_id).execute(&state.db).await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if result.rows_affected() == 0 { return Ok(StatusCode::NO_CONTENT); }
    Ok(StatusCode::ACCEPTED)
}

#[derive(Debug, Serialize, FromRow)]
struct EventRecord {
    id: i64,
    video_id: Option<String>,
    title: Option<String>,
    status: String,
    attempts: i32,
    next_attempt_at: chrono::DateTime<Utc>,
    last_error: Option<String>,
    created_at: chrono::DateTime<Utc>,
    delivered_at: Option<chrono::DateTime<Utc>>,
}

async fn list_events(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if !authorized(&state, &headers) { return Err(StatusCode::UNAUTHORIZED); }
    let rows = sqlx::query_as::<_, EventRecord>(
        "SELECT id, payload->>'video_id' AS video_id, payload->>'title' AS title, status, attempts, next_attempt_at, last_error, created_at, delivered_at FROM event_outbox ORDER BY id DESC LIMIT 100"
    ).fetch_all(&state.db).await
        .map_err(|err| { error!(error=%err, "failed to query recent event records"); StatusCode::INTERNAL_SERVER_ERROR })?;
    let counts = sqlx::query("SELECT status, COUNT(*)::BIGINT AS count FROM event_outbox GROUP BY status")
        .fetch_all(&state.db).await
        .map_err(|err| { error!(error=%err, "failed to query event counts"); StatusCode::INTERNAL_SERVER_ERROR })?;
    let mut summary = serde_json::Map::new();
    for row in counts {
        let status: String = sqlx::Row::try_get(&row, "status").unwrap_or_default();
        let count: i64 = sqlx::Row::try_get(&row, "count").unwrap_or_default();
        summary.insert(status, serde_json::json!(count));
    }
    Ok(Json(serde_json::json!({"counts": summary, "recent": rows})))
}

async fn metrics(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if !authorized(&state, &headers) { return Err(StatusCode::UNAUTHORIZED); }

    let row = sqlx::query(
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
    .fetch_one(&state.db)
    .await
    .map_err(|err| {
        error!(error = %err, "failed to query VoxyTube metrics");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let subscriptions = sqlx::query(
        "SELECT state, COUNT(*)::BIGINT AS count
         FROM websub_subscriptions
         GROUP BY state"
    )
    .fetch_all(&state.db)
    .await
    .map_err(|err| {
        error!(error = %err, "failed to query subscription metrics");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;

    let mut subscription_counts = serde_json::Map::new();
    for subscription in subscriptions {
        let state_name: String = sqlx::Row::try_get(&subscription, "state").unwrap_or_default();
        let count: i64 = sqlx::Row::try_get(&subscription, "count").unwrap_or_default();
        subscription_counts.insert(state_name, serde_json::json!(count));
    }

    use sqlx::Row;
    Ok(Json(serde_json::json!({
        "outbox": {
            "pending": row.try_get::<i64, _>("pending").unwrap_or_default(),
            "processing": row.try_get::<i64, _>("processing").unwrap_or_default(),
            "delivered": row.try_get::<i64, _>("delivered").unwrap_or_default(),
            "dead": row.try_get::<i64, _>("dead").unwrap_or_default(),
            "stale_processing": row.try_get::<i64, _>("stale_processing").unwrap_or_default(),
            "oldest_pending_seconds": row.try_get::<Option<f64>, _>("oldest_pending_seconds").ok().flatten(),
            "delivery_p50_seconds_24h": row.try_get::<Option<f64>, _>("delivery_p50_seconds").ok().flatten(),
            "delivery_p95_seconds_24h": row.try_get::<Option<f64>, _>("delivery_p95_seconds").ok().flatten()
        },
        "subscriptions": subscription_counts
    })))
}

async fn retry_event(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    axum::extract::Path(event_id): axum::extract::Path<i64>,
) -> Result<StatusCode, StatusCode> {
    if !authorized(&state, &headers) { return Err(StatusCode::UNAUTHORIZED); }
    let result = sqlx::query("UPDATE event_outbox SET status='pending', attempts=0, next_attempt_at=NOW(), locked_at=NULL, last_error=NULL WHERE id=$1 AND status='dead'")
        .bind(event_id).execute(&state.db).await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if result.rows_affected() == 0 { return Err(StatusCode::NOT_FOUND); }
    state.delivery_notify.notify_one();
    Ok(StatusCode::ACCEPTED)
}

pub(crate) async fn persist_video(state: &AppState, video: websub::VideoEntry, source: &str, enqueue: bool, expected_verify_token: Option<String>, expected_secret: Option<String>, expected_rss_generation: Option<i64>) -> anyhow::Result<()> {
    let mut tx = state.db.begin().await?;
    let subscription_state = sqlx::query_scalar::<_, String>(
        "SELECT state FROM websub_subscriptions
         WHERE channel_id = $1
           AND ($2::TEXT IS NULL OR verify_token IS NOT DISTINCT FROM $2)
           AND ($3::TEXT IS NULL OR secret IS NOT DISTINCT FROM $3)
           AND state IN ('active', 'pending')
           AND ($4::BIGINT IS NULL OR rss_lease_generation = $4)
         FOR SHARE"
    )
    .bind(&video.channel_id)
    .bind(&expected_verify_token)
    .bind(&expected_secret)
    .bind(expected_rss_generation)
    .fetch_optional(&mut *tx)
    .await?;
    if subscription_state.is_none() {
        tx.rollback().await?;
        return Ok(());
    }
    let inserted = sqlx::query("INSERT INTO youtube_videos (video_id,channel_id,channel_title,title,published_at,updated_at,first_seen_at) VALUES ($1,$2,$3,$4,$5,$6,NOW()) ON CONFLICT(video_id) DO NOTHING")
        .bind(&video.video_id).bind(&video.channel_id).bind(&video.channel_title)
        .bind(&video.title).bind(video.published_at.clone()).bind(video.updated_at.clone())
        .execute(&mut *tx).await?.rows_affected() > 0;
    if inserted && enqueue {
        let event = VideoEvent {
            event: "youtube.video.published".into(), video_id: video.video_id.clone(),
            channel_id: video.channel_id.clone(), channel_title: video.channel_title.clone(),
            title: video.title.clone(), url: format!("https://www.youtube.com/watch?v={}", video.video_id),
            published_at: video.published_at.clone(), source: source.into(),
        };
        sqlx::query("INSERT INTO event_outbox(video_id,payload) VALUES($1,$2)")
            .bind(&video.video_id).bind(serde_json::to_value(event)?).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    if inserted && enqueue {
        state.delivery_notify.notify_one();
    }
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = term.recv() => {} }
        } else { let _ = tokio::signal::ctrl_c().await; }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
    info!("shutdown signal received");
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_youtube_channel_ids() {
        for id in ["UC1234567890", "UCabcdefghij_123"] {
            assert!(id.starts_with("UC") && id.len() >= 10 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'));
        }
        assert!(!"not-a-channel".starts_with("UC"));
    }
}
