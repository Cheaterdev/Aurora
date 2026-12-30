-- The check of a top card's whole result, made when its last subtask is
-- completed. The row goes when a subtask is no longer completed.
CREATE TABLE whole_check (
    issue_id INTEGER PRIMARY KEY REFERENCES issue (id) ON DELETE CASCADE,
    state TEXT NOT NULL CHECK (state IN ('due', 'running', 'passed', 'failed')),
    -- No reference: old runs may be removed.
    run_id INTEGER,
    updated INTEGER NOT NULL
) STRICT;
