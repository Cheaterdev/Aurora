-- A cycle closed when no other could take its unfinished cards: the next cycle
-- created takes them.
ALTER TABLE cycle ADD COLUMN carry_pending INTEGER NOT NULL DEFAULT 0;
