-- Automations: rules that react to events (when, if, then) inside the server.
--
-- `automation` holds the rules of a project. `trigger_kind` is the event kind a
-- rule reacts to; `condition_json` and `actions_json` are the declarative
-- condition and the ordered action list (see `automations.rs` for the grammar).
-- `since_event` is the newest event that existed when the rule was created or
-- last turned on: the rule never fires on that event or any before it, so
-- turning a rule on does not replay history.
--
-- `automation_firing` is the log of what rules did. A row is written in the
-- same transaction as the effect of the actions, and `UNIQUE (rule_id,
-- event_id)` is what makes a repeated delivery of an event fire a rule once.
-- It has no foreign key to `automation`: the log is audit history and outlives
-- a deleted rule (ids are never reused: AUTOINCREMENT).
--
-- `automation_origin` marks the events that a firing caused: the event that
-- started the chain, how many firings deep it is, and the rules involved. It
-- is how a rule recognises an event it (or a chain it is part of) caused.
--
-- `automation_actor` is the one user automations act as (role agent, no
-- password, no key), so everything a rule does is recorded under a name.
-- The automation consumer's cursor is the `consumer_cursor` named `automations`.

CREATE TABLE automation (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id     INTEGER NOT NULL REFERENCES project (id),
    name           TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 80),
    enabled        INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    trigger_kind   TEXT NOT NULL,
    condition_json TEXT NOT NULL CHECK (json_valid(condition_json)),
    actions_json   TEXT NOT NULL CHECK (json_valid(actions_json)),
    since_event    INTEGER NOT NULL DEFAULT 0,
    created_by     INTEGER NOT NULL REFERENCES user (id),
    created        INTEGER NOT NULL,
    updated        INTEGER NOT NULL
);

CREATE UNIQUE INDEX automation_name ON automation (project_id, name COLLATE NOCASE);
CREATE INDEX automation_by_trigger ON automation (project_id, trigger_kind) WHERE enabled = 1;

CREATE TABLE automation_firing (
    id          INTEGER PRIMARY KEY,
    rule_id     INTEGER NOT NULL,
    rule_name   TEXT NOT NULL,
    project_id  INTEGER NOT NULL REFERENCES project (id),
    event_id    INTEGER NOT NULL,
    time        INTEGER NOT NULL,
    outcome     TEXT NOT NULL CHECK (outcome IN ('fired', 'refused', 'failed')),
    reason      TEXT NOT NULL DEFAULT '',
    actions_json TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(actions_json)),
    depth       INTEGER NOT NULL,
    UNIQUE (rule_id, event_id)
);

CREATE INDEX automation_firing_by_project ON automation_firing (project_id, id);
CREATE INDEX automation_firing_by_rule_time ON automation_firing (rule_id, time);

CREATE TABLE automation_origin (
    event_id        INTEGER PRIMARY KEY,
    source_event_id INTEGER NOT NULL,
    depth           INTEGER NOT NULL CHECK (depth >= 1),
    chain           TEXT NOT NULL CHECK (json_valid(chain))
);

CREATE TABLE automation_actor (
    id      INTEGER PRIMARY KEY CHECK (id = 1),
    user_id INTEGER NOT NULL UNIQUE REFERENCES user (id)
);
