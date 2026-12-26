-- What the coordinator did about a card that came to a stop: one retry, then
-- one question, each once per cycle. The question is open in the inbox while
-- `asked_run_id` is still the card's newest run and nobody has acted since.
CREATE TABLE coordinator_follow (
    cycle_id     INTEGER NOT NULL REFERENCES cycle (id),
    issue_id     INTEGER NOT NULL REFERENCES issue (id),
    retried      INTEGER,
    retry_run_id INTEGER REFERENCES run (id),
    asked        INTEGER,
    asked_run_id INTEGER REFERENCES run (id),
    question     TEXT,
    PRIMARY KEY (cycle_id, issue_id)
);

CREATE INDEX coordinator_follow_by_run ON coordinator_follow (retry_run_id);
CREATE INDEX coordinator_follow_asked ON coordinator_follow (asked_run_id)
    WHERE asked IS NOT NULL;
