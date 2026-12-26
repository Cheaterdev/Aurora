-- The base of an agent team in a project (see `team_base.rs`): a record of its
-- own, apart from the saved sessions of `agent_context`, so no run writes it.
-- AUTOINCREMENT: an approval names the base that was read, so ids are never
-- handed out twice.
CREATE TABLE team_base (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    team_user_id  INTEGER NOT NULL REFERENCES user (id),
    project_id    INTEGER NOT NULL REFERENCES project (id),
    slot          TEXT NOT NULL CHECK (slot IN ('in_use', 'waiting')),
    session_ref   TEXT NOT NULL,
    map           TEXT NOT NULL,
    commit_id     TEXT,
    standing_mark TEXT NOT NULL,
    tokens        INTEGER NOT NULL CHECK (tokens >= 0),
    computer      TEXT NOT NULL,
    folder        TEXT NOT NULL,
    engine        TEXT NOT NULL,
    made_by       INTEGER NOT NULL REFERENCES user (id),
    made_at       INTEGER NOT NULL,
    approved_by   INTEGER REFERENCES user (id),
    approved_at   INTEGER,
    UNIQUE (team_user_id, project_id, slot)
);
