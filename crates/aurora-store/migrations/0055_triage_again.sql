-- How long a card may wait in the wanted column before people are told; 0
-- tells nobody.
ALTER TABLE intake_policy
    ADD COLUMN stuck_after_minutes INTEGER NOT NULL DEFAULT 1440
        CHECK (stuck_after_minutes >= 0);

-- What triage remembers of a card. `handled`: triage has started on it or
-- decided about it, so a person's change of its text triages it again.
-- `edited`: when a person last made such a change. `entered`: when it last
-- entered the wanted column. `told`: people heard that this stay is too long.
CREATE TABLE issue_triage (
    issue_id INTEGER PRIMARY KEY REFERENCES issue (id) ON DELETE CASCADE,
    handled  INTEGER NOT NULL DEFAULT 0 CHECK (handled IN (0, 1)),
    edited   INTEGER,
    entered  INTEGER,
    told     INTEGER NOT NULL DEFAULT 0 CHECK (told IN (0, 1))
) STRICT;

INSERT INTO issue_triage (issue_id, handled)
SELECT DISTINCT e.entity_id, 1 FROM event e JOIN issue i ON i.id = e.entity_id
WHERE e.entity_kind = 'issue' AND e.kind = 'issue.triaged';

-- The notification kinds are a fixed list, so the table is rebuilt. A
-- `triage_stuck` notification names its card and carries its own words.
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
                        'workflow_paused', 'triage_stuck')),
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
               WHEN kind = 'triage_stuck'
                   THEN message IS NOT NULL AND run_id IS NULL AND firing_id IS NULL
                        AND pause_event_id IS NULL
               ELSE run_id IS NOT NULL AND firing_id IS NULL AND pause_event_id IS NULL
           END)
) STRICT;

INSERT INTO notification_new (id, user_id, run_id, firing_id, pause_event_id, issue_id,
                              message, kind, created, read_at)
SELECT id, user_id, run_id, firing_id, pause_event_id, issue_id, message, kind, created,
       read_at
FROM notification;

DROP TABLE notification;
ALTER TABLE notification_new RENAME TO notification;

CREATE INDEX notification_unread ON notification (user_id, read_at);
CREATE INDEX notification_by_firing ON notification (firing_id) WHERE firing_id IS NOT NULL;
