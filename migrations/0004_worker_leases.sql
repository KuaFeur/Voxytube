ALTER TABLE websub_subscriptions
    ADD COLUMN IF NOT EXISTS rss_locked_until TIMESTAMPTZ,
    ADD COLUMN IF NOT EXISTS subscription_locked_until TIMESTAMPTZ;

CREATE INDEX IF NOT EXISTS idx_websub_rss_due
    ON websub_subscriptions (next_poll_at, channel_id)
    WHERE state IN ('active', 'pending');

CREATE INDEX IF NOT EXISTS idx_websub_subscription_due
    ON websub_subscriptions (lease_expires_at, updated_at, channel_id)
    WHERE state IN ('pending', 'active', 'unsubscribing');
