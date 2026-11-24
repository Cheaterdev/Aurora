-- Choosing the context of a run.
--
-- An agent has an ordered list of rules (first match wins) that map an issue to
-- a context NAME, and a default context name for an issue no rule matches. A
-- rule's condition is one kind (`label`: the issue has the label of that name;
-- `issue_type`: the issue has the type of that name), compared without regard
-- to case. The target is a name, not an id, so a rule may name a context that
-- does not exist yet: it is created empty the first time a run needs it
-- (`agent_context.created_by_rule`).
--
-- A run records why it used its context (`context_reason`: chosen by hand,
-- single-context agent, rule n, default).

ALTER TABLE agent ADD COLUMN default_context TEXT
    CHECK (default_context IS NULL OR length(default_context) BETWEEN 1 AND 100);

CREATE TABLE agent_context_rule (
    id       INTEGER PRIMARY KEY,
    agent_id INTEGER NOT NULL REFERENCES agent (id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position >= 1),
    kind     TEXT NOT NULL CHECK (kind IN ('label', 'issue_type')),
    value    TEXT NOT NULL CHECK (length(value) BETWEEN 1 AND 100),
    context  TEXT NOT NULL CHECK (length(context) BETWEEN 1 AND 100),
    UNIQUE (agent_id, position)
);

ALTER TABLE agent_context ADD COLUMN created_by_rule INTEGER NOT NULL DEFAULT 0
    CHECK (created_by_rule IN (0, 1));

ALTER TABLE run ADD COLUMN context_reason TEXT;
