-- Remote workers: machines that run agents for this server. A worker is paired
-- with a one-time code and then acts through a key of the kind `worker`, which
-- belongs to a user made for that worker alone and can reach only the worker
-- routes. Its settings live here, one row per change, so the history is kept.

-- Keys made before this migration are ordinary keys.
ALTER TABLE api_key ADD COLUMN kind TEXT NOT NULL DEFAULT 'user'
    CHECK (kind IN ('user', 'worker'));

CREATE TABLE workers (
    id           INTEGER PRIMARY KEY,
    name         TEXT NOT NULL,
    user_id      INTEGER NOT NULL UNIQUE REFERENCES user (id),
    key_id       INTEGER NOT NULL UNIQUE REFERENCES api_key (id),
    -- The worker program's version, as it said when pairing.
    version      TEXT NOT NULL DEFAULT '',
    paired_by    INTEGER REFERENCES user (id),
    created      INTEGER NOT NULL,
    revoked      INTEGER,
    last_seen    INTEGER,
    last_address TEXT
);

-- Two live workers never share a name; a revoked one frees it.
CREATE UNIQUE INDEX workers_live_name ON workers (name COLLATE NOCASE)
    WHERE revoked IS NULL;

CREATE TABLE worker_settings (
    id            INTEGER PRIMARY KEY,
    worker_id     INTEGER NOT NULL REFERENCES workers (id),
    version       INTEGER NOT NULL CHECK (version >= 1),
    settings_json TEXT NOT NULL,
    changed_by    INTEGER REFERENCES user (id),
    changed       INTEGER NOT NULL,
    UNIQUE (worker_id, version)
);

-- What the worker last reported about each tool it knows.
CREATE TABLE worker_tools (
    worker_id INTEGER NOT NULL REFERENCES workers (id),
    name      TEXT NOT NULL,
    version   TEXT NOT NULL DEFAULT '',
    path      TEXT NOT NULL DEFAULT '',
    status    TEXT NOT NULL CHECK (status IN ('ok', 'missing', 'broken')),
    signed_in TEXT NOT NULL DEFAULT 'unknown' CHECK (signed_in IN ('yes', 'no', 'unknown')),
    checked   INTEGER NOT NULL,
    PRIMARY KEY (worker_id, name)
);

-- Only the SHA-256 of a code is stored. A code is used once: `used` and
-- `worker_id` are set together by the pairing.
CREATE TABLE pairing_codes (
    id         INTEGER PRIMARY KEY,
    code_hash  TEXT NOT NULL UNIQUE CHECK (length(code_hash) = 64),
    created_by INTEGER NOT NULL REFERENCES user (id),
    created    INTEGER NOT NULL,
    expires    INTEGER NOT NULL,
    used       INTEGER,
    worker_id  INTEGER REFERENCES workers (id),
    CHECK ((used IS NULL) = (worker_id IS NULL))
);
