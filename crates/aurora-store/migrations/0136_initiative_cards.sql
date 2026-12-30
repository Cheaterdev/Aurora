-- The top card each initiative was turned into.
CREATE TABLE initiative_card (
    initiative_id INTEGER PRIMARY KEY REFERENCES initiative (id) ON DELETE CASCADE,
    issue_id      INTEGER NOT NULL UNIQUE REFERENCES issue (id) ON DELETE CASCADE
);
