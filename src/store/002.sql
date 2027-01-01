CREATE TABLE outcome_receivers (
    execution INTEGER PRIMARY KEY REFERENCES executions(id) ON DELETE CASCADE,
    channel TEXT NOT NULL UNIQUE,
    state TEXT NOT NULL
) STRICT;

-- Only independently observed, sanitized inputs; never store the guest payload.
CREATE TABLE outcome_inputs (
    execution INTEGER NOT NULL REFERENCES outcome_receivers(execution) ON DELETE CASCADE,
    sequence INTEGER NOT NULL CHECK (sequence > 0),
    input TEXT NOT NULL,
    PRIMARY KEY (execution, sequence)
) STRICT;
