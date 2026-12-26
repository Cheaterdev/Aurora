-- A team placed on a worker has its base built there (see `remote_base_builds.rs`):
-- the build waits `queued` until a worker claims it under a lease. The states
-- are checked by the table, so it is made again.
CREATE TABLE team_base_build_new (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    team_user_id   INTEGER NOT NULL REFERENCES user (id),
    project_id     INTEGER NOT NULL REFERENCES project (id),
    agent_id       INTEGER NOT NULL,
    state          TEXT NOT NULL
                   CHECK (state IN ('queued', 'running', 'succeeded', 'failed', 'canceled',
                                    'interrupted')),
    reason         TEXT,
    message        TEXT NOT NULL,
    standing_mark  TEXT NOT NULL,
    engine         TEXT NOT NULL,
    commit_id      TEXT,
    tokens         INTEGER,
    cost_micros    INTEGER,
    input_tokens   INTEGER,
    output_tokens  INTEGER,
    duration_ms    INTEGER,
    exit_code      INTEGER,
    base_id        INTEGER,
    boot_id        TEXT NOT NULL,
    pid            INTEGER,
    pid_started_at INTEGER,
    started_by     INTEGER NOT NULL REFERENCES user (id),
    started_at     INTEGER NOT NULL,
    finished_at    INTEGER,
    on_worker      INTEGER NOT NULL DEFAULT 0,
    worker_id      INTEGER,
    lease_id       TEXT,
    lease_until    INTEGER,
    claimed_at     INTEGER,
    -- The folder on the worker that holds the session.
    folder         TEXT,
    output_offset     INTEGER,
    output_file_bytes INTEGER
);

INSERT INTO team_base_build_new (id, team_user_id, project_id, agent_id, state, reason, message,
    standing_mark, engine, commit_id, tokens, cost_micros, input_tokens, output_tokens,
    duration_ms, exit_code, base_id, boot_id, pid, pid_started_at, started_by, started_at,
    finished_at)
SELECT id, team_user_id, project_id, agent_id, state, reason, message, standing_mark, engine,
    commit_id, tokens, cost_micros, input_tokens, output_tokens, duration_ms, exit_code, base_id,
    boot_id, pid, pid_started_at, started_by, started_at, finished_at
FROM team_base_build;

DROP TABLE team_base_build;
ALTER TABLE team_base_build_new RENAME TO team_base_build;

CREATE UNIQUE INDEX team_base_build_running
    ON team_base_build (team_user_id, project_id) WHERE state IN ('queued', 'running');

CREATE INDEX team_base_build_of ON team_base_build (team_user_id, project_id, id);

-- The worker whose machine holds a base's session; NULL: the server's own.
ALTER TABLE team_base ADD COLUMN worker_id INTEGER;

-- Whether the worker's program can build a base, as its polls say.
ALTER TABLE workers ADD COLUMN builds_bases INTEGER NOT NULL DEFAULT 0;
