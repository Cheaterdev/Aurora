-- Human confirmation of a card whose result is a visual or manual judgment.
--
-- A card without a row is not marked. `required`: a person must confirm the
-- card before it is done; `ready`: an agent finished and says in `note` what to
-- look at; `confirmed`: a person accepted it. A person sending a card back puts
-- it to `required` again.

CREATE TABLE issue_confirmation (
    issue_id INTEGER PRIMARY KEY REFERENCES issue (id) ON DELETE CASCADE,
    state    TEXT NOT NULL CHECK (state IN ('required', 'ready', 'confirmed')),
    note     TEXT NOT NULL DEFAULT '',
    changed  INTEGER NOT NULL
);
