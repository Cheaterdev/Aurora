-- Where the editor draws a workflow's nodes. Presentation only: kept apart from
-- the definition, so that moving a node is not a change of the workflow.
ALTER TABLE workflow ADD COLUMN layout_json TEXT NOT NULL DEFAULT '{}'
    CHECK (json_valid(layout_json));
