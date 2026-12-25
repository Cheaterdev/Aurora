-- Whether the worker program can start a run at a given revision (it says so
-- in its polls). An older one is not given a run that must.
ALTER TABLE workers ADD COLUMN starts_at_revision INTEGER NOT NULL DEFAULT 0;
