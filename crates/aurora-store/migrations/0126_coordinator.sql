-- The coordinator of a project: the owner's switch and daily limit. A project
-- without a row has it off. `user_id` is who its changes are made as.
CREATE TABLE coordinator (
    project_id  INTEGER PRIMARY KEY REFERENCES project (id),
    state       TEXT NOT NULL CHECK (state IN ('off', 'on', 'paused')),
    daily_limit INTEGER NOT NULL CHECK (daily_limit BETWEEN 0 AND 1000),
    user_id     INTEGER NOT NULL REFERENCES user (id),
    updated     INTEGER NOT NULL
);

-- The cards it queued. A card is taken once per cycle, so one that failed or
-- was moved back is not started again and again. `run_id` is the run it
-- started, absent when the card needed none.
CREATE TABLE coordinator_pick (
    cycle_id INTEGER NOT NULL REFERENCES cycle (id),
    issue_id INTEGER NOT NULL REFERENCES issue (id),
    picked   INTEGER NOT NULL,
    run_id   INTEGER REFERENCES run (id),
    PRIMARY KEY (cycle_id, issue_id)
);

CREATE INDEX coordinator_pick_by_run ON coordinator_pick (run_id);
