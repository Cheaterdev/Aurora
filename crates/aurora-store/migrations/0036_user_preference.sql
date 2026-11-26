-- What a person chose for their own view of the pages. A user without a row
-- has every default.
--
--   `theme`  `auto` follows the system's light or dark setting; `aurora` is the
--            dark theme with an animated accent.
CREATE TABLE user_preference (
    user_id INTEGER PRIMARY KEY REFERENCES user (id),
    theme   TEXT NOT NULL DEFAULT 'auto'
            CHECK (theme IN ('auto', 'light', 'dark', 'aurora'))
) STRICT;
