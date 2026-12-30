-- A chat between one person and one team, belonging to a card (see
-- `card_chats.rs`). The messages are kept here, so a chat goes on when the
-- program's own session is gone.
CREATE TABLE card_chat (
    id       INTEGER PRIMARY KEY,
    issue_id INTEGER NOT NULL REFERENCES issue (id) ON DELETE CASCADE,
    agent_id INTEGER NOT NULL REFERENCES agent (id) ON DELETE CASCADE,
    person_id INTEGER NOT NULL REFERENCES user (id),
    created  INTEGER NOT NULL,
    UNIQUE (issue_id, agent_id, person_id)
) STRICT;

CREATE INDEX card_chat_agent ON card_chat (agent_id);

CREATE TABLE chat_message (
    id         INTEGER PRIMARY KEY,
    chat_id    INTEGER NOT NULL REFERENCES card_chat (id) ON DELETE CASCADE,
    from_team  INTEGER NOT NULL CHECK (from_team IN (0, 1)),
    body       TEXT NOT NULL,
    -- The card's comment the team's answer was posted as.
    comment_id INTEGER,
    created    INTEGER NOT NULL
) STRICT;

CREATE INDEX chat_message_chat ON chat_message (chat_id, id);

-- The team's rules for chats, added to the first message.
CREATE TABLE chat_rules (
    agent_id INTEGER PRIMARY KEY REFERENCES agent (id) ON DELETE CASCADE,
    rules    TEXT NOT NULL
) STRICT;

-- A run that answers in a chat is a question's run: its `question_id` then
-- holds the chat message it answers, not a comment.
ALTER TABLE run ADD COLUMN chat_id INTEGER;
CREATE INDEX run_chat ON run (chat_id) WHERE chat_id IS NOT NULL;
