-- A notification may also ask a person to confirm a workflow link: it then
-- names the waiting firing instead of a run. SQLite cannot relax a column in
-- place, so the table is rebuilt.

CREATE TABLE notification_new (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id   INTEGER NOT NULL REFERENCES user (id),
    run_id    INTEGER REFERENCES run (id),
    firing_id INTEGER REFERENCES workflow_firing (id) ON DELETE CASCADE,
    kind      TEXT NOT NULL CHECK (kind IN ('needs_person', 'limit_reached', 'confirmation')),
    created   INTEGER NOT NULL,
    read_at   INTEGER,
    UNIQUE (user_id, run_id),
    UNIQUE (user_id, firing_id),
    CHECK (CASE kind WHEN 'confirmation'
               THEN firing_id IS NOT NULL AND run_id IS NULL
               ELSE run_id IS NOT NULL AND firing_id IS NULL END)
) STRICT;

INSERT INTO notification_new (id, user_id, run_id, kind, created, read_at)
SELECT id, user_id, run_id, kind, created, read_at FROM notification;

DROP TABLE notification;
ALTER TABLE notification_new RENAME TO notification;

CREATE INDEX notification_unread ON notification (user_id, read_at);
CREATE INDEX notification_by_firing ON notification (firing_id) WHERE firing_id IS NOT NULL;
