ALTER TABLE rounds ADD COLUMN input_rejected INTEGER NOT NULL DEFAULT 0 CHECK (input_rejected IN (0, 1));

CREATE TABLE session_summaries (
    session_id TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    through_round INTEGER NOT NULL,
    text TEXT NOT NULL
);

PRAGMA user_version = 2;
