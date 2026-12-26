-- A build of a team's base (see `team_base_build.rs`). It has no card, so it is
-- not a row of `run`, but it counts against the same limits while it goes.
-- `agent_id` is no foreign key: the record stays when the team is removed.
CREATE TABLE team_base_build (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    team_user_id   INTEGER NOT NULL REFERENCES user (id),
    project_id     INTEGER NOT NULL REFERENCES project (id),
    agent_id       INTEGER NOT NULL,
    state          TEXT NOT NULL
                   CHECK (state IN ('running', 'succeeded', 'failed', 'canceled', 'interrupted')),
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
    finished_at    INTEGER
);

CREATE UNIQUE INDEX team_base_build_running
    ON team_base_build (team_user_id, project_id) WHERE state = 'running';

CREATE INDEX team_base_build_of ON team_base_build (team_user_id, project_id, id);
