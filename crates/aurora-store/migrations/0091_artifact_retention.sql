-- Retention of artifact files. A removed file keeps its revision row (hash,
-- size, provenance); `file_removed` is set before the file is deleted, so a
-- crash in between leaves a file the next pass deletes.
ALTER TABLE artifact_revision ADD COLUMN file_removed INTEGER;

-- A project's own limits; an empty value means the server's size limit and no
-- limit on the number of revisions.
CREATE TABLE artifact_retention (
    project_id      INTEGER PRIMARY KEY REFERENCES project (id) ON DELETE CASCADE,
    max_total_bytes INTEGER CHECK (max_total_bytes IS NULL OR max_total_bytes >= 1),
    max_revisions   INTEGER CHECK (max_revisions IS NULL OR max_revisions >= 1),
    updated         INTEGER NOT NULL
);
