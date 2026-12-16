-- The evaluation of a delivered idea: a note comparing the outcome with the
-- idea's requirements. A person's note is confirmed when written; an agent's
-- waits for a person to confirm it. The newest row is the current one.
CREATE TABLE idea_evaluation (
    id            INTEGER PRIMARY KEY,
    idea_id       INTEGER NOT NULL REFERENCES idea (id),
    idea_version  INTEGER NOT NULL,
    note          TEXT NOT NULL,
    outcomes_json TEXT NOT NULL,
    author_kind   TEXT NOT NULL,
    created       INTEGER NOT NULL,
    created_by    INTEGER NOT NULL REFERENCES user (id),
    confirmed     INTEGER,
    confirmed_by  INTEGER REFERENCES user (id)
) STRICT;

CREATE INDEX idea_evaluation_idea ON idea_evaluation (idea_id, id);
