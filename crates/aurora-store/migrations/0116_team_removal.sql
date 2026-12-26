-- A deleted team of people keeps its row, so that the cards it closed still say
-- who had them. It has no members and is offered nowhere.
ALTER TABLE human_team ADD COLUMN removed INTEGER;
