-- The coordinator also takes the work of an approved plan, which needs no
-- cycle: such a row has no `cycle_id`. A card is still taken, retried and asked
-- about once per cycle, or once without one.
CREATE TABLE coordinator_pick_new (
    cycle_id INTEGER REFERENCES cycle (id),
    issue_id INTEGER NOT NULL REFERENCES issue (id),
    picked   INTEGER NOT NULL,
    run_id   INTEGER REFERENCES run (id)
);
INSERT INTO coordinator_pick_new SELECT cycle_id, issue_id, picked, run_id FROM coordinator_pick;
DROP TABLE coordinator_pick;
ALTER TABLE coordinator_pick_new RENAME TO coordinator_pick;

CREATE UNIQUE INDEX coordinator_pick_once ON coordinator_pick (IFNULL(cycle_id, 0), issue_id);
CREATE INDEX coordinator_pick_by_run ON coordinator_pick (run_id);

CREATE TABLE coordinator_follow_new (
    cycle_id     INTEGER REFERENCES cycle (id),
    issue_id     INTEGER NOT NULL REFERENCES issue (id),
    retried      INTEGER,
    retry_run_id INTEGER REFERENCES run (id),
    asked        INTEGER,
    asked_run_id INTEGER REFERENCES run (id),
    question     TEXT
);
INSERT INTO coordinator_follow_new
    SELECT cycle_id, issue_id, retried, retry_run_id, asked, asked_run_id, question
    FROM coordinator_follow;
DROP TABLE coordinator_follow;
ALTER TABLE coordinator_follow_new RENAME TO coordinator_follow;

CREATE UNIQUE INDEX coordinator_follow_once
    ON coordinator_follow (IFNULL(cycle_id, 0), issue_id);
CREATE INDEX coordinator_follow_by_run ON coordinator_follow (retry_run_id);
CREATE INDEX coordinator_follow_asked ON coordinator_follow (asked_run_id)
    WHERE asked IS NOT NULL;
