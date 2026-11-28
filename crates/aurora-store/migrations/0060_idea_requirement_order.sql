-- The order people give the requirements of an idea. Existing rows keep the
-- order they were added in.
ALTER TABLE idea_requirement ADD COLUMN position INTEGER NOT NULL DEFAULT 0;

UPDATE idea_requirement SET position = id;
