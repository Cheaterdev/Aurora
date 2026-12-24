CREATE TABLE idea_card_requirement_new (
    issue_id       INTEGER NOT NULL REFERENCES idea_card (issue_id) ON DELETE CASCADE,
    requirement_id INTEGER NOT NULL REFERENCES initiative_requirement (id) ON DELETE CASCADE,
    PRIMARY KEY (issue_id, requirement_id)
);
INSERT INTO idea_card_requirement_new (issue_id, requirement_id)
SELECT issue_id, requirement_id FROM idea_card_requirement;
DROP TABLE idea_card_requirement;
ALTER TABLE idea_card_requirement_new RENAME TO idea_card_requirement;
CREATE INDEX idea_card_requirement_by_requirement ON idea_card_requirement (requirement_id);

DROP TABLE idea_requirement;
DROP TABLE idea_link;
DROP TABLE idea_document;

-- `approved_version` first: its check names `version`.
ALTER TABLE idea_record DROP COLUMN approved_version;
ALTER TABLE idea_record DROP COLUMN version;
ALTER TABLE idea_record DROP COLUMN title;
ALTER TABLE idea_record DROP COLUMN body;
-- Set only while the idea's title is not the initiative's name.
ALTER TABLE idea_record RENAME COLUMN kept_title TO title;

CREATE UNIQUE INDEX idea_record_by_initiative ON idea_record (initiative_id);

CREATE VIEW idea AS
SELECT r.id AS id,
       r.project_id AS project_id,
       r.number AS number,
       COALESCE(r.title, n.name) AS title,
       n.description AS body,
       r.stage AS stage,
       n.version AS version,
       n.approved_version AS approved_version,
       r.author_id AS author_id,
       r.author_kind AS author_kind,
       r.created AS created,
       max(r.updated, n.updated) AS updated
FROM idea_record r JOIN initiative n ON n.id = r.initiative_id;

CREATE VIEW idea_requirement AS
SELECT q.id AS id,
       r.id AS idea_id,
       q.text AS text,
       q.kind AS kind,
       q.status AS status,
       q.author_id AS author_id,
       q.author_kind AS author_kind,
       q.created AS created,
       q.updated AS updated,
       q.position AS position
FROM initiative_requirement q JOIN idea_record r ON r.initiative_id = q.initiative_id;

-- Only links with an idea at both ends. `conflicts_with` reads from the older
-- idea, whichever way the initiatives store it.
CREATE VIEW idea_link AS
SELECT l.id AS id,
       l.kind AS kind,
       CASE WHEN l.kind = 'conflicts_with' THEN min(f.id, t.id) ELSE f.id END AS from_idea,
       CASE WHEN l.kind = 'conflicts_with' THEN max(f.id, t.id) ELSE t.id END AS to_idea,
       l.created AS created,
       l.created_by AS created_by
FROM initiative_link l
JOIN idea_record f ON f.initiative_id = l.from_initiative
JOIN idea_record t ON t.initiative_id = l.to_initiative;

CREATE VIEW idea_document AS
SELECT l.id AS id,
       r.id AS idea_id,
       l.document_id AS document_id,
       l.created AS created,
       l.created_by AS created_by
FROM document_link l JOIN idea_record r ON r.initiative_id = l.initiative_id;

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

CREATE TRIGGER idea_search_insert AFTER INSERT ON idea_record
BEGIN
    INSERT INTO search_index (rowid, kind, project_id, ref_id, archived, title, body, ident)
    SELECT id * 4 + 3, 'idea', project_id, id, 0, title, body, ''
    FROM idea_search_text WHERE id = NEW.id;
END;

CREATE TRIGGER idea_search_retitle AFTER UPDATE OF title ON idea_record
BEGIN
    INSERT OR REPLACE INTO search_index (rowid, kind, project_id, ref_id, archived, title, body, ident)
    SELECT id * 4 + 3, 'idea', project_id, id, 0, title, body, ''
    FROM idea_search_text WHERE id = NEW.id;
END;

CREATE TRIGGER idea_search_update AFTER UPDATE OF name, description, version ON initiative
BEGIN
    INSERT OR REPLACE INTO search_index (rowid, kind, project_id, ref_id, archived, title, body, ident)
    SELECT s.id * 4 + 3, 'idea', s.project_id, s.id, 0, s.title, s.body, ''
    FROM idea_record r JOIN idea_search_text s ON s.id = r.id
    WHERE r.initiative_id = NEW.id;
END;

CREATE TRIGGER idea_search_delete AFTER DELETE ON idea_record
BEGIN
    DELETE FROM search_index WHERE rowid = OLD.id * 4 + 3;
END;

-- Renaming the initiative renames the idea.
CREATE TRIGGER idea_follows_initiative_name AFTER UPDATE OF name ON initiative
WHEN OLD.name IS NOT NEW.name
BEGIN
    UPDATE idea_record SET title = NULL WHERE initiative_id = NEW.id AND title IS NOT NULL;
END;

INSERT OR REPLACE INTO search_index (rowid, kind, project_id, ref_id, archived, title, body, ident)
SELECT id * 4 + 3, 'idea', project_id, id, 0, title, body, '' FROM idea_search_text;
