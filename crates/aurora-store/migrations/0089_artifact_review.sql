-- Review of artifact revisions. A revision is `pending` until a decision that
-- counts approves or rejects it; a new revision starts `pending` again and the
-- decisions on the earlier ones stay as history. Decisions are never changed.
-- `counted` records whether the decision moved the state: an agent's decision
-- is kept either way but moves it only while the project's "agent approvals
-- count" setting is on.
ALTER TABLE artifact_revision ADD COLUMN review_state TEXT NOT NULL DEFAULT 'pending'
    CHECK (review_state IN ('pending', 'approved', 'rejected'));

CREATE TABLE artifact_decision (
    id          INTEGER PRIMARY KEY,
    revision_id INTEGER NOT NULL REFERENCES artifact_revision (id) ON DELETE CASCADE,
    actor_id    INTEGER NOT NULL REFERENCES user (id),
    actor_kind  TEXT NOT NULL CHECK (actor_kind IN ('person', 'agent')),
    decision    TEXT NOT NULL CHECK (decision IN ('approve', 'reject')),
    reason      TEXT CHECK (reason IS NULL OR length(reason) <= 2000),
    counted     INTEGER NOT NULL CHECK (counted IN (0, 1)),
    created     INTEGER NOT NULL
);
CREATE INDEX artifact_decision_by_revision ON artifact_decision (revision_id, id);

CREATE TRIGGER artifact_decision_immutable BEFORE UPDATE ON artifact_decision
BEGIN
    SELECT RAISE(ABORT, 'an artifact decision never changes');
END;

CREATE TRIGGER artifact_decision_actor_kind BEFORE INSERT ON artifact_decision
WHEN NEW.actor_kind IS NOT (SELECT CASE role WHEN 'agent' THEN 'agent' ELSE 'person' END
                            FROM user WHERE id = NEW.actor_id)
BEGIN
    SELECT RAISE(ABORT, 'a decision is stored with the kind of its actor');
END;

-- The inbox and the completion gate look for revisions that wait.
CREATE INDEX artifact_revision_pending ON artifact_revision (artifact_id)
    WHERE review_state = 'pending';

-- A comment on one revision of an artifact. Like a review's comments, these
-- are left out of the card's own discussion.
ALTER TABLE comment ADD COLUMN artifact_revision_id INTEGER
    REFERENCES artifact_revision (id) ON DELETE SET NULL;
CREATE INDEX comment_by_artifact_revision ON comment (artifact_revision_id, id)
    WHERE artifact_revision_id IS NOT NULL;

-- Off by default: when on, an agent cannot complete a card while the newest
-- revision of any of its artifacts is not approved.
ALTER TABLE completion_policy ADD COLUMN require_artifacts_approved INTEGER NOT NULL DEFAULT 0
    CHECK (require_artifacts_approved IN (0, 1));
