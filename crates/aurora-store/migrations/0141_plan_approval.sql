-- A card whose plan a person approved: tasks an agent adds under it later wait
-- for a new approval.
CREATE TABLE plan_approval (
    issue_id  INTEGER PRIMARY KEY REFERENCES issue(id) ON DELETE CASCADE,
    person_id INTEGER NOT NULL REFERENCES user(id),
    created   INTEGER NOT NULL
);

-- A planning chat whose team asked for approval and has not got it yet.
CREATE TABLE plan_request (
    chat_id INTEGER PRIMARY KEY REFERENCES card_chat(id) ON DELETE CASCADE,
    created INTEGER NOT NULL
);
