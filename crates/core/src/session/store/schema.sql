CREATE TABLE sessions (
    id TEXT PRIMARY KEY NOT NULL,
    settings TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE rounds (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    id TEXT UNIQUE NOT NULL,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    request TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'completed', 'cancelled', 'failed')),
    error TEXT,
    UNIQUE (session_id, id)
);
CREATE TABLE history (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    round_id TEXT NOT NULL,
    payload TEXT NOT NULL,
    FOREIGN KEY (session_id, round_id) REFERENCES rounds(session_id, id) ON DELETE CASCADE
);
CREATE INDEX history_by_session ON history (session_id, sequence);
CREATE INDEX history_by_round ON history (session_id, round_id, sequence);
PRAGMA user_version = 1;
