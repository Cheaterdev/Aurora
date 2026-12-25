-- The inbox lists a successful run that left files uncommitted. This keeps that
-- source a short index scan however many successful runs there are.

CREATE INDEX run_left_uncommitted ON run (issue_id, id)
    WHERE outcome = 'success' AND json_extract(repo_evidence, '$.uncommitted_count') > 0;
