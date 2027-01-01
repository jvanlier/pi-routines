CREATE TABLE sources (
    alias TEXT PRIMARY KEY NOT NULL,
    repository BLOB NOT NULL UNIQUE,
    revision TEXT NOT NULL,
    generation INTEGER NOT NULL
) STRICT;

CREATE TABLE routines (
    source TEXT NOT NULL REFERENCES sources(alias),
    name TEXT NOT NULL,
    schedule TEXT NOT NULL,
    timezone TEXT NOT NULL,
    definition TEXT NOT NULL,
    activated_at INTEGER NOT NULL,
    PRIMARY KEY (source, name)
) STRICT;

-- Keep the high-water mark independently of deployments and history retention.
CREATE TABLE checkpoints (
    source TEXT NOT NULL REFERENCES sources(alias),
    name TEXT NOT NULL,
    tick INTEGER NOT NULL,
    PRIMARY KEY (source, name)
) STRICT;

CREATE TABLE executions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    source TEXT NOT NULL REFERENCES sources(alias),
    name TEXT NOT NULL,
    revision TEXT NOT NULL,
    definition TEXT NOT NULL,
    schedule TEXT NOT NULL,
    timezone TEXT NOT NULL,
    tick INTEGER CHECK (tick IS NULL OR tick = reference_at),
    reference_at INTEGER NOT NULL,
    claimed_at INTEGER NOT NULL,
    status INTEGER NOT NULL CHECK (status BETWEEN 0 AND 8),
    unresolved INTEGER NOT NULL DEFAULT 0 CHECK (unresolved IN (0, 1) AND (unresolved = 0 OR status = 5)),
    blocked_by INTEGER,
    intent_at INTEGER,
    prompt_digest TEXT,
    terminal_ref TEXT,
    process_ref TEXT,
    session_ref TEXT,
    finalized_at INTEGER,
    CHECK ((intent_at IS NULL) = (prompt_digest IS NULL)),
    CHECK (unresolved = 0 OR intent_at IS NOT NULL),
    UNIQUE (source, name, tick)
) STRICT;

CREATE UNIQUE INDEX exclusive_execution ON executions(source, name)
    WHERE status IN (0, 1, 2, 3) OR unresolved = 1;

CREATE TABLE events (
    execution INTEGER NOT NULL REFERENCES executions(id) ON DELETE CASCADE,
    sequence INTEGER NOT NULL CHECK (sequence > 0),
    turn INTEGER,
    at INTEGER NOT NULL,
    kind TEXT NOT NULL,
    value TEXT,
    detail TEXT NOT NULL,
    PRIMARY KEY (execution, sequence)
) STRICT;

CREATE TABLE notifications (
    execution INTEGER NOT NULL REFERENCES executions(id) ON DELETE CASCADE,
    kind INTEGER NOT NULL CHECK (kind BETWEEN 0 AND 3),
    episode INTEGER NOT NULL CHECK ((kind IN (0, 1) AND episode > 0) OR (kind IN (2, 3) AND episode = 0)),
    attempted_at INTEGER NOT NULL,
    state INTEGER NOT NULL DEFAULT 0 CHECK (state BETWEEN 0 AND 2),
    PRIMARY KEY (execution, kind, episode)
) STRICT;
