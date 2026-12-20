-- Integrating a task's change into the project's base branch. Off until the
-- project allows it.
ALTER TABLE project ADD COLUMN allow_integration INTEGER NOT NULL DEFAULT 0;

-- One row per request to integrate a change, by its request id, so a repeat
-- answers the same and a request cut off by a crash can be finished.
-- `revision` is the change's revision asked for, `result` the base branch's
-- revision once integrated, `files` the conflicting paths (JSON list).
CREATE TABLE change_integration (
    id            INTEGER PRIMARY KEY,
    change_id     INTEGER NOT NULL REFERENCES change (id),
    request_id    TEXT NOT NULL,
    requested_by  INTEGER REFERENCES user (id),
    target        TEXT NOT NULL,
    revision      TEXT NOT NULL,
    state         TEXT NOT NULL
                  CHECK (state IN ('pending', 'integrated', 'conflict', 'failed')),
    result        TEXT,
    files         TEXT,
    message       TEXT,
    created       INTEGER NOT NULL,
    updated       INTEGER NOT NULL,
    UNIQUE (change_id, request_id)
);
