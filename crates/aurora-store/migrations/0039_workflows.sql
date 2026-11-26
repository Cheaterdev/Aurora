-- Agent workflows: which agents of a project do what, and in which order.
--
-- `workflow` is one named definition of a project; `version` rises on every
-- edit of the definition. Its roles are in `workflow_node` and its links in
-- `workflow_link`, in the order they were written; `body_json` is the node or
-- link as defined (see `workflows.rs`). `workflow_node.agent_name` has no
-- foreign key to `agent`: a definition is checked when it is saved or turned
-- on, and deleting an agent must not be blocked by it.
--
-- `agent.manage_workflows` lets the agent's own keys manage the workflows of
-- the projects it is registered for.

CREATE TABLE workflow (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id       INTEGER NOT NULL REFERENCES project (id),
    name             TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 80),
    enabled          INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
    version          INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    description      TEXT NOT NULL,
    round_limit      INTEGER,
    budget_json      TEXT NOT NULL CHECK (json_valid(budget_json)),
    caps_json        TEXT NOT NULL CHECK (json_valid(caps_json)),
    created_by       INTEGER NOT NULL REFERENCES user (id),
    updated_by       INTEGER NOT NULL REFERENCES user (id),
    created          INTEGER NOT NULL,
    updated          INTEGER NOT NULL
);

CREATE UNIQUE INDEX workflow_name ON workflow (project_id, name COLLATE NOCASE);

CREATE TABLE workflow_node (
    workflow_id INTEGER NOT NULL REFERENCES workflow (id) ON DELETE CASCADE,
    position    INTEGER NOT NULL,
    node_key    TEXT NOT NULL,
    agent_name  TEXT NOT NULL,
    body_json   TEXT NOT NULL CHECK (json_valid(body_json)),
    PRIMARY KEY (workflow_id, node_key)
);

CREATE TABLE workflow_link (
    workflow_id  INTEGER NOT NULL REFERENCES workflow (id) ON DELETE CASCADE,
    position     INTEGER NOT NULL,
    link_key     TEXT NOT NULL,
    trigger_kind TEXT NOT NULL,
    body_json    TEXT NOT NULL CHECK (json_valid(body_json)),
    PRIMARY KEY (workflow_id, link_key)
);

ALTER TABLE agent ADD COLUMN manage_workflows INTEGER NOT NULL DEFAULT 0
    CHECK (manage_workflows IN (0, 1));
