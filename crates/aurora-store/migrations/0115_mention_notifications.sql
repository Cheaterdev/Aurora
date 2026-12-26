-- A mention of a team of people is told to its members. The notification kinds
-- are a fixed list, so the table is rebuilt.
CREATE TABLE notification_new (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id        INTEGER NOT NULL REFERENCES user (id),
    run_id         INTEGER REFERENCES run (id),
    firing_id      INTEGER REFERENCES workflow_firing (id) ON DELETE CASCADE,
    pause_event_id INTEGER,
    issue_id       INTEGER REFERENCES issue (id) ON DELETE SET NULL,
    comment_id     INTEGER REFERENCES comment (id) ON DELETE CASCADE,
    message        TEXT,
    kind           TEXT NOT NULL CHECK (kind IN
                       ('needs_person', 'limit_reached', 'failed', 'interrupted',
                        'stopped_by_budget', 'confirmation', 'workflow_limit',
                        'workflow_paused', 'triage_stuck', 'removal_reminder',
                        'idea_questions', 'idea_breakdown', 'review_comment', 'mention')),
    created        INTEGER NOT NULL,
    read_at        INTEGER,
    UNIQUE (user_id, run_id),
    UNIQUE (user_id, firing_id, kind),
    UNIQUE (user_id, pause_event_id),
    UNIQUE (user_id, comment_id),
    CHECK (CASE
               WHEN kind IN ('confirmation', 'workflow_limit')
                   THEN firing_id IS NOT NULL AND run_id IS NULL AND pause_event_id IS NULL
                        AND comment_id IS NULL
               WHEN kind = 'workflow_paused'
                   THEN pause_event_id IS NOT NULL AND message IS NOT NULL
                        AND run_id IS NULL AND firing_id IS NULL AND comment_id IS NULL
               WHEN kind IN ('triage_stuck', 'removal_reminder', 'idea_questions',
                             'idea_breakdown')
                   THEN message IS NOT NULL AND run_id IS NULL AND firing_id IS NULL
                        AND pause_event_id IS NULL AND comment_id IS NULL
               WHEN kind IN ('review_comment', 'mention')
                   THEN comment_id IS NOT NULL AND message IS NOT NULL AND run_id IS NULL
                        AND firing_id IS NULL AND pause_event_id IS NULL
               ELSE run_id IS NOT NULL AND firing_id IS NULL AND pause_event_id IS NULL
                    AND comment_id IS NULL
           END)
) STRICT;

INSERT INTO notification_new (id, user_id, run_id, firing_id, pause_event_id, issue_id,
                              comment_id, message, kind, created, read_at)
SELECT id, user_id, run_id, firing_id, pause_event_id, issue_id, comment_id, message, kind,
       created, read_at
FROM notification;

DROP TABLE notification;
ALTER TABLE notification_new RENAME TO notification;

CREATE INDEX notification_unread ON notification (user_id, read_at);
CREATE INDEX notification_by_firing ON notification (firing_id) WHERE firing_id IS NOT NULL;
