-- What a run cost and how long it took, and the budget an agent may spend.
--
-- Usage is optional: an agent that reports nothing leaves the usage columns
-- NULL ("not reported", never 0). `duration_ms` is measured by the runner
-- (the run's start to its end) and is NULL only for a run that never started.
-- All of it is written by the transaction that finishes the run, as absolute
-- values, so a repeated report cannot count twice.
--
--   `input_tokens`, `output_tokens`  what the agent reported; input counts every
--                      input token it names, cached ones included
--   `cost_micros`      the cost the agent reported, in millionths of a US dollar
--   `reported_duration_ms`  the duration the agent reported for itself
--   `budget_stop`      which budget limit ended the run ('cost' or 'duration');
--                      such a run is `canceled` and says so in its `error`
--
-- The agent's limits: NULL means no limit.
ALTER TABLE run ADD COLUMN input_tokens INTEGER CHECK (input_tokens IS NULL OR input_tokens >= 0);
ALTER TABLE run ADD COLUMN output_tokens INTEGER CHECK (output_tokens IS NULL OR output_tokens >= 0);
ALTER TABLE run ADD COLUMN cost_micros INTEGER CHECK (cost_micros IS NULL OR cost_micros >= 0);
ALTER TABLE run ADD COLUMN reported_duration_ms INTEGER
    CHECK (reported_duration_ms IS NULL OR reported_duration_ms >= 0);
ALTER TABLE run ADD COLUMN duration_ms INTEGER CHECK (duration_ms IS NULL OR duration_ms >= 0);
ALTER TABLE run ADD COLUMN budget_stop TEXT CHECK (budget_stop IS NULL OR budget_stop IN ('cost', 'duration'));

ALTER TABLE agent ADD COLUMN max_cost_micros INTEGER
    CHECK (max_cost_micros IS NULL OR max_cost_micros > 0);
ALTER TABLE agent ADD COLUMN max_run_seconds INTEGER
    CHECK (max_run_seconds IS NULL OR max_run_seconds BETWEEN 1 AND 86400);

-- Sums look at finished runs by the day they ended.
CREATE INDEX run_by_finished ON run (finished) WHERE finished IS NOT NULL;
