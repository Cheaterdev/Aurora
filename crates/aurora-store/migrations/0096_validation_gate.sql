-- Whether integrating a change needs the checks of its newest revision to have
-- passed. Off by default.
ALTER TABLE project ADD COLUMN require_validation INTEGER NOT NULL DEFAULT 0;

-- An owner letting one revision of a change be integrated without those checks.
-- A newer revision needs its own.
CREATE TABLE validation_override (
    id INTEGER PRIMARY KEY,
    change_id INTEGER NOT NULL REFERENCES change(id),
    revision_id INTEGER NOT NULL REFERENCES change_revision(id),
    user_id INTEGER NOT NULL REFERENCES user(id),
    reason TEXT NOT NULL,
    created INTEGER NOT NULL,
    UNIQUE (change_id, revision_id)
);
