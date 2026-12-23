-- Limiting a task's changes to the paths of its context.
--
--   `project_context.limit_paths`  the switch. Off for every context that
--                                  exists already.
--   `project.shared_paths`         JSON array: paths any context may change.
--   `run.write_limit`              JSON `{paths, shared}` fixed when the run
--                                  is created; NULL means no limit.
--   `run.outside_paths`            JSON array: the changed files outside that
--                                  limit, written when the working copy is
--                                  settled. NULL without a limit.
ALTER TABLE project_context ADD COLUMN limit_paths INTEGER NOT NULL DEFAULT 0;
ALTER TABLE project ADD COLUMN shared_paths TEXT NOT NULL DEFAULT '[]';
ALTER TABLE run ADD COLUMN write_limit TEXT;
ALTER TABLE run ADD COLUMN outside_paths TEXT;

-- The owner letting one revision of a change be approved and integrated with
-- files outside the limit. A newer revision needs its own.
CREATE TABLE path_override (
    id INTEGER PRIMARY KEY,
    change_id INTEGER NOT NULL REFERENCES change(id),
    revision_id INTEGER NOT NULL REFERENCES change_revision(id),
    user_id INTEGER NOT NULL REFERENCES user(id),
    reason TEXT NOT NULL,
    created INTEGER NOT NULL,
    UNIQUE (change_id, revision_id)
);
