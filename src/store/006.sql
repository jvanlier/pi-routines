CREATE TABLE maintenance (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    mode TEXT NOT NULL CHECK (mode IN ('running', 'paused', 'quarantined'))
) STRICT;
INSERT INTO maintenance VALUES (1, 'running');
