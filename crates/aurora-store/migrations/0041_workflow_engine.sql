-- The agent workflow engine: what links did, and what runs they started.
--
-- `workflow_firing` is both the queue of actions waiting out their settle time
-- (`pending`) and the log of what became of them. `body_json` is the link and
-- node as they were when the event matched. `column_id` and `assignee_id` are
-- the card as it was at the newest event: if either differs when the action is
-- due, somebody acted on the card and the firing is skipped. No foreign key to
-- `workflow`: the log outlives it.
--
-- `workflow_firing_event` records every (link, event) pair that was matched, so
-- a repeated delivery of an event never acts twice.
--
-- `workflow.since_event` is the newest event when the workflow was last turned
-- on; it never acts on that event or any before it.
--
-- The engine's cursor is the `consumer_cursor` named `workflow-engine`.

CREATE TABLE workflow_firing (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    workflow_id      INTEGER NOT NULL,
    workflow_name    TEXT NOT NULL,
    workflow_version INTEGER NOT NULL,
    link_key         TEXT NOT NULL,
    project_id       INTEGER NOT NULL REFERENCES project (id),
    issue_id         INTEGER NOT NULL REFERENCES issue (id) ON DELETE CASCADE,
    first_event_id   INTEGER NOT NULL,
    latest_event_id  INTEGER NOT NULL,
    events           INTEGER NOT NULL DEFAULT 1,
    created          INTEGER NOT NULL,
    due              INTEGER NOT NULL,
    column_id        INTEGER NOT NULL,
    assignee_id      INTEGER,
    body_json        TEXT NOT NULL CHECK (json_valid(body_json)),
    state            TEXT NOT NULL CHECK (state IN ('pending', 'fired', 'skipped_stale',
                         'refused', 'failed', 'stopped_limit', 'waiting', 'rejected')),
    reason           TEXT NOT NULL DEFAULT '',
    run_id           INTEGER,
    decided          INTEGER
);

CREATE INDEX workflow_firing_due ON workflow_firing (due, id) WHERE state = 'pending';
CREATE INDEX workflow_firing_card ON workflow_firing (workflow_id, link_key, issue_id);
CREATE INDEX workflow_firing_by_project ON workflow_firing (project_id, id);

CREATE TABLE workflow_firing_event (
    workflow_id INTEGER NOT NULL,
    link_key    TEXT NOT NULL,
    event_id    INTEGER NOT NULL,
    firing_id   INTEGER NOT NULL REFERENCES workflow_firing (id) ON DELETE CASCADE,
    PRIMARY KEY (workflow_id, link_key, event_id)
);

ALTER TABLE workflow ADD COLUMN since_event INTEGER NOT NULL DEFAULT 0;

-- Which workflow, node and link started a run.
ALTER TABLE run ADD COLUMN workflow_id INTEGER;
ALTER TABLE run ADD COLUMN workflow_version INTEGER;
ALTER TABLE run ADD COLUMN workflow_node TEXT;
ALTER TABLE run ADD COLUMN workflow_link TEXT;
ALTER TABLE run ADD COLUMN workflow_round INTEGER;
-- The node's first-message layer, kept so that a queued run still gets it.
ALTER TABLE run ADD COLUMN workflow_message TEXT;

CREATE INDEX run_by_workflow ON run (workflow_id, issue_id, id) WHERE workflow_id IS NOT NULL;

-- Which workflow node created an issue.
ALTER TABLE issue ADD COLUMN workflow_id INTEGER;
ALTER TABLE issue ADD COLUMN workflow_node TEXT;
ALTER TABLE issue ADD COLUMN workflow_run_id INTEGER;
