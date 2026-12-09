# VoxyTube operations

## First startup checklist

- Keep the Pelican server's `/home/container/data` directory persistent.
- Set `PUBLIC_CALLBACK_URL` to the public HTTPS callback ending in `/websub`.
- Set a unique `API_TOKEN` with at least 32 random characters.
- Set `WEBHOOK_URL` to the HTTP(S) endpoint that receives events. Set `WEBHOOK_TOKEN` if that endpoint requires Bearer authentication.
- Route the public callback URL to the allocated VoxyTube HTTP port through HTTPS.
- Do not expose PostgreSQL port 5432.

The first start initializes PostgreSQL and applies SQL migrations automatically. If `POSTGRES_PASSWORD` is empty, a random password is stored in `/home/container/data/.postgres_password`.

## Add a YouTube channel

```bash
curl -X POST "https://your-host.example/api/v1/channels" \
  -H "Authorization: Bearer $API_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"channel_id":"UCxxxxxxxxxxxxxxxxxxxxxx"}'
```

A `202 Accepted` means the subscription request is queued or already exists. The background worker contacts the WebSub Hub; it is not proof that YouTube has verified the subscription. Poll `GET /api/v1/channels` until the channel state is `active`.

## Backup and restore

The PostgreSQL cluster is stored in `/home/container/data/postgres`. Stop the Pelican server before taking a raw directory-level backup. Restore a raw backup by replacing that directory while the server is stopped.

For a logical backup while the server is running, execute inside the container:

```bash
gosu postgres pg_dump -Fc -d voxytube -f /tmp/voxytube.dump
cp /tmp/voxytube.dump /home/container/data/voxytube.dump
```

To restore a custom-format dump, place it in the persistent data directory, set `POSTGRES_RESTORE_FILE=/home/container/data/voxytube.dump` in the Egg, and start the server. The entrypoint restores it before starting Rust, assigns restored objects to the application database user, and creates a marker so the same dump is not applied on every restart. To deliberately apply that same dump again, stop the server and remove the matching `.restore_done.*` marker first. Keep an additional copy outside the container; a persistent volume is not a backup by itself.

## Operational metrics

The authenticated `GET /api/v1/metrics` endpoint returns database-backed queue and subscription metrics:

- Outbox counts for pending, processing, delivered, and dead events.
- Processing events whose lease is stale and the age of the oldest pending event.
- P50 and P95 delivery latency for events delivered in the last 24 hours.
- Subscription counts grouped by state.

Send the same `Authorization: Bearer $API_TOKEN` header used by the management API. Latency values measure time from outbox creation to successful delivery; they do not measure YouTube publication-to-webhook latency. Metrics are computed from PostgreSQL when requested, not exported as Prometheus metrics. Partial indexes keep state counts and the 24-hour delivery percentile reads focused on the relevant outbox rows as delivery history grows.

## Worker lease recovery

RSS polling and WebSub subscription jobs use PostgreSQL lease deadlines plus monotonic fencing generations. Every successful claim increments its generation. A worker must present the generation it received when persisting RSS entries, updating feed cursors, recording poll failures, or releasing a subscription lock. If its lease expires and another worker claims the job, writes from the older worker affect zero rows and cannot overwrite the newer worker's state.

A process crash leaves the lease to expire; the next scheduler pass can reclaim it. This fencing protects database state, but it cannot cancel an HTTP request already accepted by an external WebSub Hub. A late Hub challenge is separately checked against the current verification token and subscription state. Incoming video notifications are authenticated with the subscription's HMAC secret instead: rotating a Hub challenge token during renewal does not invalidate already-signed notifications, while replacing the subscription secret on re-registration rejects notifications from the previous subscription incarnation.

## Delivery semantics

VoxyTube persists a video and its outbox event in one PostgreSQL transaction. Delivery is at-least-once: a network timeout can occur after the receiver has accepted the request. The receiver should deduplicate using the `Idempotency-Key` header. Events that reach 20 failed attempts move to the `dead` state and require operator inspection.


WebSub Hub requests use a separate retry schedule from RSS polling. Failed Hub requests honor a valid `Retry-After` value (seconds or HTTP date); otherwise they use exponential backoff with jitter, starting at 15 seconds and capped at one hour. A successful Hub acceptance or verification resets the failure counter. A request accepted asynchronously is still given a four-minute verification grace period before it is retried.
