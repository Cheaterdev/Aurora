-- Agent contexts: named, stored sessions per agent.
--
-- A context is the agent program's own saved session, kept as an opaque
-- reference (`session_ref`) the core never interprets. It may hold secrets, so
-- it is never copied into an event. Contexts live in the data file, so backups
-- include them.
--
-- `agent.context_mode` is 'single' (one lasting context, for a coordinator) or
-- 'multi' (named contexts, for a builder). `agent.manage_contexts` lets the
-- agent's own keys create and edit its contexts; a person always may.

ALTER TABLE agent ADD COLUMN context_mode TEXT NOT NULL DEFAULT 'multi'
    CHECK (context_mode IN ('single', 'multi'));
ALTER TABLE agent ADD COLUMN manage_contexts INTEGER NOT NULL DEFAULT 0
    CHECK (manage_contexts IN (0, 1));

CREATE TABLE agent_context (
    id                   INTEGER PRIMARY KEY,
    agent_id             INTEGER NOT NULL REFERENCES agent (id),
    name                 TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 100),
    status               TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'archived')),
    session_ref          TEXT,
    created_by           INTEGER NOT NULL REFERENCES user (id),
    created              INTEGER NOT NULL,
    updated              INTEGER NOT NULL,
    last_used            INTEGER,
    last_run_id          INTEGER REFERENCES run (id),
    instructions         TEXT NOT NULL DEFAULT '',
    -- Raised by every edit that changes the text; the first version is 1.
    instructions_version INTEGER NOT NULL DEFAULT 1 CHECK (instructions_version >= 1),
    -- Who wrote the current text.
    instructions_by      INTEGER NOT NULL REFERENCES user (id),
    UNIQUE (agent_id, name)
);
