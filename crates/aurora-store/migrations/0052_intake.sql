-- The intake gate of a project: new cards wait in a wanted column, and a card
-- enters the working list only when it passes the readiness checks. No row
-- means the gate is off.
CREATE TABLE intake_policy (
    project_id       INTEGER PRIMARY KEY REFERENCES project (id) ON DELETE CASCADE,
    enabled          INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    wanted_column_id INTEGER REFERENCES "column" (id) ON DELETE SET NULL,
    route_people     INTEGER NOT NULL CHECK (route_people IN (0, 1)),
    route_agents     INTEGER NOT NULL CHECK (route_agents IN (0, 1)),
    triage_agent_id  INTEGER REFERENCES user (id),
    -- A JSON list of check names, and a JSON object of such lists by issue type id.
    checks           TEXT NOT NULL,
    type_checks      TEXT NOT NULL
);

-- What was said about a card that the checks cannot read from the card itself.
CREATE TABLE issue_readiness (
    issue_id          INTEGER PRIMARY KEY REFERENCES issue (id) ON DELETE CASCADE,
    -- The links as they were when they were reviewed; any change to them
    -- makes the review stale.
    reviewed_links    TEXT,
    standalone_reason TEXT,
    open_question     TEXT
);
