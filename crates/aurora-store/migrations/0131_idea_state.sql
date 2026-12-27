-- A column may hold ideas. The check is widened in place: rebuilding a table
-- that issues point at is not possible inside a migration's transaction.
PRAGMA writable_schema = ON;
UPDATE sqlite_schema
SET sql = replace(sql, '(''backlog'', ', '(''idea'', ''backlog'', ')
WHERE type = 'table' AND name = 'column';
PRAGMA writable_schema = RESET;
