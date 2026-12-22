-- Artifacts of a card: results that are not source code (a screenshot, an
-- icon, a report, a build). An artifact is a name on a card; each upload is a
-- revision of it. A revision's content is either a file in the managed
-- artifact folder, found by its SHA-256 (equal files are stored once), or an
-- external URL or immutable id that Aurora never fetches.
CREATE TABLE artifact (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    issue_id   INTEGER NOT NULL REFERENCES issue (id) ON DELETE CASCADE,
    kind       TEXT NOT NULL,
    name       TEXT NOT NULL,
    created    INTEGER NOT NULL,
    created_by INTEGER REFERENCES user (id),
    UNIQUE (issue_id, name)
);

CREATE INDEX artifact_by_issue ON artifact (issue_id, id);

CREATE TABLE artifact_revision (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    artifact_id     INTEGER NOT NULL REFERENCES artifact (id) ON DELETE CASCADE,
    number          INTEGER NOT NULL CHECK (number >= 1),
    -- 'file': `sha256` names the stored file. 'external': `reference` holds the
    -- URL or immutable id and there is no hash.
    storage         TEXT NOT NULL CHECK (storage IN ('file', 'external')),
    sha256          TEXT CHECK (sha256 IS NULL OR length(sha256) = 64),
    reference       TEXT,
    size            INTEGER NOT NULL CHECK (size >= 0),
    media_type      TEXT NOT NULL,
    -- Where it came from, when known: the run that made it and the source
    -- revision (a commit) it was made from.
    run_id          INTEGER REFERENCES run (id),
    source_revision TEXT,
    created         INTEGER NOT NULL,
    created_by      INTEGER REFERENCES user (id),
    UNIQUE (artifact_id, number),
    CHECK ((storage = 'file' AND sha256 IS NOT NULL AND reference IS NULL)
        OR (storage = 'external' AND sha256 IS NULL AND reference IS NOT NULL))
);

CREATE INDEX artifact_revision_by_hash ON artifact_revision (sha256);
