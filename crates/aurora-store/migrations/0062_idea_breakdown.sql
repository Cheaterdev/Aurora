-- What the check found wrong with a proposal (an empty list passed), and when a
-- passing one was accepted.
ALTER TABLE idea_proposal ADD COLUMN problems_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE idea_proposal ADD COLUMN accepted INTEGER;
ALTER TABLE idea_proposal ADD COLUMN accepted_by INTEGER REFERENCES user (id);
ALTER TABLE idea_proposal ADD COLUMN initiative_id INTEGER
    REFERENCES initiative (id) ON DELETE SET NULL;

-- Ideas whose passing proposals are accepted without asking.
CREATE TABLE idea_trust (
    idea_id    INTEGER PRIMARY KEY REFERENCES idea (id),
    created    INTEGER NOT NULL,
    created_by INTEGER NOT NULL REFERENCES user (id)
);

-- The card made for a task of an accepted proposal.
CREATE TABLE idea_card (
    issue_id     INTEGER PRIMARY KEY REFERENCES issue (id) ON DELETE CASCADE,
    idea_id      INTEGER NOT NULL REFERENCES idea (id),
    proposal_id  INTEGER NOT NULL REFERENCES idea_proposal (id),
    idea_version INTEGER NOT NULL CHECK (idea_version >= 1),
    task_key     TEXT NOT NULL,
    UNIQUE (proposal_id, task_key)
);

CREATE INDEX idea_card_by_idea ON idea_card (idea_id);

CREATE TABLE idea_card_requirement (
    issue_id       INTEGER NOT NULL REFERENCES idea_card (issue_id) ON DELETE CASCADE,
    requirement_id INTEGER NOT NULL REFERENCES idea_requirement (id) ON DELETE CASCADE,
    PRIMARY KEY (issue_id, requirement_id)
);

CREATE INDEX idea_card_requirement_by_requirement ON idea_card_requirement (requirement_id);

-- The notification kinds are a fixed list, so the table is rebuilt. An
-- `idea_breakdown` notification names its idea in its own words.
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
                        'workflow_paused', 'triage_stuck', 'removal_reminder',
                        'idea_questions', 'idea_breakdown')),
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
               WHEN kind IN ('triage_stuck', 'removal_reminder', 'idea_questions',
                             'idea_breakdown')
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
