-- The inbox's own data: who an item is given to and until when it is put
-- aside, and a history of what people did from the inbox. Everything else
-- about an item is derived. An item is named by its project, subject and
-- number, not by a key into the card or idea, so the row outlives nothing it
-- refers to: an item that is gone simply has no row read for it.
--
-- `assigned` and `deferred` are when each was last set. A choice applies to
-- an item only while the item has been waiting since before it was made; a
-- later item about the same card starts without it (see `inbox_triage`).

CREATE TABLE inbox_triage (
    id             INTEGER PRIMARY KEY,
    project_id     INTEGER NOT NULL REFERENCES project (id),
    subject        TEXT NOT NULL CHECK (subject IN ('card', 'idea')),
    number         INTEGER NOT NULL,
    assignee_id    INTEGER REFERENCES user (id),
    assigned       INTEGER,
    deferred_until INTEGER,
    deferred       INTEGER,
    UNIQUE (project_id, subject, number)
);

CREATE TABLE inbox_history (
    id         INTEGER PRIMARY KEY,
    time       INTEGER NOT NULL,
    actor_id   INTEGER NOT NULL REFERENCES user (id),
    project_id INTEGER NOT NULL REFERENCES project (id),
    subject    TEXT NOT NULL CHECK (subject IN ('card', 'idea')),
    number     INTEGER NOT NULL,
    kind       TEXT NOT NULL,
    action     TEXT NOT NULL,
    detail     TEXT NOT NULL DEFAULT ''
);

CREATE INDEX inbox_history_by_time ON inbox_history (time, id);
