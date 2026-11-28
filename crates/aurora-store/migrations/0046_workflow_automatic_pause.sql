-- A workflow pauses itself. `burst_json` and `plan_document` are part of its
-- definition. `paused_after` is the last event before the pause, so a resume
-- can say what changed since; events up to `auto_after` (the last resume) set
-- off no further automatic pause. An automatic pause has no `paused_by`.
ALTER TABLE workflow ADD COLUMN burst_json TEXT NOT NULL DEFAULT '{}';
ALTER TABLE workflow ADD COLUMN plan_document INTEGER;
ALTER TABLE workflow ADD COLUMN paused_after INTEGER NOT NULL DEFAULT 0;
ALTER TABLE workflow ADD COLUMN auto_after INTEGER NOT NULL DEFAULT 0;

-- The notification kinds are a fixed list, so the table is rebuilt. A
-- `workflow_paused` notification belongs to the pause's event, carries its own
-- words and names a card only when one set the pause off.
CREATE TABLE notification_new (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id        INTEGER NOT NULL REFERENCES user (id),
    run_id         INTEGER REFERENCES run (id),
    firing_id      INTEGER REFERENCES workflow_firing (id) ON DELETE CASCADE,
    pause_event_id INTEGER,
    issue_id       INTEGER REFERENCES issue (id) ON DELETE SET NULL,
    message        TEXT,
    kind           TEXT NOT NULL CHECK (kind IN
                       ('needs_person', 'limit_reached', 'confirmation', 'workflow_limit',
                        'workflow_paused')),
    created        INTEGER NOT NULL,
    read_at        INTEGER,
    UNIQUE (user_id, run_id),
    UNIQUE (user_id, firing_id, kind),
    UNIQUE (user_id, pause_event_id),
    CHECK (CASE
               WHEN kind IN ('confirmation', 'workflow_limit')
                   THEN firing_id IS NOT NULL AND run_id IS NULL AND pause_event_id IS NULL
               WHEN kind = 'workflow_paused'
                   THEN pause_event_id IS NOT NULL AND message IS NOT NULL
                        AND run_id IS NULL AND firing_id IS NULL
               ELSE run_id IS NOT NULL AND firing_id IS NULL AND pause_event_id IS NULL
           END)
) STRICT;

INSERT INTO notification_new (id, user_id, run_id, firing_id, kind, created, read_at)
SELECT id, user_id, run_id, firing_id, kind, created, read_at FROM notification;

DROP TABLE notification;
ALTER TABLE notification_new RENAME TO notification;

CREATE INDEX notification_unread ON notification (user_id, read_at);
CREATE INDEX notification_by_firing ON notification (firing_id) WHERE firing_id IS NOT NULL;
