use crate::{persist_video, websub, AppState};
use chrono::{DateTime, Utc};
use sqlx::FromRow;
use std::time::Duration;
use tracing::{error, info, warn};

const RSS_BATCH_SIZE: i64 = 12;
const RSS_BODY_LIMIT: usize = 1024 * 1024;
const DELIVERY_IDLE_POLL: Duration = Duration::from_millis(500);

#[derive(FromRow)]
struct SubscriptionJob {
    channel_id: String,
    state: String,
    verify_token: Option<String>,
    lease_generation: i64,
    failures: i32,
}

#[derive(FromRow)]
struct RssJob {
    channel_id: String,
    topic_url: String,
    etag: Option<String>,
    last_modified: Option<String>,
    created_at: DateTime<Utc>,
    verify_token: Option<String>,
    lease_generation: i64,
}

#[derive(FromRow)]
struct DeliveryJob {
    id: i64,
    payload: serde_json::Value,
    attempts: i32,
}

pub async fn subscription_worker(state: AppState) {
    let mut interval = tokio::time::interval(Duration::from_secs(2));
    let mut shutdown = state.shutdown_rx.clone();
    loop {
        if *shutdown.borrow() { break; }
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = interval.tick() => {},
        }
        let jobs = sqlx::query_as::<_, SubscriptionJob>(
            "WITH due AS (
                SELECT channel_id
                FROM websub_subscriptions
                WHERE (
                    (subscription_next_attempt_at IS NOT NULL AND subscription_next_attempt_at <= NOW())
                    OR (subscription_next_attempt_at IS NULL AND (
                        (state = 'pending' AND updated_at < NOW() - INTERVAL '4 minutes')
                        OR (state = 'active' AND (lease_expires_at IS NULL OR lease_expires_at < NOW() + INTERVAL '12 hours')
                            AND updated_at < NOW() - INTERVAL '4 minutes')
                        OR (state = 'unsubscribing' AND updated_at < NOW() - INTERVAL '4 minutes')
                    ))
                )
                AND (subscription_locked_until IS NULL OR subscription_locked_until < NOW())
                ORDER BY updated_at, channel_id
                FOR UPDATE SKIP LOCKED
                LIMIT 10
            )
            UPDATE websub_subscriptions AS subscriptions
            SET subscription_locked_until = NOW() + INTERVAL '1 minute',
                subscription_lease_generation = subscriptions.subscription_lease_generation + 1,
                -- Rotate the Hub challenge token on every attempt so a delayed
                -- challenge from an older request cannot activate this lease.
                verify_token = gen_random_uuid()::text,
                -- A token rotation also invalidates any RSS task holding the
                -- previous subscription snapshot.
                rss_locked_until = NULL,
                rss_lease_generation = subscriptions.rss_lease_generation + 1
            FROM due
            WHERE subscriptions.channel_id = due.channel_id
            RETURNING subscriptions.channel_id, subscriptions.state, subscriptions.verify_token,
                      subscriptions.subscription_lease_generation AS lease_generation, subscriptions.subscription_failures AS failures"
        )
        .fetch_all(&state.db)
        .await;

        let jobs = match jobs {
            Ok(jobs) => jobs,
            Err(err) => {
                error!(error = %err, "failed to claim WebSub subscription jobs");
                continue;
            }
        };
        if jobs.is_empty() {
            continue;
        }

        let mut tasks = tokio::task::JoinSet::new();
        for job in jobs {
            let worker_state = state.clone();
            tasks.spawn(async move {
                request_subscription(&worker_state, &job.channel_id, &job.state, job.verify_token, job.lease_generation, job.failures).await;
            });
        }
        while let Some(result) = tasks.join_next().await {
            if let Err(err) = result {
                error!(error = %err, "WebSub subscription task panicked");
            }
        }
    }
}

async fn request_subscription(
    state: &AppState,
    channel_id: &str,
    current_state: &str,
    verify: Option<String>,
    lease_generation: i64,
    failures: i32,
) {
    let row = sqlx::query(
        "SELECT topic_url, secret FROM websub_subscriptions
         WHERE channel_id = $1 AND state = $2 AND verify_token IS NOT DISTINCT FROM $3
           AND subscription_lease_generation = $4"
    )
    .bind(channel_id)
    .bind(current_state)
    .bind(&verify)
    .bind(lease_generation)
    .fetch_optional(&state.db)
    .await;

    let row = match row {
        Ok(Some(row)) => row,
        Ok(None) => return,
        Err(err) => {
            error!(channel_id, error = %err, "failed to load WebSub subscription");
            release_subscription_lock(state, channel_id, Some(err.to_string()), current_state, verify.clone(), lease_generation, subscription_retry_delay(failures, None, 0)).await;
            return;
        }
    };

    let topic: String = match sqlx::Row::try_get(&row, "topic_url") {
        Ok(value) => value,
        Err(err) => {
            let delay = subscription_retry_delay(failures, None, (rand::random::<u64>() % 20) as i64);
            release_subscription_lock(state, channel_id, Some(err.to_string()), current_state, verify.clone(), lease_generation, delay).await;
            return;
        }
    };
    let secret: Option<String> = sqlx::Row::try_get(&row, "secret").ok().flatten();
    let mode = if current_state == "unsubscribing" { "unsubscribe" } else { "subscribe" };

    let mut form = vec![
        ("hub.callback", state.config.callback_url.as_str()),
        ("hub.mode", mode),
        ("hub.topic", topic.as_str()),
        ("hub.verify", "async"),
        ("hub.lease_seconds", "864000"),
    ];
    if let Some(value) = verify.as_deref() {
        form.push(("hub.verify_token", value));
    }
    if let Some(value) = secret.as_deref() {
        form.push(("hub.secret", value));
    }

    let result = state.http.post(&state.config.hub_url)
        .timeout(Duration::from_secs(12))
        .form(&form)
        .send()
        .await;

    match result {
        Ok(response) if response.status().is_success() => {
            let update = sqlx::query(
                "UPDATE websub_subscriptions
                 SET updated_at = NOW(), last_error = NULL, subscription_locked_until = NULL,
                     subscription_failures = 0, subscription_next_attempt_at = NULL
                 WHERE channel_id = $1
                   AND state = $2
                   AND verify_token IS NOT DISTINCT FROM $3
                   AND subscription_lease_generation = $4"
            ).bind(channel_id).bind(current_state).bind(&verify).bind(lease_generation).execute(&state.db).await;
            if let Err(err) = update {
                error!(channel_id, error = %err, "failed to record accepted WebSub request");
            }
            info!(channel_id, mode, "WebSub request accepted by hub");
        }
        Ok(response) => {
            let retry_after = response.headers().get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| parse_retry_after(value, Utc::now()));
            let delay = subscription_retry_delay(failures, retry_after, (rand::random::<u64>() % 20) as i64);
            let message = format!("hub returned HTTP {}", response.status());
            warn!(channel_id, mode, retry_in_seconds = delay, error = %message, "WebSub request failed");
            release_subscription_lock(state, channel_id, Some(message), current_state, verify.clone(), lease_generation, delay).await;
        }
        Err(err) => {
            let delay = subscription_retry_delay(failures, None, (rand::random::<u64>() % 20) as i64);
            warn!(channel_id, mode, retry_in_seconds = delay, error = %err, "WebSub request failed");
            release_subscription_lock(state, channel_id, Some(err.to_string()), current_state, verify.clone(), lease_generation, delay).await;
        }
    }
}

async fn release_subscription_lock(
    state: &AppState,
    channel_id: &str,
    message: Option<String>,
    current_state: &str,
    verify_token: Option<String>,
    lease_generation: i64,
    retry_delay: i64,
) {
    if let Err(err) = sqlx::query(
        "UPDATE websub_subscriptions
         SET subscription_locked_until = NULL, updated_at = NOW(), last_error = $2,
             subscription_failures = LEAST(subscription_failures + 1, 10),
             subscription_next_attempt_at = NOW() + ($6 * INTERVAL '1 second')
         WHERE channel_id = $1
           AND state = $3
           AND verify_token IS NOT DISTINCT FROM $4
           AND subscription_lease_generation = $5"
    )
    .bind(channel_id)
    .bind(message)
    .bind(current_state)
    .bind(verify_token)
    .bind(lease_generation)
    .bind(retry_delay)
    .execute(&state.db)
    .await {
        error!(channel_id, error = %err, "failed to release WebSub subscription lock");
    }
}

pub async fn rss_worker(state: AppState) {
    let interval_seconds = state.config.rss_interval_seconds.max(60);
    let mut interval = tokio::time::interval(Duration::from_secs(2));
    let mut shutdown = state.shutdown_rx.clone();

    loop {
        if *shutdown.borrow() { break; }
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = interval.tick() => {},
        }
        let jobs = sqlx::query_as::<_, RssJob>(
            "WITH due AS (
                SELECT channel_id
                FROM websub_subscriptions
                WHERE state IN ('active', 'pending')
                  AND (next_poll_at IS NULL OR next_poll_at <= NOW())
                  AND (rss_locked_until IS NULL OR rss_locked_until < NOW())
                ORDER BY next_poll_at NULLS FIRST, channel_id
                FOR UPDATE SKIP LOCKED
                LIMIT $1
            )
            UPDATE websub_subscriptions AS subscriptions
            SET rss_locked_until = NOW() + INTERVAL '90 seconds',
                rss_lease_generation = subscriptions.rss_lease_generation + 1
            FROM due
            WHERE subscriptions.channel_id = due.channel_id
            RETURNING subscriptions.channel_id, subscriptions.topic_url,
                      subscriptions.etag, subscriptions.last_modified, subscriptions.created_at, subscriptions.verify_token,
                      subscriptions.rss_lease_generation AS lease_generation"
        )
        .bind(RSS_BATCH_SIZE)
        .fetch_all(&state.db)
        .await;

        let jobs = match jobs {
            Ok(jobs) => jobs,
            Err(err) => {
                error!(error = %err, "RSS scheduler failed to claim due feeds");
                continue;
            }
        };
        if jobs.is_empty() {
            continue;
        }

        let mut tasks = tokio::task::JoinSet::new();
        for job in jobs {
            let worker_state = state.clone();
            tasks.spawn(async move {
                process_rss_feed(worker_state, job, interval_seconds).await;
            });
        }
        while let Some(result) = tasks.join_next().await {
            if let Err(err) = result {
                error!(error = %err, "RSS feed task panicked");
            }
        }
    }
}

async fn process_rss_feed(state: AppState, job: RssJob, interval_seconds: u64) {
    let mut request = state.http.get(&job.topic_url)
        .timeout(Duration::from_secs(12));
    if let Some(etag) = job.etag.as_deref() {
        request = request.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    if let Some(modified) = job.last_modified.as_deref() {
        request = request.header(reqwest::header::IF_MODIFIED_SINCE, modified);
    }

    let response = match request.send().await {
        Ok(response) => response,
        Err(err) => {
            record_rss_failure(&state, &job.channel_id, job.verify_token.clone(), job.lease_generation, err.to_string()).await;
            return;
        }
    };

    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        let result = sqlx::query(
            "UPDATE websub_subscriptions
             SET poll_failures = 0, last_error = NULL,
                 next_poll_at = NOW() + ($2 * INTERVAL '1 second'),
                 rss_locked_until = NULL
             WHERE channel_id = $1 AND verify_token IS NOT DISTINCT FROM $3
               AND state IN ('active', 'pending')
               AND rss_lease_generation = $4"
        )
        .bind(&job.channel_id)
        .bind(interval_seconds as i64)
        .bind(&job.verify_token)
        .bind(job.lease_generation)
        .execute(&state.db)
        .await;
        if let Err(err) = result {
            error!(channel_id = %job.channel_id, error = %err, "failed to schedule next RSS poll");
        }
        return;
    }

    if !response.status().is_success() {
        record_rss_failure(&state, &job.channel_id, job.verify_token.clone(), job.lease_generation, format!("RSS HTTP {}", response.status())).await;
        return;
    }

    if response.content_length().is_some_and(|length| length > RSS_BODY_LIMIT as u64) {
        record_rss_failure(&state, &job.channel_id, job.verify_token.clone(), job.lease_generation, "RSS response exceeded 1 MiB".into()).await;
        return;
    }

    let new_etag = response.headers().get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok()).map(str::to_owned);
    let new_modified = response.headers().get(reqwest::header::LAST_MODIFIED)
        .and_then(|value| value.to_str().ok()).map(str::to_owned);

    let mut response = response;
    let mut body = Vec::with_capacity(response.content_length().unwrap_or(0).min(RSS_BODY_LIMIT as u64) as usize);
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len().saturating_add(chunk.len()) > RSS_BODY_LIMIT {
                    record_rss_failure(&state, &job.channel_id, job.verify_token.clone(), job.lease_generation, "RSS response exceeded 1 MiB".into()).await;
                    return;
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(err) => {
                record_rss_failure(&state, &job.channel_id, job.verify_token.clone(), job.lease_generation, err.to_string()).await;
                return;
            }
        }
    }

    let xml = match std::str::from_utf8(&body) {
        Ok(xml) => xml,
        Err(err) => {
            record_rss_failure(&state, &job.channel_id, job.verify_token.clone(), job.lease_generation, err.to_string()).await;
            return;
        }
    };

    let videos = match websub::parse_atom_entries(xml) {
        Ok(videos) => videos,
        Err(err) => {
            record_rss_failure(&state, &job.channel_id, job.verify_token.clone(), job.lease_generation, err.to_string()).await;
            return;
        }
    };

    for video in videos {
        if video.channel_id != job.channel_id {
            continue;
        }
        // Unknown publication dates must not silently poison deduplication:
        // a later WebSub delivery would otherwise be discarded as a duplicate.
        let should_enqueue = should_enqueue_rss_video(video.published_at.clone(), video.updated_at.clone(), job.created_at.clone());
        if let Err(err) = persist_video(&state, video, "rss", should_enqueue, job.verify_token.clone(), None, Some(job.lease_generation)).await {
            error!(channel_id = %job.channel_id, error = %err, "failed to persist RSS video");
            record_rss_failure(&state, &job.channel_id, job.verify_token.clone(), job.lease_generation, err.to_string()).await;
            return;
        }
    }

    let result = sqlx::query(
        "UPDATE websub_subscriptions
         SET etag = COALESCE($2, etag), last_modified = COALESCE($3, last_modified),
             poll_failures = 0, last_error = NULL,
             next_poll_at = NOW() + ($4 * INTERVAL '1 second'),
             rss_locked_until = NULL
         WHERE channel_id = $1 AND verify_token IS NOT DISTINCT FROM $5
           AND state IN ('active', 'pending')
           AND rss_lease_generation = $6"
    )
    .bind(&job.channel_id)
    .bind(new_etag)
    .bind(new_modified)
    .bind(interval_seconds as i64)
    .bind(&job.verify_token)
    .bind(job.lease_generation)
    .execute(&state.db)
    .await;

    if let Err(err) = result {
        error!(channel_id = %job.channel_id, error = %err, "failed to update RSS feed cursor");
    }
}

async fn record_rss_failure(state: &AppState, channel_id: &str, verify_token: Option<String>, lease_generation: i64, message: String) {
    let result = sqlx::query(
        "UPDATE websub_subscriptions
         SET poll_failures = LEAST(poll_failures + 1, 10),
             last_error = $2,
             next_poll_at = NOW() + LEAST(3600, (30 * power(2, LEAST(poll_failures, 7)))::int) * INTERVAL '1 second',
             rss_locked_until = NULL
         WHERE channel_id = $1 AND verify_token IS NOT DISTINCT FROM $3
           AND state IN ('active', 'pending')
           AND rss_lease_generation = $4"
    )
    .bind(channel_id)
    .bind(&message)
    .bind(verify_token)
    .bind(lease_generation)
    .execute(&state.db)
    .await;

    if let Err(err) = result {
        error!(channel_id, error = %err, "failed to record RSS failure");
    } else {
        warn!(channel_id, error = %message, "RSS feed will be retried with backoff");
    }
}

pub async fn delivery_worker(state: AppState, worker_id: usize) {
    let mut shutdown = state.shutdown_rx.clone();
    loop {
        if *shutdown.borrow() { break; }
        if state.config.webhook_url.is_empty() {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {},
            }
            continue;
        }

        let job = sqlx::query_as::<_, DeliveryJob>(
            "WITH candidate AS (
                SELECT id
                FROM event_outbox
                WHERE (
                    status = 'pending'
                    OR (status = 'processing' AND (locked_at IS NULL OR locked_at < NOW() - INTERVAL '2 minutes'))
                )
                  AND next_attempt_at <= NOW()
                ORDER BY id
                FOR UPDATE SKIP LOCKED
                LIMIT 1
            )
            UPDATE event_outbox AS events
            SET status = 'processing', locked_at = NOW(), attempts = attempts + 1
            FROM candidate
            WHERE events.id = candidate.id
            RETURNING events.id, events.payload, events.attempts"
        )
        .fetch_optional(&state.db)
        .await;

        let job = match job {
            Ok(job) => job,
            Err(err) => {
                error!(worker_id, error = %err, "delivery worker failed to claim event");
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                }
                continue;
            }
        };

        let Some(job) = job else {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = state.delivery_notify.notified() => {},
                _ = tokio::time::sleep(DELIVERY_IDLE_POLL) => {},
            }
            continue;
        };

        deliver_event(&state, worker_id, job).await;
    }
}

async fn deliver_event(state: &AppState, worker_id: usize, job: DeliveryJob) {
    let mut request = state.http.post(&state.config.webhook_url)
        .timeout(Duration::from_secs(8))
        .header("Idempotency-Key", format!("voxytube-{}", job.id))
        .json(&job.payload);

    if let Some(token) = &state.config.webhook_token {
        request = request.bearer_auth(token);
    }

    match request.send().await {
        Ok(response) if response.status().is_success() => {
            match sqlx::query(
                "UPDATE event_outbox
                 SET status = 'delivered', delivered_at = NOW(), last_error = NULL, locked_at = NULL
                 WHERE id = $1 AND status = 'processing' AND attempts = $2"
            )
            .bind(job.id)
            .bind(job.attempts)
            .execute(&state.db)
            .await {
                Ok(result) if result.rows_affected() == 1 => {
                    info!(worker_id, event_id = job.id, "event delivered to destination");
                }
                Ok(_) => {
                    warn!(worker_id, event_id = job.id, attempt = job.attempts, "ignored stale webhook delivery result");
                }
                Err(err) => {
                    error!(worker_id, event_id = job.id, error = %err, "failed to mark webhook event delivered");
                }
            }
        }
        Ok(response) => {
            let retry_after = response.headers().get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| parse_retry_after(value, Utc::now()));
            let message = format!("destination endpoint returned HTTP {}", response.status());
            schedule_delivery_retry(state, worker_id, job, message, retry_after).await;
        }
        Err(err) => {
            schedule_delivery_retry(state, worker_id, job, err.to_string(), None).await;
        }
    }
}

async fn schedule_delivery_retry(
    state: &AppState,
    worker_id: usize,
    job: DeliveryJob,
    message: String,
    retry_after: Option<i64>,
) {
    let jitter = rand::random::<u64>() % 900;
    let delay = delivery_retry_delay(job.attempts, retry_after, jitter as i64);
    let status = if job.attempts >= 20 { "dead" } else { "pending" };

    match sqlx::query(
        "UPDATE event_outbox
         SET status = $2, last_error = $3,
             next_attempt_at = NOW() + ($4 * INTERVAL '1 second'),
             locked_at = NULL
         WHERE id = $1 AND status = 'processing' AND attempts = $5"
    )
    .bind(job.id)
    .bind(status)
    .bind(&message)
    .bind(delay)
    .bind(job.attempts)
    .execute(&state.db)
    .await {
        Ok(result) if result.rows_affected() == 1 => {
            warn!(worker_id, event_id = job.id, status, delay_seconds = delay, error = %message, "webhook delivery failed");
        }
        Ok(_) => {
            warn!(worker_id, event_id = job.id, attempt = job.attempts, "ignored stale webhook retry result");
        }
        Err(err) => {
            error!(worker_id, event_id = job.id, error = %err, "failed to schedule webhook retry");
        }
    }
}


fn subscription_retry_delay(failures: i32, retry_after: Option<i64>, jitter: i64) -> i64 {
    if let Some(retry_after) = retry_after {
        return retry_after.clamp(1, 3600);
    }
    let exponent = failures.clamp(0, 8) as u32;
    let base_delay = (15_i64 * 2_i64.pow(exponent)).min(3600);
    base_delay.saturating_add(jitter.clamp(0, base_delay / 4)).min(3600)
}

fn should_enqueue_rss_video(
    published_at: Option<DateTime<Utc>>,
    updated_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
) -> bool {
    published_at.or(updated_at).map(|date| date >= created_at).unwrap_or(true)
}

fn parse_retry_after(value: &str, now: DateTime<Utc>) -> Option<i64> {
    if let Ok(seconds) = value.trim().parse::<i64>() {
        return Some(seconds.clamp(1, 3600));
    }
    DateTime::parse_from_rfc2822(value).ok().map(|date| {
        date.with_timezone(&Utc).signed_duration_since(now).num_seconds().clamp(1, 3600)
    })
}

fn delivery_retry_delay(attempts: i32, retry_after: Option<i64>, jitter: i64) -> i64 {
    if let Some(retry_after) = retry_after {
        return retry_after.clamp(1, 3600);
    }
    let exponent = attempts.clamp(1, 10) as u32;
    let base_delay = (5_i64 * 2_i64.pow(exponent)).min(3600);
    base_delay.saturating_add(jitter.clamp(0, base_delay / 4)).min(3600)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn subscription_retry_backoff_is_bounded_and_honors_retry_after() {
        assert_eq!(subscription_retry_delay(0, None, 0), 15);
        assert_eq!(subscription_retry_delay(3, None, 10), 130);
        assert_eq!(subscription_retry_delay(20, None, 10_000), 3600);
        assert_eq!(subscription_retry_delay(2, Some(90), 0), 90);
        assert_eq!(subscription_retry_delay(2, Some(7200), 0), 3600);
    }

    #[test]
    fn unknown_rss_dates_are_not_silently_discarded() {
        let created = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        assert!(should_enqueue_rss_video(None, None, created));
    }

    #[test]
    fn rss_uses_updated_date_when_published_date_is_missing() {
        let created = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        let updated = Utc.with_ymd_and_hms(2026, 12, 2, 0, 0, 0).unwrap();
        assert!(should_enqueue_rss_video(None, Some(updated), created));
    }

    #[test]
    fn old_rss_entries_are_not_enqueued() {
        let created = Utc.with_ymd_and_hms(2026, 12, 2, 0, 0, 0).unwrap();
        let published = Utc.with_ymd_and_hms(2026, 11, 30, 0, 0, 0).unwrap();
        assert!(!should_enqueue_rss_video(Some(published), None, created));
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        let now = Utc.with_ymd_and_hms(2015, 10, 21, 7, 27, 0).unwrap();
        assert_eq!(parse_retry_after("120", now), Some(120));
        assert_eq!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT", now), Some(60));
        assert_eq!(parse_retry_after("invalid", now), None);
    }

    #[test]
    fn retry_backoff_is_bounded_and_honors_retry_after() {
        assert_eq!(delivery_retry_delay(1, None, 100), 12);
        assert_eq!(delivery_retry_delay(20, None, 10_000), 3600);
        assert_eq!(delivery_retry_delay(1, Some(7200), 0), 3600);
        assert_eq!(delivery_retry_delay(1, Some(0), 0), 1);
    }
}
