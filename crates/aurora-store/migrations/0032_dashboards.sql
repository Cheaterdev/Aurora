-- Declarative dashboards: a dashboard is a JSON definition (a title and a list
-- of widgets) that the server evaluates against issues and runs when someone
-- opens it. The definition is data, never code: it is checked when it is saved
-- and again each time it is evaluated.
--
-- `extension_id` is NULL for a dashboard a person made and names the extension
-- that shipped it otherwise. An extension changes and deletes only its own;
-- deleting the extension deletes them (the store does it in the same
-- transaction, one event each, before the row goes).

CREATE TABLE dashboard (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    name            TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 40),
    title           TEXT NOT NULL CHECK (length(title) BETWEEN 1 AND 80),
    definition_json TEXT NOT NULL CHECK (json_valid(definition_json)),
    extension_id    INTEGER REFERENCES extension (id),
    created_by      INTEGER NOT NULL REFERENCES user (id),
    created         INTEGER NOT NULL,
    updated         INTEGER NOT NULL
);

CREATE UNIQUE INDEX dashboard_name ON dashboard (name);
CREATE INDEX dashboard_by_extension ON dashboard (extension_id) WHERE extension_id IS NOT NULL;
