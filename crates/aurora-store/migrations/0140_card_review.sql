-- The review built into every card: where the card's finished work stands
-- between its builder and Done. `rounds` counts the times it was sent back.
CREATE TABLE card_review (
    issue_id          INTEGER PRIMARY KEY REFERENCES issue (id),
    review_id         INTEGER NOT NULL REFERENCES review (id),
    reviewer_user_id  INTEGER NOT NULL REFERENCES user (id),
    builder_run_id    INTEGER NOT NULL REFERENCES run (id),
    state             TEXT NOT NULL
                      CHECK (state IN ('reviewing', 'returned', 'passed', 'person', 'done')),
    rounds            INTEGER NOT NULL DEFAULT 0,
    updated           INTEGER NOT NULL
);
CREATE INDEX card_review_passed ON card_review (issue_id) WHERE state = 'passed';

-- The review a reviewer's run was started for.
ALTER TABLE run ADD COLUMN review_of INTEGER REFERENCES review (id);
