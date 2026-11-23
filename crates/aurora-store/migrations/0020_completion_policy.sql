-- Per-project completion policy: what an agent must show before a card reaches
-- a completed column.
--
-- A project without a row has the defaults: no rule. `check_command` is a JSON
-- array (the program first, then its arguments; never a shell string), run in
-- `check_dir` with a time limit. The command may hold secrets, so events and
-- the replay only ever see that it changed.

CREATE TABLE completion_policy (
    project_id            INTEGER PRIMARY KEY REFERENCES project (id) ON DELETE CASCADE,
    require_blockers_done INTEGER NOT NULL DEFAULT 0 CHECK (require_blockers_done IN (0, 1)),
    require_check         INTEGER NOT NULL DEFAULT 0 CHECK (require_check IN (0, 1)),
    check_command         TEXT
        CHECK (check_command IS NULL
               OR (json_valid(check_command) AND json_type(check_command) = 'array')),
    check_dir             TEXT,
    check_timeout_seconds INTEGER NOT NULL DEFAULT 600
        CHECK (check_timeout_seconds BETWEEN 1 AND 3600),
    -- The check cannot be required without a command to run.
    CHECK (require_check = 0 OR check_command IS NOT NULL)
);
