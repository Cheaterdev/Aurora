-- Action blocks run with the workflow engine off from now on. Which workflows
-- must not start acting depends on whether the engine is on, which only the
-- server knows: the workflows with blocks are listed here, and the server
-- settles them before its engine first looks (`finish_block_upgrade`).
--
-- `workflow.from_rule_version` is set on a workflow that took over an
-- automation rule: the version it was made at. Such a workflow keeps the rule
-- chain and rate limits, and needs no budget while it is at that version.

ALTER TABLE workflow ADD COLUMN from_rule_version INTEGER;

CREATE TABLE workflow_block_upgrade (
    workflow_id INTEGER PRIMARY KEY REFERENCES workflow(id) ON DELETE CASCADE
);

INSERT INTO workflow_block_upgrade (workflow_id)
SELECT DISTINCT workflow_id
FROM workflow_link
WHERE json_extract(body_json, '$.from') IS NULL
  AND json_extract(body_json, '$.to') IS NULL
  AND json_extract(body_json, '$.action.kind') NOT IN ('start_node', 'delegate');
