-- What a run is doing, as the runner reads it from the agent's output while the
-- run goes. Absolute values, replaced as they change, so a repeated write
-- changes nothing.
--
--   `plan_json`      the agent's latest plan, `[{"text": …, "status": …}]` with
--                    status `pending`, `in_progress` or `completed`; NULL when
--                    it made none
--   `lines_added`, `lines_removed`  summed over its file writes and edits that
--                    succeeded
--   `files_edited`   the distinct files those touched
--   `activity`       a short line saying what it did last
ALTER TABLE run ADD COLUMN plan_json TEXT CHECK (plan_json IS NULL OR json_valid(plan_json));
ALTER TABLE run ADD COLUMN lines_added INTEGER NOT NULL DEFAULT 0 CHECK (lines_added >= 0);
ALTER TABLE run ADD COLUMN lines_removed INTEGER NOT NULL DEFAULT 0 CHECK (lines_removed >= 0);
ALTER TABLE run ADD COLUMN files_edited INTEGER NOT NULL DEFAULT 0 CHECK (files_edited >= 0);
ALTER TABLE run ADD COLUMN activity TEXT;
