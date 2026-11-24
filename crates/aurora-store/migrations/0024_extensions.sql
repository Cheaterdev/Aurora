-- Extensions: out-of-process programs registered from a manifest.
--
-- An extension acts as its own user (`user_id`, role 'agent', no password) with
-- exactly one API key (`key_id`), so everything it does is recorded under its
-- own name. The user is looked up as an extension through this table; the
-- `user.kind` check cannot be widened in place, so the kind shown to clients is
-- computed from it.
--
-- `permissions` and `subscribes` are JSON arrays of text. The key itself is
-- only ever stored as a hash in `api_key`. The extension's event cursor is the
-- `consumer_cursor` named `extension.<name>`.

CREATE TABLE extension (
    id          INTEGER PRIMARY KEY,
    name        TEXT NOT NULL UNIQUE CHECK (length(name) BETWEEN 1 AND 40),
    user_id     INTEGER NOT NULL UNIQUE REFERENCES user (id),
    key_id      INTEGER NOT NULL UNIQUE REFERENCES api_key (id),
    version     TEXT NOT NULL CHECK (length(version) BETWEEN 1 AND 64),
    api_version INTEGER NOT NULL CHECK (api_version >= 1),
    description TEXT NOT NULL DEFAULT '',
    permissions TEXT NOT NULL,
    subscribes  TEXT,
    enabled     INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_by  INTEGER NOT NULL REFERENCES user (id),
    created     INTEGER NOT NULL,
    updated     INTEGER NOT NULL
);
