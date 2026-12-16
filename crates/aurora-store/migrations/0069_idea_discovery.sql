-- The discovery report a planner writes on an idea before it proposes a
-- breakdown: at most one per version of the idea, never changed afterwards.
CREATE TABLE idea_discovery (
    id           INTEGER PRIMARY KEY,
    idea_id      INTEGER NOT NULL REFERENCES idea (id),
    idea_version INTEGER NOT NULL,
    report_json  TEXT NOT NULL,
    created      INTEGER NOT NULL,
    created_by   INTEGER NOT NULL REFERENCES user (id),
    UNIQUE (idea_id, idea_version)
) STRICT;

-- Existing cards and initiatives a proposal looks like repeating, found when it
-- was made. Shown to the person who decides; they do not fail the check.
ALTER TABLE idea_proposal ADD COLUMN duplicates_json TEXT NOT NULL DEFAULT '[]';
