-- Named areas: a project's map from a name (`@store`) to the path prefixes it
-- stands for. An issue that declares `@store` is compared by those prefixes.
--
--   `project_area.name`      `@` and a slug, stored normalised (lower case).
--   `project_area.prefixes`  JSON array of normalised path prefixes, never empty.
--   `project_area.position`  the order the owner gave.
CREATE TABLE project_area (
    project_id INTEGER NOT NULL REFERENCES project (id) ON DELETE CASCADE,
    name       TEXT NOT NULL CHECK (length(name) BETWEEN 2 AND 300),
    prefixes   TEXT NOT NULL CHECK (json_valid(prefixes) AND json_array_length(prefixes) > 0),
    position   INTEGER NOT NULL,
    PRIMARY KEY (project_id, name)
);
