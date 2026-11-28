-- The text a person first wrote on a card. It is written once; later edits
-- change the card only, so the two can be compared.
CREATE TABLE issue_original (
    issue_id    INTEGER PRIMARY KEY REFERENCES issue (id) ON DELETE CASCADE,
    title       TEXT NOT NULL,
    description TEXT NOT NULL,
    author_id   INTEGER NOT NULL REFERENCES user (id),
    created     INTEGER NOT NULL
);

CREATE TRIGGER issue_original_unchanged BEFORE UPDATE ON issue_original
BEGIN
    SELECT RAISE(ABORT, 'the original text of a card is never changed');
END;

-- Set while the triage of a waiting card is under way.
ALTER TABLE issue_readiness
    ADD COLUMN triaging INTEGER NOT NULL DEFAULT 0 CHECK (triaging IN (0, 1));
