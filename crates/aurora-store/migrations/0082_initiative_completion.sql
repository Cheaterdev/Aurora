-- Whether `initiative.completed` has been written for the initiative's current
-- completion. Set when the event is written, cleared (without an event) when
-- the initiative stops being complete, so it is reported once per completion.
-- Initiatives already complete when this runs count as reported: their
-- completion happened before the event existed.
ALTER TABLE initiative ADD COLUMN completion_reported INTEGER NOT NULL DEFAULT 0
    CHECK (completion_reported IN (0, 1));

UPDATE initiative SET completion_reported = 1
WHERE status = 'completed'
   OR (status <> 'canceled'
       AND EXISTS (SELECT 1 FROM issue i JOIN "column" c ON c.id = i.column_id
                   WHERE i.initiative_id = initiative.id AND i.archived = 0
                     AND c.state_type = 'completed')
       AND NOT EXISTS (SELECT 1 FROM issue i JOIN "column" c ON c.id = i.column_id
                       WHERE i.initiative_id = initiative.id AND i.archived = 0
                         AND c.state_type NOT IN ('completed', 'canceled')));
