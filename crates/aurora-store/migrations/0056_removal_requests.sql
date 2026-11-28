-- The removal gate: with it on, canceling or archiving a card records a request
-- that a person decides.
ALTER TABLE intake_policy
    ADD COLUMN review_removals INTEGER NOT NULL DEFAULT 0
        CHECK (review_removals IN (0, 1));

CREATE TABLE removal_request (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    issue_id     INTEGER NOT NULL REFERENCES issue (id) ON DELETE CASCADE,
    -- What was asked for; `column_id` names the column of a cancel.
    action       TEXT NOT NULL CHECK (action IN ('cancel', 'archive')),
    column_id    INTEGER,
    requested_by INTEGER NOT NULL REFERENCES user (id),
    requested    INTEGER NOT NULL,
    reason       TEXT NOT NULL,
    -- JSON: the options the reviewer attached, each with what it will change.
    options      TEXT NOT NULL DEFAULT '[]',
    decided_by   INTEGER REFERENCES user (id),
    decided      INTEGER,
    -- The chosen option's id; null for an open or declined request.
    chosen       INTEGER,
    decision     TEXT,
    restored     INTEGER
) STRICT;

CREATE UNIQUE INDEX removal_request_open ON removal_request (issue_id)
    WHERE decided IS NULL;
