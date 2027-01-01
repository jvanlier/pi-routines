ALTER TABLE executions ADD COLUMN wrapper_redeemed INTEGER NOT NULL DEFAULT 0
    CHECK (wrapper_redeemed IN (0, 1) AND (wrapper_redeemed = 0 OR intent_at IS NOT NULL));
