ALTER TABLE executions ADD COLUMN dispatch_started INTEGER NOT NULL DEFAULT 0;
ALTER TABLE executions ADD COLUMN dispatch_scope TEXT;
ALTER TABLE executions ADD COLUMN guest_identity TEXT;
ALTER TABLE executions ADD COLUMN desktop_identity TEXT;
ALTER TABLE executions ADD COLUMN monitor_cursor TEXT;
ALTER TABLE executions ADD COLUMN outcome_repaired INTEGER NOT NULL DEFAULT 0;
-- Old launchers did not fence the external call. Intent alone is ambiguous.
UPDATE executions SET dispatch_started = 1 WHERE intent_at IS NOT NULL;
