-- A task's change: the work on one task as the version-control provider
-- holds it (for git, a branch), independent of any one run. Runs that end with
-- recorded work add revisions to it. Runs from before this migration get no
-- change; nothing is backfilled.
CREATE TABLE change (
    id          INTEGER PRIMARY KEY,
    issue_id    INTEGER NOT NULL REFERENCES issue (id),
    project_id  INTEGER NOT NULL REFERENCES project (id),
    provider    TEXT NOT NULL,
    identifier  TEXT NOT NULL,
    state       TEXT NOT NULL CHECK (state IN ('open', 'published', 'integrated', 'abandoned')),
    created     INTEGER NOT NULL,
    updated     INTEGER NOT NULL
);

-- At most one change of a task is still being worked on.
CREATE UNIQUE INDEX change_one_active_per_issue ON change (issue_id)
    WHERE state IN ('open', 'published');
CREATE INDEX change_by_issue ON change (issue_id, id);

-- Revisions never change once written. One per run, and one per provider
-- revision of a change, so a repeated run end adds nothing.
CREATE TABLE change_revision (
    id             INTEGER PRIMARY KEY,
    change_id      INTEGER NOT NULL REFERENCES change (id),
    run_id         INTEGER NOT NULL UNIQUE REFERENCES run (id),
    revision       TEXT NOT NULL,
    created        INTEGER NOT NULL,
    files_changed  INTEGER NOT NULL,
    files          TEXT,
    files_cut      INTEGER NOT NULL DEFAULT 0,
    subject        TEXT,
    UNIQUE (change_id, revision)
);

CREATE TRIGGER change_revision_immutable BEFORE UPDATE ON change_revision
BEGIN
    SELECT RAISE(ABORT, 'a revision never changes');
END;
