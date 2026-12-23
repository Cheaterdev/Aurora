-- Paths a project context owns. A task in the context touches them in addition
-- to its own areas.
--
--   `project_context.paths`  JSON array, normalised like issue areas.
--   `run.areas`              JSON array: the areas a run started with when its
--                            task's context had paths, so later edits to the
--                            context or the task leave it alone. NULL means
--                            the run follows the task's own areas.
ALTER TABLE project_context ADD COLUMN paths TEXT NOT NULL DEFAULT '[]';
ALTER TABLE run ADD COLUMN areas TEXT;
