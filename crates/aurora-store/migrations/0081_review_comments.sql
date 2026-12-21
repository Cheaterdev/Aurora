-- Comments on a review are ordinary comments of the task (same body rules,
-- mentions and events) that also name the review. An anchored one names a
-- line of the reviewed revision's diff: the file, the side (`old` for a
-- removed line, `new` for any other) and the line number on that side; a
-- comment without an anchor is a general comment on the review. Replies take
-- their thread's review and anchor. `resolved` is set on a thread's first
-- comment only.
ALTER TABLE comment ADD COLUMN review_id INTEGER REFERENCES review (id);
ALTER TABLE comment ADD COLUMN anchor_path TEXT
    CHECK (anchor_path IS NULL OR length(anchor_path) BETWEEN 1 AND 1000);
ALTER TABLE comment ADD COLUMN anchor_side TEXT
    CHECK (anchor_side IS NULL OR anchor_side IN ('old', 'new'));
ALTER TABLE comment ADD COLUMN anchor_line INTEGER
    CHECK (anchor_line IS NULL OR anchor_line >= 1);
ALTER TABLE comment ADD COLUMN resolved INTEGER;
ALTER TABLE comment ADD COLUMN resolved_by INTEGER REFERENCES user (id);

CREATE INDEX comment_by_review ON comment (review_id, id) WHERE review_id IS NOT NULL;

-- An anchor is all three parts or none, only on a review's comment.
CREATE TRIGGER comment_anchor_whole BEFORE INSERT ON comment
WHEN (NEW.anchor_path IS NULL) + (NEW.anchor_side IS NULL) + (NEW.anchor_line IS NULL) NOT IN (0, 3)
     OR (NEW.anchor_path IS NOT NULL AND NEW.review_id IS NULL)
BEGIN
    SELECT RAISE(ABORT, 'a comment anchor names a review, a file, a side and a line');
END;

-- The notification kinds are a fixed list, so the table is rebuilt. A
-- `review_comment` notification names its comment, once per person.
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
                       ('needs_person', 'limit_reached', 'confirmation', 'workflow_limit',
                        'workflow_paused', 'triage_stuck', 'removal_reminder',
                        'idea_questions', 'idea_breakdown', 'review_comment')),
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
               WHEN kind = 'review_comment'
                   THEN comment_id IS NOT NULL AND message IS NOT NULL AND run_id IS NULL
                        AND firing_id IS NULL AND pause_event_id IS NULL
               ELSE run_id IS NOT NULL AND firing_id IS NULL AND pause_event_id IS NULL
                    AND comment_id IS NULL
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
