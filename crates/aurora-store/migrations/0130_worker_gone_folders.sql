-- A context's id names its folder on a worker, so an id is never given twice:
-- the highest one ever removed, however it was removed.
CREATE TABLE context_removed (
    one  INTEGER PRIMARY KEY CHECK (one = 1),
    last INTEGER NOT NULL
) STRICT;
INSERT INTO context_removed (one, last) VALUES (1, 0);
CREATE TRIGGER agent_context_removed AFTER DELETE ON agent_context
BEGIN
    UPDATE context_removed SET last = MAX(last, OLD.id);
END;

-- Folders of removed threads that a worker has yet to say it removed.
CREATE TABLE worker_gone_folder (
    worker_id  INTEGER NOT NULL REFERENCES workers (id) ON DELETE CASCADE,
    context_id INTEGER NOT NULL,
    PRIMARY KEY (worker_id, context_id)
) STRICT;
