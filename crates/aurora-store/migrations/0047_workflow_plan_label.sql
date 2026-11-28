-- Part of a workflow's definition: the cards of the project carrying this label
-- are, with the planning document, the plan the workflow works through.
ALTER TABLE workflow ADD COLUMN plan_label INTEGER;
