-- What an agent asked the owner during a run, as JSON
-- `{"question": "...", "suggestions": [...]}`. It reaches the run's outcome
-- when the run ends.
ALTER TABLE run ADD COLUMN asked TEXT;
