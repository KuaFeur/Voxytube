ALTER TABLE websub_subscriptions
    ADD COLUMN IF NOT EXISTS rss_lease_generation BIGINT NOT NULL DEFAULT 0,
    ADD COLUMN IF NOT EXISTS subscription_lease_generation BIGINT NOT NULL DEFAULT 0;

-- Each successful claim advances a monotonic generation. Workers must include
-- the generation they received in every subsequent write, preventing an
-- expired worker from overwriting the result of a newer lease holder.
