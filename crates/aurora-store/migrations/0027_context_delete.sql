-- Deleting a context.
--
-- A deleted context leaves no row, but the runs that used it keep their
-- history: the run's `context_id` is cleared and its name is kept here, so a
-- run page can still say "deleted context <name>".

ALTER TABLE run ADD COLUMN context_deleted_name TEXT;
