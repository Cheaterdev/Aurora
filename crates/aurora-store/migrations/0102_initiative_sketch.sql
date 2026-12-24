-- Sketch initiatives. `sketch` is 1 from the time an initiative is a sketch
-- until the owner or an approver approves it. The status CHECK of the table
-- cannot be widened without rebuilding it and everything that points at it, so
-- the status `proposed` is derived: `stage` is what is read, `status` and
-- `sketch` are what is written. A dropped sketch is `canceled` and keeps
-- `sketch`, so reopening it needs an approval too. `version` rises with every
-- change of the name, the text or a requirement.
ALTER TABLE initiative ADD COLUMN sketch INTEGER NOT NULL DEFAULT 0 CHECK (sketch IN (0, 1));
ALTER TABLE initiative ADD COLUMN version INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1);
ALTER TABLE initiative ADD COLUMN approved_version INTEGER;
ALTER TABLE initiative ADD COLUMN stage TEXT GENERATED ALWAYS AS (
    CASE WHEN sketch = 1 AND status <> 'canceled' THEN 'proposed' ELSE status END) VIRTUAL;

CREATE TABLE initiative_requirement (
    id            INTEGER PRIMARY KEY,
    initiative_id INTEGER NOT NULL REFERENCES initiative (id) ON DELETE CASCADE,
    text          TEXT NOT NULL,
    kind          TEXT NOT NULL CHECK (kind IN ('must', 'should', 'question')),
    status        TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open', 'answered', 'covered')),
    position      INTEGER NOT NULL,
    author_id     INTEGER NOT NULL REFERENCES user (id),
    author_kind   TEXT NOT NULL CHECK (author_kind IN ('person', 'assistant')),
    created       INTEGER NOT NULL,
    updated       INTEGER NOT NULL
);

CREATE INDEX initiative_requirement_by_initiative ON initiative_requirement (initiative_id);

-- `conflicts_with` has no direction: it is stored with the smaller id first.
CREATE TABLE initiative_link (
    id              INTEGER PRIMARY KEY,
    kind            TEXT NOT NULL CHECK (kind IN (
                        'depends_on', 'part_of', 'conflicts_with', 'refines')),
    from_initiative INTEGER NOT NULL REFERENCES initiative (id) ON DELETE CASCADE,
    to_initiative   INTEGER NOT NULL REFERENCES initiative (id) ON DELETE CASCADE,
    created         INTEGER NOT NULL,
    created_by      INTEGER NOT NULL REFERENCES user (id),
    CHECK (from_initiative <> to_initiative),
    UNIQUE (from_initiative, kind, to_initiative)
);

CREATE INDEX initiative_link_by_target ON initiative_link (to_initiative);
