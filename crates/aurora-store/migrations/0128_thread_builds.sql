-- The build folder key of a team's threads in a project, kept from before an
-- old thread is removed: the key is otherwise that of the team's first thread,
-- and the folder would be built again from nothing under another one.
CREATE TABLE thread_build (
    agent_id   INTEGER NOT NULL REFERENCES agent (id) ON DELETE CASCADE,
    project_id INTEGER NOT NULL REFERENCES project (id) ON DELETE CASCADE,
    build_key  INTEGER NOT NULL,
    PRIMARY KEY (agent_id, project_id)
) STRICT;
