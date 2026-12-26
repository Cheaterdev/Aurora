-- Teams, additions only. An agent team is the agent row with its user; a human
-- team has a user of its own that nobody signs in as. Both are identified by
-- that user, and an area (project context) names its owning team by it.
--
-- `duty`: an `owner` team holds an area, a `role` team acts on anyone's work.
ALTER TABLE agent ADD COLUMN duty TEXT NOT NULL DEFAULT 'owner'
    CHECK (duty IN ('owner', 'role'));

CREATE TABLE human_team (
    user_id     INTEGER PRIMARY KEY REFERENCES user (id),
    description TEXT NOT NULL DEFAULT '',
    duty        TEXT NOT NULL DEFAULT 'owner' CHECK (duty IN ('owner', 'role')),
    created     INTEGER NOT NULL,
    updated     INTEGER NOT NULL
);

CREATE TABLE human_team_member (
    team_user_id INTEGER NOT NULL REFERENCES human_team (user_id),
    user_id      INTEGER NOT NULL REFERENCES user (id),
    PRIMARY KEY (team_user_id, user_id)
) WITHOUT ROWID;

CREATE INDEX human_team_member_by_user ON human_team_member (user_id);

ALTER TABLE project_context ADD COLUMN team_user_id INTEGER REFERENCES user (id);

CREATE TRIGGER human_team_member_must_be_a_person BEFORE INSERT ON human_team_member
WHEN (SELECT kind FROM user WHERE id = NEW.user_id) IS NOT 'human'
BEGIN
    SELECT RAISE(ABORT, 'only people can be members of a team');
END;

CREATE TRIGGER human_team_user_is_not_an_agent BEFORE INSERT ON agent
WHEN EXISTS (SELECT 1 FROM human_team WHERE user_id = NEW.user_id)
BEGIN
    SELECT RAISE(ABORT, 'the user of a human team cannot be an agent');
END;
