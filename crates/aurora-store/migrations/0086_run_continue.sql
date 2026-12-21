-- A run can continue the unfinished work an earlier run of the same card left
-- in its kept working copy.
--
--   `run.fresh`          1 when a person started the run by hand and chose to
--                        start fresh: it never continues earlier work.
--   `run.continues_run`  the earlier run whose working copy this run continues;
--                        NULL for a run that starts from the base branch.
--   `run.continue_note`  what the first message says about it, or, when the
--                        copy turned out to be missing or damaged and the run
--                        started fresh instead, why.
ALTER TABLE run ADD COLUMN fresh INTEGER NOT NULL DEFAULT 0 CHECK (fresh IN (0, 1));
ALTER TABLE run ADD COLUMN continues_run INTEGER;
ALTER TABLE run ADD COLUMN continue_note TEXT;
