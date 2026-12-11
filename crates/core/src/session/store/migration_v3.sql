CREATE TABLE tool_invocations (
    round_id TEXT NOT NULL REFERENCES rounds(id) ON DELETE CASCADE,
    step INTEGER NOT NULL CHECK (step > 0),
    ordinal INTEGER NOT NULL,
    call_id TEXT NOT NULL,
    batch_sequence INTEGER NOT NULL REFERENCES history(sequence) ON DELETE CASCADE,
    result_sequence INTEGER REFERENCES history(sequence) ON DELETE CASCADE,
    status TEXT NOT NULL CHECK (status IN (
        'pending', 'running', 'succeeded', 'failed', 'rejected', 'timed_out', 'cancelled', 'not_started'
    )),
    PRIMARY KEY (round_id, step, call_id),
    UNIQUE (round_id, step, ordinal)
);

PRAGMA user_version = 3;
