-- People the owner has let approve, drop and confirm done the ideas of one
-- project. Owners need no row. That the user is a person is checked by the
-- store, both here and again on every use.
CREATE TABLE idea_approver (
    project_id INTEGER NOT NULL REFERENCES project (id),
    user_id    INTEGER NOT NULL REFERENCES user (id),
    created    INTEGER NOT NULL,
    created_by INTEGER NOT NULL REFERENCES user (id),
    PRIMARY KEY (project_id, user_id)
);

-- One search row per idea (kind code 3), holding its text and the text of its
-- requirements. Every change of a requirement raises the idea's version in the
-- same transaction, so triggers on `idea` alone keep the row current.
-- `search_rebuild` in the store reads the same view.
CREATE VIEW idea_search_text AS
SELECT i.id AS id,
       i.project_id AS project_id,
       replace(replace(i.title, char(1), ' '), char(2), ' ') AS title,
       replace(replace(
           i.body || coalesce(char(10) || (
               SELECT group_concat(r.text, char(10))
               FROM idea_requirement r WHERE r.idea_id = i.id), ''),
           char(1), ' '), char(2), ' ') AS body
FROM idea i;

CREATE TRIGGER idea_search_insert AFTER INSERT ON idea
BEGIN
    INSERT INTO search_index (rowid, kind, project_id, ref_id, archived, title, body, ident)
    SELECT id * 4 + 3, 'idea', project_id, id, 0, title, body, ''
    FROM idea_search_text WHERE id = NEW.id;
END;

CREATE TRIGGER idea_search_update AFTER UPDATE OF title, body, version ON idea
BEGIN
    INSERT OR REPLACE INTO search_index (rowid, kind, project_id, ref_id, archived, title, body, ident)
    SELECT id * 4 + 3, 'idea', project_id, id, 0, title, body, ''
    FROM idea_search_text WHERE id = NEW.id;
END;

CREATE TRIGGER idea_search_delete AFTER DELETE ON idea
BEGIN
    DELETE FROM search_index WHERE rowid = OLD.id * 4 + 3;
END;

INSERT INTO search_index (rowid, kind, project_id, ref_id, archived, title, body, ident)
SELECT id * 4 + 3, 'idea', project_id, id, 0, title, body, '' FROM idea_search_text;
