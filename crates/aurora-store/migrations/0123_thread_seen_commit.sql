-- The commit of the code a thread's session last saw: a resumed run is told what
-- changed since.
ALTER TABLE card_thread ADD COLUMN seen_commit TEXT;
