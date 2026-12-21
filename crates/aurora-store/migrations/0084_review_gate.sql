-- Whether integrating a change needs an approval of its newest revision.
-- On by default; integration itself stays off until the owner allows it.
ALTER TABLE project ADD COLUMN require_review INTEGER NOT NULL DEFAULT 1;

-- An owner letting one revision of a change be integrated without the
-- approval the project asks for. A newer revision needs its own.
CREATE TABLE review_override (
    id INTEGER PRIMARY KEY,
    change_id INTEGER NOT NULL REFERENCES change(id),
    revision_id INTEGER NOT NULL REFERENCES change_revision(id),
    user_id INTEGER NOT NULL REFERENCES user(id),
    reason TEXT NOT NULL,
    created INTEGER NOT NULL,
    UNIQUE (change_id, revision_id)
);
