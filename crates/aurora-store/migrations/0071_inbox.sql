-- The attention inbox is derived from existing state, not stored. These partial
-- indexes keep each of its sources a short index scan however many cards,
-- runs, firings and ideas there are; the other sources already have one
-- (`run_by_outcome`, `workflow_firing_marker`, `issue_label_by_label`).

CREATE INDEX issue_confirmation_ready ON issue_confirmation (issue_id) WHERE state = 'ready';

CREATE INDEX workflow_firing_waiting ON workflow_firing (issue_id) WHERE state = 'waiting';

CREATE INDEX idea_waiting ON idea (stage, project_id)
    WHERE stage IN ('needs_answers', 'breakdown_proposed');
