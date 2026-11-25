-- Webhooks: send the events of one project to another system.
--
-- A webhook has its own event cursor, the `consumer_cursor` named
-- `webhook.<id>`. For each event that matches, the consumer writes one
-- `webhook_delivery` row in the same transaction that moves the cursor;
-- `UNIQUE (webhook_id, event_id)` makes a repeated delivery of an event create
-- the row once. A sender task then sends the due rows and records every try in
-- `webhook_attempt`.
--
-- The signing secret lives in its own table so that no query that lists or
-- reads webhooks can return it by accident. It cannot be hashed (it signs
-- each request), so it is stored as it is: the data file already holds every
-- credential the server needs to run, and a backup holds it too.
--
-- `round_attempts` and `round_started` count from the last time a person asked
-- for a redelivery, so a redelivery gets the same try budget as a new one;
-- `attempts` counts every try ever made.

CREATE TABLE webhook (
    id                   INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id           INTEGER NOT NULL REFERENCES project (id),
    name                 TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 80),
    url                  TEXT NOT NULL CHECK (length(url) BETWEEN 1 AND 2048),
    kinds_json           TEXT NOT NULL CHECK (json_valid(kinds_json)),
    enabled              INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    disabled_reason      TEXT,
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    created_by           INTEGER NOT NULL REFERENCES user (id),
    created              INTEGER NOT NULL,
    updated              INTEGER NOT NULL
);

CREATE UNIQUE INDEX webhook_name ON webhook (project_id, name COLLATE NOCASE);

CREATE TABLE webhook_secret (
    webhook_id INTEGER PRIMARY KEY REFERENCES webhook (id) ON DELETE CASCADE,
    secret     TEXT NOT NULL
);

CREATE TABLE webhook_delivery (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    webhook_id     INTEGER NOT NULL REFERENCES webhook (id) ON DELETE CASCADE,
    event_id       INTEGER NOT NULL,
    kind           TEXT NOT NULL,
    state          TEXT NOT NULL CHECK (state IN ('pending', 'delivered', 'failed')),
    attempts       INTEGER NOT NULL DEFAULT 0,
    round_attempts INTEGER NOT NULL DEFAULT 0,
    round_started  INTEGER NOT NULL,
    next_attempt   INTEGER NOT NULL,
    created        INTEGER NOT NULL,
    finished       INTEGER,
    UNIQUE (webhook_id, event_id)
);

CREATE INDEX webhook_delivery_due ON webhook_delivery (next_attempt) WHERE state = 'pending';
CREATE INDEX webhook_delivery_by_webhook ON webhook_delivery (webhook_id, id);

CREATE TABLE webhook_attempt (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    delivery_id INTEGER NOT NULL REFERENCES webhook_delivery (id) ON DELETE CASCADE,
    attempt     INTEGER NOT NULL,
    time        INTEGER NOT NULL,
    outcome     TEXT NOT NULL CHECK (outcome IN ('ok', 'failed', 'refused')),
    status      INTEGER,
    duration_ms INTEGER NOT NULL,
    response    TEXT NOT NULL DEFAULT '',
    error       TEXT NOT NULL DEFAULT ''
);

CREATE INDEX webhook_attempt_by_delivery ON webhook_attempt (delivery_id, attempt);
CREATE INDEX webhook_attempt_by_time ON webhook_attempt (time);
