-- The coordinator's model: which registered agent's program and model a call
-- uses (none: no model is ever called) and how many calls a day it may make.
ALTER TABLE coordinator ADD COLUMN model_agent_id INTEGER
    REFERENCES agent (id) ON DELETE SET NULL;
ALTER TABLE coordinator ADD COLUMN daily_calls INTEGER NOT NULL DEFAULT 10
    CHECK (daily_calls BETWEEN 0 AND 1000);

-- Every call and its conversation. A stopped card gets at most one call per
-- cycle. `message` is what the model was sent and `said` what it answered;
-- `outcome` is what became of each tool it named.
CREATE TABLE coordinator_call (
    id          INTEGER PRIMARY KEY,
    project_id  INTEGER NOT NULL REFERENCES project (id),
    kind        TEXT NOT NULL CHECK (kind IN ('stuck', 'question')),
    cycle_id    INTEGER REFERENCES cycle (id),
    issue_id    INTEGER REFERENCES issue (id),
    stopped_run_id INTEGER REFERENCES run (id),
    question    TEXT NOT NULL,
    state       TEXT NOT NULL CHECK (state IN ('queued', 'running', 'done', 'failed')),
    message     TEXT,
    said        TEXT,
    answer      TEXT,
    decision    TEXT,
    outcome     TEXT,
    error       TEXT,
    -- The run a retry decision started.
    run_id      INTEGER REFERENCES run (id),
    cost_micros INTEGER,
    created     INTEGER NOT NULL,
    finished    INTEGER
);

CREATE UNIQUE INDEX coordinator_call_stuck ON coordinator_call (cycle_id, issue_id)
    WHERE kind = 'stuck';
CREATE INDEX coordinator_call_by_project ON coordinator_call (project_id, created);
CREATE INDEX coordinator_call_open ON coordinator_call (state, id)
    WHERE state IN ('queued', 'running');
CREATE INDEX coordinator_call_by_run ON coordinator_call (run_id) WHERE run_id IS NOT NULL;

-- A card the coordinator proposed. It is made in the backlog with nobody doing
-- it, and waits for the owner to accept or refuse it.
CREATE TABLE coordinator_proposal (
    issue_id INTEGER PRIMARY KEY REFERENCES issue (id),
    call_id  INTEGER NOT NULL REFERENCES coordinator_call (id),
    state    TEXT NOT NULL CHECK (state IN ('waiting', 'accepted', 'refused')),
    created  INTEGER NOT NULL,
    decided  INTEGER
);

CREATE INDEX coordinator_proposal_waiting ON coordinator_proposal (issue_id)
    WHERE state = 'waiting';
