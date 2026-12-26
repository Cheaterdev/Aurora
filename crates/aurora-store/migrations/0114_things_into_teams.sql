-- Teams become what cards are given to. `crate::team_upgrade` converts the data
-- in the same transaction as these two columns.
--
-- `personal_of`: the person whose own team this is; a card given to the person
-- goes to it.
ALTER TABLE human_team ADD COLUMN personal_of INTEGER REFERENCES user (id);
CREATE UNIQUE INDEX human_team_personal ON human_team (personal_of)
    WHERE personal_of IS NOT NULL;

-- An agent copied from another one shares its limits: runs at once, queued
-- runs and the wait after a usage limit are counted over both.
ALTER TABLE agent ADD COLUMN shares_limits_of INTEGER REFERENCES agent (id);
