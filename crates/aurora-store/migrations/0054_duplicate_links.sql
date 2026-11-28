-- A third link kind, `duplicates` (from is a duplicate of to). SQLite cannot
-- widen a CHECK constraint in place, so the table is rebuilt.

CREATE TABLE issue_link_next (
    id            INTEGER PRIMARY KEY,
    from_issue_id INTEGER NOT NULL REFERENCES issue (id) ON DELETE CASCADE,
    to_issue_id   INTEGER NOT NULL REFERENCES issue (id) ON DELETE CASCADE,
    kind          TEXT NOT NULL CHECK (kind IN ('blocks', 'relates', 'duplicates')),
    created       INTEGER NOT NULL,
    created_by    INTEGER REFERENCES user (id),
    CHECK (from_issue_id != to_issue_id),
    CHECK (kind != 'relates' OR from_issue_id < to_issue_id),
    UNIQUE (kind, from_issue_id, to_issue_id)
);

INSERT INTO issue_link_next (id, from_issue_id, to_issue_id, kind, created, created_by)
SELECT id, from_issue_id, to_issue_id, kind, created, created_by FROM issue_link;

DROP TABLE issue_link;
ALTER TABLE issue_link_next RENAME TO issue_link;

CREATE INDEX issue_link_by_from ON issue_link (from_issue_id, kind);
CREATE INDEX issue_link_by_to ON issue_link (to_issue_id, kind);
