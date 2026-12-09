-- Keep operational outbox metrics index-backed as the delivery history grows.
-- Separate partial indexes let PostgreSQL count each state without scanning
-- unrelated rows, and bound delivery percentile reads to the requested window.
CREATE INDEX IF NOT EXISTS idx_event_outbox_pending_metrics
    ON event_outbox (created_at)
    WHERE status = 'pending';

CREATE INDEX IF NOT EXISTS idx_event_outbox_processing_metrics
    ON event_outbox (locked_at)
    WHERE status = 'processing';

CREATE INDEX IF NOT EXISTS idx_event_outbox_delivered_metrics
    ON event_outbox (delivered_at) INCLUDE (created_at)
    WHERE status = 'delivered';

CREATE INDEX IF NOT EXISTS idx_event_outbox_dead_metrics
    ON event_outbox (id)
    WHERE status = 'dead';

-- Match the workers' ORDER BY id claim path while excluding completed history.
CREATE INDEX IF NOT EXISTS idx_event_outbox_claim_order
    ON event_outbox (id) INCLUDE (next_attempt_at, locked_at)
    WHERE status IN ('pending', 'processing');
