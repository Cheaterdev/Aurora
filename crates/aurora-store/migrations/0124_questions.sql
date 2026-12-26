-- A run that answers a question holds the comment that asked it. It does none
-- of the card's work, so it does not count as the card's one active run.
ALTER TABLE run ADD COLUMN question_id INTEGER;

DROP INDEX run_one_active_per_issue;
CREATE UNIQUE INDEX run_one_active_per_issue ON run (issue_id)
    WHERE status IN ('queued', 'starting', 'running') AND question_id IS NULL;
