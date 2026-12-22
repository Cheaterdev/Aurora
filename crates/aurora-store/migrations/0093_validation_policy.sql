-- The validation policy of a project, one row per scope: the project itself
-- (empty `area`, no issue), one area of it, or one task. `rules` is a JSON
-- array in order; its definitions are ids of test_definition.
CREATE TABLE validation_policy (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id INTEGER NOT NULL REFERENCES project (id) ON DELETE CASCADE,
    issue_id   INTEGER REFERENCES issue (id) ON DELETE CASCADE,
    area       TEXT NOT NULL DEFAULT '',
    rules      TEXT NOT NULL CHECK (json_valid(rules)),
    updated    INTEGER NOT NULL,
    CHECK (issue_id IS NULL OR area = '')
);

CREATE UNIQUE INDEX validation_policy_scope
    ON validation_policy (project_id, area) WHERE issue_id IS NULL;
CREATE UNIQUE INDEX validation_policy_issue
    ON validation_policy (issue_id) WHERE issue_id IS NOT NULL;
