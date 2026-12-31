-- A pause keeps what the switch was, so that resuming does not switch the
-- coordinator on for a project that only had approved plans. Read only while
-- paused.
ALTER TABLE coordinator ADD COLUMN resume_on INTEGER NOT NULL DEFAULT 1;
