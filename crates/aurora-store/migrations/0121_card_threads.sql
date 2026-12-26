-- The saved session of one team on one card (see `threads.rs`). The session
-- itself is an `agent_context` row owned by Aurora; a team's thread on a card
-- is the newest one here. An older row is kept when the thread is replaced.
CREATE TABLE card_thread (
    session_id INTEGER PRIMARY KEY REFERENCES agent_context (id) ON DELETE CASCADE,
    issue_id   INTEGER NOT NULL REFERENCES issue (id) ON DELETE CASCADE,
    agent_id   INTEGER NOT NULL REFERENCES agent (id) ON DELETE CASCADE,
    -- What the session was started with.
    profile    TEXT NOT NULL,
    overrides  TEXT NOT NULL,
    -- A run that was not a review used it.
    worked     INTEGER NOT NULL DEFAULT 0 CHECK (worked IN (0, 1)),
    -- Why it took the place of an earlier thread; NULL for a first one.
    replaced   TEXT
) STRICT;

CREATE INDEX card_thread_card ON card_thread (issue_id, agent_id);
CREATE INDEX card_thread_agent ON card_thread (agent_id);
