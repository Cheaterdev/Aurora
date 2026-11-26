-- How a finished run ended and what it left behind.
--
--   `outcome`         NULL while the run is queued or active; written once, by
--                     the transaction that ends the run.
--   `outcome_reason`  a short fixed label, never text from the agent program.
--   `outcome_detail`  JSON: the agent's question, the actions it was refused,
--                     the reset time of a usage limit, the budget that stopped it.
--   `repo_evidence`   JSON: the state of the working copy when it was looked at.
--
-- `notification` tells a person that a run is waiting for someone.

ALTER TABLE run ADD COLUMN outcome TEXT CHECK (outcome IN (
    'success', 'failed', 'interrupted', 'canceled', 'stopped_by_budget',
    'needs_person', 'limit_reached'));
ALTER TABLE run ADD COLUMN outcome_reason TEXT CHECK (length(outcome_reason) <= 300);
ALTER TABLE run ADD COLUMN outcome_detail TEXT CHECK (json_valid(outcome_detail));
ALTER TABLE run ADD COLUMN repo_evidence TEXT CHECK (json_valid(repo_evidence));

-- Runs that ended before this migration are classified from what they stored.
-- None of them can be `needs_person`: their output was not read for it.
UPDATE run SET outcome = CASE
        WHEN status = 'succeeded' THEN 'success'
        WHEN status = 'failed' THEN 'failed'
        WHEN status = 'interrupted' THEN 'interrupted'
        WHEN limit_hit = 1 THEN 'limit_reached'
        WHEN budget_stop IS NOT NULL THEN 'stopped_by_budget'
        ELSE 'canceled'
    END
WHERE status IN ('succeeded', 'failed', 'interrupted', 'canceled');

CREATE INDEX run_by_outcome ON run (outcome);

CREATE TABLE notification (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL REFERENCES user (id),
    run_id  INTEGER NOT NULL REFERENCES run (id),
    kind    TEXT NOT NULL CHECK (kind IN ('needs_person', 'limit_reached')),
    created INTEGER NOT NULL,
    read_at INTEGER,
    UNIQUE (user_id, run_id)
) STRICT;

CREATE INDEX notification_unread ON notification (user_id, read_at);
