-- Which row each object of an import bundle became, so that importing the same
-- bundle again updates or skips it instead of creating a second one. `source`
-- is the project key and the bundle's source name; `source_updated` is the
-- bundle's updated time at the last import, for objects that carry one.

CREATE TABLE import_source (
    source         TEXT NOT NULL,
    kind           TEXT NOT NULL,
    source_id      TEXT NOT NULL,
    aurora_id      INTEGER NOT NULL,
    source_updated INTEGER,
    imported_at    INTEGER NOT NULL,
    PRIMARY KEY (source, kind, source_id)
);
