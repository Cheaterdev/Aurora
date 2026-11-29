-- The card an idea's planner runs on: one per idea, reused every time planning
-- is due.
CREATE TABLE idea_planner_card (
    idea_id  INTEGER PRIMARY KEY REFERENCES idea (id),
    issue_id INTEGER NOT NULL UNIQUE REFERENCES issue (id) ON DELETE CASCADE,
    created  INTEGER NOT NULL
) STRICT;
