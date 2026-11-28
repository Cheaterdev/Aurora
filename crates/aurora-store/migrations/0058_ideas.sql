-- Ideas of a project, kept apart from issues: free text with a stage, a version
-- that rises with every edit of the idea or its requirements, a flat list of
-- requirements, links between ideas and links to documents. Ideas are numbered
-- per project and never deleted (dropping is a stage), so a number is never
-- reused. That both ends of a link and an attached document belong to the
-- idea's project, and which link kinds must stay free of cycles, is enforced by
-- the store.

CREATE TABLE idea (
    id               INTEGER PRIMARY KEY,
    project_id       INTEGER NOT NULL REFERENCES project (id),
    number           INTEGER NOT NULL CHECK (number >= 1),
    title            TEXT NOT NULL,
    body             TEXT NOT NULL DEFAULT '',
    stage            TEXT NOT NULL DEFAULT 'draft' CHECK (stage IN (
                         'draft', 'proposed', 'approved', 'planning', 'needs_answers',
                         'breakdown_proposed', 'in_delivery', 'done', 'dropped')),
    version          INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    approved_version INTEGER CHECK (approved_version BETWEEN 1 AND version),
    author_id        INTEGER NOT NULL REFERENCES user (id),
    author_kind      TEXT NOT NULL CHECK (author_kind IN ('person', 'assistant')),
    created          INTEGER NOT NULL,
    updated          INTEGER NOT NULL,
    UNIQUE (project_id, number)
);

CREATE TABLE idea_requirement (
    id          INTEGER PRIMARY KEY,
    idea_id     INTEGER NOT NULL REFERENCES idea (id),
    text        TEXT NOT NULL,
    kind        TEXT NOT NULL CHECK (kind IN ('must', 'should', 'question')),
    status      TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'answered', 'covered')),
    author_id   INTEGER NOT NULL REFERENCES user (id),
    author_kind TEXT NOT NULL CHECK (author_kind IN ('person', 'assistant')),
    created     INTEGER NOT NULL,
    updated     INTEGER NOT NULL
);

CREATE INDEX idea_requirement_by_idea ON idea_requirement (idea_id);

-- `conflicts_with` has no direction: it is stored with the smaller id first.
CREATE TABLE idea_link (
    id         INTEGER PRIMARY KEY,
    kind       TEXT NOT NULL CHECK (kind IN (
                   'depends_on', 'part_of', 'conflicts_with', 'refines')),
    from_idea  INTEGER NOT NULL REFERENCES idea (id),
    to_idea    INTEGER NOT NULL REFERENCES idea (id),
    created    INTEGER NOT NULL,
    created_by INTEGER NOT NULL REFERENCES user (id),
    CHECK (from_idea <> to_idea),
    UNIQUE (from_idea, kind, to_idea)
);

CREATE INDEX idea_link_by_target ON idea_link (to_idea);

CREATE TABLE idea_document (
    id          INTEGER PRIMARY KEY,
    idea_id     INTEGER NOT NULL REFERENCES idea (id),
    document_id INTEGER NOT NULL REFERENCES document (id),
    created     INTEGER NOT NULL,
    created_by  INTEGER NOT NULL REFERENCES user (id),
    UNIQUE (idea_id, document_id)
);

CREATE INDEX idea_document_by_document ON idea_document (document_id);
