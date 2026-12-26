-- A new thread forks its team's base (see `threads.rs`).
-- The base's folder the thread runs in; NULL: the context's own folder.
ALTER TABLE card_thread ADD COLUMN folder TEXT;
-- The base's session: forked while the thread has none of its own, and kept
-- as the mark that the thread was forked.
ALTER TABLE card_thread ADD COLUMN base_session TEXT;
ALTER TABLE card_thread ADD COLUMN base_commit TEXT;
ALTER TABLE card_thread ADD COLUMN base_mark TEXT;
-- Why the base in use was not forked.
ALTER TABLE card_thread ADD COLUMN base_note TEXT;
