-- A cycle is a scope of work of one project. A card is in at most one cycle
-- that is not closed; `closed` is final, so only adding a card can break that.
-- Nothing is gated by a cycle yet.

CREATE TABLE cycle (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id    INTEGER NOT NULL REFERENCES project (id),
    name          TEXT NOT NULL,
    objective     TEXT NOT NULL DEFAULT '',
    criteria      TEXT NOT NULL DEFAULT '',
    state         TEXT NOT NULL DEFAULT 'planned'
        CHECK (state IN ('planned', 'open', 'paused', 'closed')),
    initiative_id INTEGER REFERENCES initiative (id),
    position      INTEGER NOT NULL,
    created       INTEGER NOT NULL,
    updated       INTEGER NOT NULL,
    UNIQUE (project_id, name)
);

CREATE UNIQUE INDEX cycle_one_open ON cycle (project_id) WHERE state = 'open';
CREATE INDEX cycle_by_initiative ON cycle (initiative_id);

CREATE TRIGGER cycle_closed_is_final BEFORE UPDATE OF state ON cycle
WHEN OLD.state = 'closed' AND NEW.state <> 'closed'
BEGIN
    SELECT RAISE(ABORT, 'a closed cycle stays closed');
END;

CREATE TABLE cycle_card (
    cycle_id INTEGER NOT NULL REFERENCES cycle (id),
    issue_id INTEGER NOT NULL REFERENCES issue (id),
    added    INTEGER NOT NULL,
    PRIMARY KEY (cycle_id, issue_id)
);

CREATE INDEX cycle_card_by_issue ON cycle_card (issue_id);

CREATE TRIGGER cycle_card_same_project BEFORE INSERT ON cycle_card
WHEN (SELECT project_id FROM cycle WHERE id = NEW.cycle_id)
     IS NOT (SELECT project_id FROM issue WHERE id = NEW.issue_id)
BEGIN
    SELECT RAISE(ABORT, 'a cycle holds only cards of its own project');
END;

CREATE TRIGGER cycle_card_one_unclosed BEFORE INSERT ON cycle_card
WHEN (SELECT state FROM cycle WHERE id = NEW.cycle_id) <> 'closed'
     AND EXISTS (SELECT 1 FROM cycle_card m JOIN cycle c ON c.id = m.cycle_id
                 WHERE m.issue_id = NEW.issue_id AND m.cycle_id <> NEW.cycle_id
                   AND c.state <> 'closed')
BEGIN
    SELECT RAISE(ABORT, 'a card is in at most one cycle that is not closed');
END;
