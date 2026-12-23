-- Named areas become project contexts: `@store` is now the context "store" and
-- stands for that context's paths. A context that already has the name gets
-- the area's paths added after its own.
--
-- Contexts created here have paths and no instructions or agents, so they do
-- not switch a project to issue-driven context selection
-- (see `project_contexts::resolve`).
INSERT INTO project_context (project_id, name, instructions)
SELECT a.project_id, substr(a.name, 2), ''
FROM project_area a
WHERE NOT EXISTS (
    SELECT 1 FROM project_context c
    WHERE c.project_id = a.project_id AND c.name = substr(a.name, 2)
)
ORDER BY a.project_id, a.position;

CREATE TEMP TABLE merged_path (
    context_id INTEGER NOT NULL,
    path       TEXT NOT NULL,
    part       INTEGER NOT NULL,
    place      INTEGER NOT NULL,
    sub        INTEGER NOT NULL,
    PRIMARY KEY (context_id, path)
);

-- A context's paths are now what names stand for, so they cannot hold names:
-- each is replaced by its paths, and an unknown one by `.` (everything, which
-- is what it counted as).
INSERT OR IGNORE INTO temp.merged_path
SELECT c.id,
       COALESCE(x.value, CASE WHEN p.value LIKE '@%' THEN '.' ELSE p.value END),
       0, p.key, COALESCE(x.key, 0)
FROM project_context c
JOIN json_each(c.paths) p
LEFT JOIN project_area a ON a.project_id = c.project_id AND a.name = p.value
LEFT JOIN json_each(a.prefixes) x
ORDER BY c.id, p.key, x.key;

INSERT OR IGNORE INTO temp.merged_path
SELECT c.id, x.value, 1, x.key, 0
FROM project_area a
JOIN project_context c ON c.project_id = a.project_id AND c.name = substr(a.name, 2)
JOIN json_each(a.prefixes) x;

UPDATE project_context
SET paths = (
    SELECT json_group_array(m.path ORDER BY m.part, m.place, m.sub)
    FROM temp.merged_path m
    WHERE m.context_id = project_context.id
)
WHERE id IN (SELECT context_id FROM temp.merged_path);

DROP TABLE temp.merged_path;
DROP TABLE project_area;
