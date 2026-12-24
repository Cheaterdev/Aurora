-- Every idea becomes its initiative. This file only makes room: the rows are
-- moved by `idea_conversion` and the old names come back as views in
-- `0104_ideas_into_initiatives_finish.sql`, all in one transaction.
--
-- Renaming keeps the foreign keys of the planning tables pointing at the
-- idea's record.
DROP TRIGGER idea_search_insert;
DROP TRIGGER idea_search_update;
DROP TRIGGER idea_search_delete;
DROP VIEW idea_search_text;

ALTER TABLE idea RENAME TO idea_record;
ALTER TABLE idea_record ADD COLUMN initiative_id INTEGER REFERENCES initiative (id);
ALTER TABLE idea_record ADD COLUMN kept_title TEXT;
