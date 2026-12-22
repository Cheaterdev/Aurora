-- A validation run: one test definition executed against one change revision.
-- `definition` is the whole definition as it was when the run was queued (JSON),
-- so editing or removing it changes no run; `definition_id` is therefore not a
-- foreign key. `pid` and `pid_started_at` let a restart end a command that
-- outlived the server. `output` is the last part of what the command printed.
CREATE TABLE validation_run (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id     INTEGER NOT NULL REFERENCES project (id) ON DELETE CASCADE,
    definition_id  INTEGER NOT NULL,
    definition     TEXT NOT NULL CHECK (json_valid(definition)),
    revision_id    INTEGER NOT NULL REFERENCES change_revision (id),
    state          TEXT NOT NULL
        CHECK (state IN ('queued', 'running', 'passed', 'failed', 'inconclusive')),
    requested_by   INTEGER NOT NULL REFERENCES user (id),
    created        INTEGER NOT NULL,
    started        INTEGER,
    finished       INTEGER,
    duration_ms    INTEGER,
    exit_code      INTEGER,
    note           TEXT,
    output         TEXT,
    output_cut     INTEGER NOT NULL DEFAULT 0,
    pid            INTEGER,
    pid_started_at INTEGER
);

CREATE INDEX validation_run_by_state ON validation_run (state, id);
CREATE INDEX validation_run_by_project ON validation_run (project_id, id);
CREATE INDEX validation_run_by_revision ON validation_run (revision_id, id);
