-- Reviews of a task's change. A review belongs to one revision, so a new
-- revision starts a new review with no decisions: approvals never carry over.
-- `opened_by` is NULL when Aurora opened it because a revision was added to a
-- change that has reviewers.
CREATE TABLE review (
    id           INTEGER PRIMARY KEY,
    change_id    INTEGER NOT NULL REFERENCES change (id),
    revision_id  INTEGER NOT NULL UNIQUE REFERENCES change_revision (id),
    state        TEXT NOT NULL
                 CHECK (state IN ('open', 'approved', 'changes_requested', 'rejected')),
    opened_by    INTEGER REFERENCES user (id),
    created      INTEGER NOT NULL,
    updated      INTEGER NOT NULL
);
CREATE INDEX review_by_change ON review (change_id, id);

-- Who was asked to review, a person or an agent; once per review.
CREATE TABLE review_reviewer (
    review_id     INTEGER NOT NULL REFERENCES review (id),
    user_id       INTEGER NOT NULL REFERENCES user (id),
    kind          TEXT NOT NULL CHECK (kind IN ('person', 'agent')),
    requested_by  INTEGER REFERENCES user (id),
    requested     INTEGER NOT NULL,
    PRIMARY KEY (review_id, user_id)
);

-- Decisions are never changed. `actor_kind` is the actor's own kind, so an
-- agent's approval can never be read as a person's.
CREATE TABLE review_decision (
    id          INTEGER PRIMARY KEY,
    review_id   INTEGER NOT NULL REFERENCES review (id),
    actor_id    INTEGER NOT NULL REFERENCES user (id),
    actor_kind  TEXT NOT NULL CHECK (actor_kind IN ('person', 'agent')),
    decision    TEXT NOT NULL CHECK (decision IN ('approve', 'request_changes', 'reject')),
    note        TEXT CHECK (note IS NULL OR length(note) <= 2000),
    created     INTEGER NOT NULL
);
CREATE INDEX review_decision_by_review ON review_decision (review_id, id);

CREATE TRIGGER review_decision_immutable BEFORE UPDATE ON review_decision
BEGIN
    SELECT RAISE(ABORT, 'a review decision never changes');
END;

CREATE TRIGGER review_decision_actor_kind BEFORE INSERT ON review_decision
WHEN NEW.actor_kind IS NOT (SELECT CASE role WHEN 'agent' THEN 'agent' ELSE 'person' END
                            FROM user WHERE id = NEW.actor_id)
BEGIN
    SELECT RAISE(ABORT, 'a decision is stored with the kind of its actor');
END;

CREATE TRIGGER review_reviewer_kind BEFORE INSERT ON review_reviewer
WHEN NEW.kind IS NOT (SELECT CASE role WHEN 'agent' THEN 'agent' ELSE 'person' END
                      FROM user WHERE id = NEW.user_id)
BEGIN
    SELECT RAISE(ABORT, 'a reviewer is stored with the kind of its user');
END;
