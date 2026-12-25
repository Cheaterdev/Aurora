-- Validation rules become workflows that require tests: the conversion itself is
-- code, run in this migration's transaction (`workflows/validation_switch.rs`).
-- The rules stay in `validation_policy`, which nothing reads from now on.
--
-- Rules and workflows never took from each other: a replacement or a
-- postponement in one left what the other asked for. `tests_apart` keeps that
-- so for the workflows which already required tests beside rules: they are
-- resolved apart from all others until someone edits them.

ALTER TABLE workflow ADD COLUMN tests_apart INTEGER NOT NULL DEFAULT 0
    CHECK (tests_apart IN (0, 1));

UPDATE workflow SET tests_apart = 1
WHERE project_id IN (SELECT project_id FROM validation_policy)
  AND id IN (SELECT workflow_id FROM workflow_link
             WHERE json_extract(body_json, '$.action.kind') = 'require_tests');
