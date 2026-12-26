-- `project_context.owns`: one line saying what the context owns, listed for the
-- other contexts too. It is not part of the revision, so editing it keeps the
-- agents' sessions.
ALTER TABLE project_context ADD COLUMN owns TEXT NOT NULL DEFAULT '';

-- A mark of the standing part of the first message the saved session was last
-- told; '' when it was told none.
ALTER TABLE agent_context ADD COLUMN standing_sent TEXT NOT NULL DEFAULT '';
