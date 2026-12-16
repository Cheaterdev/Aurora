-- The last planner run of an idea that ended without asking or proposing while
-- the idea still waited for its planner: one row per idea, replaced by the next
-- such run, removed once planning goes on.
CREATE TABLE idea_planner_attention (
    idea_id INTEGER PRIMARY KEY REFERENCES idea (id),
    run_id  INTEGER NOT NULL REFERENCES run (id),
    outcome TEXT NOT NULL CHECK (outcome IN ('failed', 'interrupted', 'canceled', 'empty')),
    reason  TEXT NOT NULL,
    created INTEGER NOT NULL
) STRICT;
