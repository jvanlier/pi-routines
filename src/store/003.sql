-- Legacy intents did not archive render inputs; NULL does not imply a rounded cutoff.
ALTER TABLE executions ADD COLUMN render_context TEXT
    CHECK (render_context IS NULL OR (intent_at IS NOT NULL AND json_valid(render_context)));
