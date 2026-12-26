-- The versions of an area's instructions (see `area_versions.rs`).
-- `approved` is null while nobody has approved the version; the newest such
-- version is waiting. `project_context.instructions` stays the text in force.
CREATE TABLE project_context_version (
    context_id   INTEGER NOT NULL REFERENCES project_context (id) ON DELETE CASCADE,
    version      INTEGER NOT NULL,
    instructions TEXT NOT NULL,
    author_id    INTEGER REFERENCES user (id),
    created      INTEGER NOT NULL,
    approved_by  INTEGER REFERENCES user (id),
    approved     INTEGER,
    PRIMARY KEY (context_id, version)
) STRICT;

-- What is there was written by a person, so it counts as approved.
INSERT INTO project_context_version (context_id, version, instructions, created, approved)
SELECT id, 1, instructions, unixepoch() * 1000, unixepoch() * 1000
FROM project_context WHERE instructions <> '';
