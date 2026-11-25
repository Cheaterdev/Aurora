-- The code an issue says it touches, and what a run actually changed.
--
--   `issue_area`            one row per declared area of an issue: a folder or a
--                           file of the repository (`crates/aurora-store`,
--                           `docs/api.md`) or a named area (`@store`). Stored
--                           normalised (see `areas::normalize`); position keeps
--                           the order the person gave.
--   `run.area_override`     1 when a person released a run that was held back
--                           because its areas overlap another run's. The hold is
--                           not checked again for that run.
--   `run.changed_paths`     JSON array of the files the run's working copy
--                           changed (uncommitted, untracked and committed),
--                           capped; NULL when nobody looked or there was no
--                           working copy. Compared with the declared areas when
--                           read, never stored as a verdict.
--   `run.changed_paths_cut` 1 when the list was cut at its cap.
CREATE TABLE issue_area (
    issue_id INTEGER NOT NULL REFERENCES issue (id) ON DELETE CASCADE,
    area     TEXT NOT NULL CHECK (length(area) BETWEEN 1 AND 300),
    position INTEGER NOT NULL,
    PRIMARY KEY (issue_id, area)
);

ALTER TABLE run ADD COLUMN area_override INTEGER NOT NULL DEFAULT 0 CHECK (area_override IN (0, 1));
ALTER TABLE run ADD COLUMN changed_paths TEXT;
ALTER TABLE run ADD COLUMN changed_paths_cut INTEGER NOT NULL DEFAULT 0 CHECK (changed_paths_cut IN (0, 1));
