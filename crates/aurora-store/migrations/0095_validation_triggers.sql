-- Runs queued by the validation policy. `trigger_kind` is NULL for a run the
-- owner started by definition and revision. `tested` is the commit to test when
-- it is not the revision's own: the result of integrating it. A policy trigger
-- queues one run per definition, revision, tested commit and trigger, however
-- often its event is delivered.
ALTER TABLE validation_run ADD COLUMN trigger_kind TEXT;
ALTER TABLE validation_run ADD COLUMN tested TEXT;

CREATE UNIQUE INDEX validation_run_once ON validation_run
    (definition_id, revision_id, trigger_kind, COALESCE(tested, ''))
    WHERE trigger_kind IS NOT NULL;
CREATE INDEX validation_run_by_definition ON validation_run (definition_id, id);

-- The tasks a run of an initiative's completion covers. It says their work is
-- in the tested commit, not that each was proven by itself.
CREATE TABLE validation_run_covers (
    run_id   INTEGER NOT NULL REFERENCES validation_run (id) ON DELETE CASCADE,
    issue_id INTEGER NOT NULL REFERENCES issue (id) ON DELETE CASCADE,
    PRIMARY KEY (run_id, issue_id)
);
