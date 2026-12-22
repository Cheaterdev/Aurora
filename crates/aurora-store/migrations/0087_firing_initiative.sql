-- A firing may belong to a completed initiative instead of a card: a link on
-- `initiative.completed` has no card until its action makes one. `issue_id`
-- and `column_id` (the card as it was at the newest event) become nullable and
-- `initiative_id` is new; a firing has a card, an initiative, or both.
--
-- SQLite cannot loosen a NOT NULL in place, so the table is rebuilt. Three
-- tables point at it with ON DELETE CASCADE (the firing's events, its batch
-- item and its notifications), and renaming the old table would rewrite their
-- references to the new name of the old table, even with `legacy_alter_table`
-- on: foreign keys cannot be switched off inside this transaction. So nothing
-- is renamed. The rows of the four tables are kept aside, the old table is
-- dropped (which deletes the children's rows), the table is created again
-- under its own name and everything is put back with its ids. The sequence is
-- kept so that no id is ever reused.
CREATE TEMP TABLE firing_keep AS SELECT * FROM workflow_firing;
CREATE TEMP TABLE firing_event_keep AS SELECT * FROM workflow_firing_event;
CREATE TEMP TABLE firing_batch_keep AS SELECT * FROM workflow_batch_item;
CREATE TEMP TABLE firing_notification_keep AS
    SELECT * FROM notification WHERE firing_id IS NOT NULL;
CREATE TEMP TABLE firing_sequence_keep AS
    SELECT seq FROM sqlite_sequence WHERE name = 'workflow_firing';

DROP TABLE workflow_firing;

CREATE TABLE workflow_firing (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    workflow_id      INTEGER NOT NULL,
    workflow_name    TEXT NOT NULL,
    workflow_version INTEGER NOT NULL,
    link_key         TEXT NOT NULL,
    project_id       INTEGER NOT NULL REFERENCES project (id),
    issue_id         INTEGER REFERENCES issue (id) ON DELETE CASCADE,
    first_event_id   INTEGER NOT NULL,
    latest_event_id  INTEGER NOT NULL,
    events           INTEGER NOT NULL DEFAULT 1,
    created          INTEGER NOT NULL,
    due              INTEGER NOT NULL,
    column_id        INTEGER,
    assignee_id      INTEGER,
    body_json        TEXT NOT NULL CHECK (json_valid(body_json)),
    state            TEXT NOT NULL CHECK (state IN ('pending', 'fired', 'skipped_stale',
                         'refused', 'failed', 'stopped_limit', 'waiting', 'rejected')),
    reason           TEXT NOT NULL DEFAULT '',
    run_id           INTEGER,
    decided          INTEGER,
    marker           TEXT CHECK (marker IN ('open', 'resolved', 'dismissed')),
    initiative_id    INTEGER REFERENCES initiative (id) ON DELETE CASCADE,
    CHECK (issue_id IS NOT NULL OR initiative_id IS NOT NULL)
);

INSERT INTO workflow_firing (id, workflow_id, workflow_name, workflow_version, link_key,
    project_id, issue_id, first_event_id, latest_event_id, events, created, due, column_id,
    assignee_id, body_json, state, reason, run_id, decided, marker)
SELECT id, workflow_id, workflow_name, workflow_version, link_key,
    project_id, issue_id, first_event_id, latest_event_id, events, created, due, column_id,
    assignee_id, body_json, state, reason, run_id, decided, marker
FROM firing_keep;

INSERT INTO workflow_firing_event SELECT * FROM firing_event_keep;
INSERT INTO workflow_batch_item SELECT * FROM firing_batch_keep;
INSERT INTO notification SELECT * FROM firing_notification_keep;

UPDATE sqlite_sequence
SET seq = MAX(seq, COALESCE((SELECT seq FROM firing_sequence_keep), 0))
WHERE name = 'workflow_firing';

DROP TABLE firing_keep;
DROP TABLE firing_event_keep;
DROP TABLE firing_batch_keep;
DROP TABLE firing_notification_keep;
DROP TABLE firing_sequence_keep;

CREATE INDEX workflow_firing_due ON workflow_firing (due, id) WHERE state = 'pending';
CREATE INDEX workflow_firing_card ON workflow_firing (workflow_id, link_key, issue_id);
CREATE INDEX workflow_firing_by_project ON workflow_firing (project_id, id);
CREATE INDEX workflow_firing_marker ON workflow_firing (issue_id) WHERE marker = 'open';
CREATE INDEX workflow_firing_waiting ON workflow_firing (issue_id) WHERE state = 'waiting';
CREATE INDEX workflow_firing_initiative
    ON workflow_firing (initiative_id) WHERE initiative_id IS NOT NULL;
