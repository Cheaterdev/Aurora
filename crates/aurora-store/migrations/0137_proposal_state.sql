-- A column may hold proposals. The check is widened in place, as for ideas.
PRAGMA writable_schema = ON;
UPDATE sqlite_schema
SET sql = replace(sql, '(''idea'', ', '(''idea'', ''proposal'', ')
WHERE type = 'table' AND name = 'column';
PRAGMA writable_schema = RESET;
