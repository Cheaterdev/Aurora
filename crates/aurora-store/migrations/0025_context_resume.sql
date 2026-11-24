-- Runs that resume a stored context.
--
-- A run records the context it used (`context_id`), whether it started from the
-- context's saved session (`context_resumed`) and a note when something about
-- the context needs saying on the run (a resume that failed and started fresh,
-- instructions held back until a person approves them).
--
-- A context records the instructions version last sent to an agent
-- (`instructions_sent_version`; 0 when none was), the version a person
-- approved (`instructions_approved_version`, with who) and how often a failed
-- resume made the runner start it fresh (`restarts`).

ALTER TABLE run ADD COLUMN context_id INTEGER REFERENCES agent_context (id);
ALTER TABLE run ADD COLUMN context_resumed INTEGER NOT NULL DEFAULT 0
    CHECK (context_resumed IN (0, 1));
ALTER TABLE run ADD COLUMN context_note TEXT;

-- The runs of one context, for "is this context busy".
CREATE INDEX run_context ON run (context_id, status) WHERE context_id IS NOT NULL;

ALTER TABLE agent_context ADD COLUMN instructions_sent_version INTEGER NOT NULL DEFAULT 0
    CHECK (instructions_sent_version >= 0);
ALTER TABLE agent_context ADD COLUMN instructions_approved_version INTEGER NOT NULL DEFAULT 0
    CHECK (instructions_approved_version >= 0);
ALTER TABLE agent_context ADD COLUMN instructions_approved_by INTEGER REFERENCES user (id);
ALTER TABLE agent_context ADD COLUMN restarts INTEGER NOT NULL DEFAULT 0
    CHECK (restarts >= 0);
ALTER TABLE agent_context ADD COLUMN restarted_at INTEGER;
