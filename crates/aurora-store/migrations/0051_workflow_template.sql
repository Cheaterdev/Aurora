-- The template a workflow was imported from: its name and version, the file as
-- it was, and the workflow version that import left. A newer file of the same
-- name is offered as an update; `workflow_version` tells whether the workflow
-- was edited in the project since.
CREATE TABLE workflow_template_origin (
    workflow_id INTEGER PRIMARY KEY REFERENCES workflow (id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    version INTEGER NOT NULL,
    file TEXT NOT NULL,
    workflow_version INTEGER NOT NULL
) STRICT;
