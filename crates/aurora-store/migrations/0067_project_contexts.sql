CREATE TABLE project_context (
    id INTEGER PRIMARY KEY,
    project_id INTEGER NOT NULL REFERENCES project(id),
    name TEXT NOT NULL COLLATE NOCASE,
    instructions TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 1,
    archived INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1)),
    UNIQUE (project_id, name)
);

ALTER TABLE issue ADD COLUMN context_id INTEGER REFERENCES project_context(id);
CREATE INDEX issue_project_context ON issue(project_id, context_id) WHERE context_id IS NOT NULL;

CREATE TABLE project_context_agent (
    context_id INTEGER NOT NULL REFERENCES project_context(id),
    agent_id INTEGER NOT NULL REFERENCES agent(id),
    model TEXT,
    effort TEXT,
    active INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0, 1)),
    generation INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (context_id, agent_id)
);

-- Reuse the runner's private session storage and per-session queue. A slot is
-- immutable apart from the session state, so queued runs keep their snapshot.
ALTER TABLE agent_context ADD COLUMN project_owned INTEGER NOT NULL DEFAULT 0;
CREATE TABLE project_context_session (
    session_id INTEGER PRIMARY KEY REFERENCES agent_context(id),
    context_id INTEGER NOT NULL REFERENCES project_context(id),
    agent_id INTEGER NOT NULL REFERENCES agent(id),
    revision INTEGER NOT NULL,
    generation INTEGER NOT NULL,
    profile TEXT NOT NULL,
    UNIQUE (context_id, agent_id, revision, generation, profile)
);

ALTER TABLE run ADD COLUMN project_context_id INTEGER REFERENCES project_context(id);
ALTER TABLE run ADD COLUMN project_context_name TEXT;
ALTER TABLE run ADD COLUMN project_context_revision INTEGER;
ALTER TABLE run ADD COLUMN context_model TEXT;
ALTER TABLE run ADD COLUMN context_effort TEXT;
