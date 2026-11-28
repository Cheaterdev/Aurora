-- The check of a workflow's plan that is going: its run and the plan version it
-- was given. A run records the plan version it was started from. Comments a plan
-- check wrote are kept apart, so they set off no link.
ALTER TABLE workflow ADD COLUMN validating_run INTEGER;
ALTER TABLE workflow ADD COLUMN validating_plan TEXT;
ALTER TABLE run ADD COLUMN plan_version TEXT;
CREATE TABLE workflow_plan_comment (
    comment_id INTEGER PRIMARY KEY
) STRICT;
