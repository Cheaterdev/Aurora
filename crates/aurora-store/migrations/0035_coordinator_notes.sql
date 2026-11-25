-- Coordinator notes: a project can pin one of its documents as the notes a
-- coordinating agent starts from.
--
--   `project.notes_document_id`  the pinned document, or NULL. Archiving the
--                                document clears it (the store does both in
--                                one transaction).
--   `agent.role`                 `worker` (the default) or `coordinator`. The
--                                role selects the prompt layers of a run; it
--                                grants nothing the registry does not.
ALTER TABLE project ADD COLUMN notes_document_id INTEGER REFERENCES document (id);

ALTER TABLE agent ADD COLUMN role TEXT NOT NULL DEFAULT 'worker'
    CHECK (role IN ('worker', 'coordinator'));
