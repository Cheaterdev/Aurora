-- The run whose answer a comment is, for what the card page says about it.
ALTER TABLE comment ADD COLUMN answer_run_id INTEGER REFERENCES run (id);
