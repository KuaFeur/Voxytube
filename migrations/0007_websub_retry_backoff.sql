ALTER TABLE websub_subscriptions
    ADD COLUMN IF NOT EXISTS subscription_failures INTEGER NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS subscription_next_attempt_at TIMESTAMPTZ;

CREATE INDEX IF NOT EXISTS idx_websub_subscription_retry_due
    ON websub_subscriptions (subscription_next_attempt_at, updated_at, channel_id)
    WHERE state IN ('pending', 'active', 'unsubscribing');
