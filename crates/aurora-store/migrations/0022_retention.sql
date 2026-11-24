-- Retention. The event log stays append-only except for one narrow, recorded
-- exception: `retention::prune_events` may delete operational events (a fixed
-- list of kinds) in a transaction that first inserts the single `retention_gate`
-- row. Every deletion adds a `event_pruned` row, so a missing event is either
-- accounted for there or a lost event (`events.ids` checks the sum).

CREATE TABLE retention_gate (
    one INTEGER PRIMARY KEY CHECK (one = 1)
);

CREATE TABLE event_pruned (
    id       INTEGER PRIMARY KEY,
    at       INTEGER NOT NULL,
    count    INTEGER NOT NULL CHECK (count > 0),
    first_id INTEGER NOT NULL,
    last_id  INTEGER NOT NULL
);

DROP TRIGGER event_no_delete;
CREATE TRIGGER event_no_delete BEFORE DELETE ON event
WHEN NOT EXISTS (SELECT 1 FROM retention_gate)
BEGIN
    SELECT RAISE(ABORT, 'event is append-only');
END;

-- Set when retention removed the run's transcript file. The size recorded when
-- the run ended is kept; the file is gone on purpose.
ALTER TABLE run ADD COLUMN transcript_removed INTEGER;
