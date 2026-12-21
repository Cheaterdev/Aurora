-- A run that ended at the model provider's usage limit can be followed by one
-- new run of the same agent, issue and context that waits in the queue until
-- the limit resets.
--
--   `run.not_before`       a queued run is not started before this time
--                          (milliseconds); NULL: no waiting.
--   `run.restart_of`       the limited run this run restarts. One restart per
--                          run, enforced by the unique index, so a repeated
--                          end of the run or a second server cannot make two.
--   `run.restart_attempt`  0 for any other run; for a restart, how many
--                          restarts in a row it is (the first is 1).
--   `agent.auto_restart`   whether the agent's limited runs are restarted;
--                          on by default.
ALTER TABLE run ADD COLUMN not_before INTEGER;
ALTER TABLE run ADD COLUMN restart_of INTEGER;
ALTER TABLE run ADD COLUMN restart_attempt INTEGER NOT NULL DEFAULT 0;
CREATE UNIQUE INDEX run_by_restart_of ON run (restart_of) WHERE restart_of IS NOT NULL;

ALTER TABLE agent ADD COLUMN auto_restart INTEGER NOT NULL DEFAULT 1
    CHECK (auto_restart IN (0, 1));
