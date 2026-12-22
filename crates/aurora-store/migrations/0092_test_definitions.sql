-- Test definitions of a project: commands the server can run to validate work.
-- `command`, `env` and `areas` are JSON (array, object, array); `dir` is
-- relative to the repository, empty for its root. Environment values are stored
-- as they are and are not secrets.
CREATE TABLE test_definition (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id      INTEGER NOT NULL REFERENCES project (id) ON DELETE CASCADE,
    name            TEXT NOT NULL COLLATE NOCASE,
    command         TEXT NOT NULL CHECK (json_valid(command)),
    dir             TEXT NOT NULL,
    env             TEXT NOT NULL CHECK (json_valid(env)),
    timeout_seconds INTEGER NOT NULL CHECK (timeout_seconds >= 1),
    cost_class      TEXT NOT NULL CHECK (cost_class IN ('cheap', 'normal', 'expensive')),
    areas           TEXT NOT NULL CHECK (json_valid(areas)),
    evidence        TEXT NOT NULL CHECK (evidence IN ('exit_code')),
    created         INTEGER NOT NULL,
    updated         INTEGER NOT NULL,
    UNIQUE (project_id, name)
);
