-- A link stopped at a limit leaves a marker on the card until a person edits
-- the workflow or dismisses it, and tells people about it. The notification
-- kinds are a fixed list, so the table is rebuilt; one firing may now both ask
-- for confirmation and, once confirmed, stop at a limit.

ALTER TABLE workflow_firing
    ADD COLUMN marker TEXT CHECK (marker IN ('open', 'resolved', 'dismissed'));

CREATE INDEX workflow_firing_marker ON workflow_firing (issue_id) WHERE marker = 'open';

CREATE TABLE notification_new (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id   INTEGER NOT NULL REFERENCES user (id),
    run_id    INTEGER REFERENCES run (id),
    firing_id INTEGER REFERENCES workflow_firing (id) ON DELETE CASCADE,
    kind      TEXT NOT NULL CHECK (kind IN
                  ('needs_person', 'limit_reached', 'confirmation', 'workflow_limit')),
    created   INTEGER NOT NULL,
    read_at   INTEGER,
    UNIQUE (user_id, run_id),
    UNIQUE (user_id, firing_id, kind),
    CHECK (CASE WHEN kind IN ('confirmation', 'workflow_limit')
               THEN firing_id IS NOT NULL AND run_id IS NULL
               ELSE run_id IS NOT NULL AND firing_id IS NULL END)
) STRICT;

INSERT INTO notification_new (id, user_id, run_id, firing_id, kind, created, read_at)
SELECT id, user_id, run_id, firing_id, kind, created, read_at FROM notification;

DROP TABLE notification;
ALTER TABLE notification_new RENAME TO notification;

CREATE INDEX notification_unread ON notification (user_id, read_at);
CREATE INDEX notification_by_firing ON notification (firing_id) WHERE firing_id IS NOT NULL;
