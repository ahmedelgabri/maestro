PRAGMA journal_mode = WAL;

CREATE TABLE IF NOT EXISTS sessions (
    key TEXT PRIMARY KEY,
    cwd TEXT NOT NULL,
    source TEXT NOT NULL,
    modified TEXT NOT NULL,
    size INTEGER NOT NULL,
    indexed INTEGER NOT NULL,
    fingerprint INTEGER NOT NULL,
    leaf TEXT
);

CREATE TABLE IF NOT EXISTS entries (
    session TEXT NOT NULL,
    id TEXT NOT NULL,
    parent TEXT,
    start INTEGER NOT NULL,
    bytes INTEGER NOT NULL,
    visible INTEGER NOT NULL,
    position INTEGER,
    PRIMARY KEY (session, id)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS edits (
    session TEXT NOT NULL,
    id TEXT NOT NULL,
    PRIMARY KEY (session, id)
) WITHOUT ROWID;

CREATE UNIQUE INDEX IF NOT EXISTS active_messages ON entries(session, position)
    WHERE position IS NOT NULL;
