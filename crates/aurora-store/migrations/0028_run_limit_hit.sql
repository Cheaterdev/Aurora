-- A run stopped by the model provider's usage limit (a rate limit or a window
-- limit such as the 5-hour one) is its own end reason, not an ordinary failure.
--
--   `limit_hit`       1 when the run ended because the provider's usage limit
--                     was reached. Such a run is `canceled` (never `failed`),
--                     so it is not counted as a failure; `error` says why.
--   `limit_reset_at`  when the provider said the limit resets, milliseconds
--                     since the epoch; NULL when it did not say.
--
-- Written by the transaction that finishes the run, with a `run.limit_hit`
-- event.
ALTER TABLE run ADD COLUMN limit_hit INTEGER NOT NULL DEFAULT 0 CHECK (limit_hit IN (0, 1));
ALTER TABLE run ADD COLUMN limit_reset_at INTEGER;

CREATE INDEX run_by_limit_hit ON run (agent_id, finished) WHERE limit_hit = 1;
