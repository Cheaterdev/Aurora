-- Adds the `graphite` theme, the accent colour and the glass sidebar setting.
-- SQLite cannot widen a CHECK, so the table is rebuilt; nothing refers to it.
CREATE TABLE user_preference_next (
    user_id INTEGER PRIMARY KEY REFERENCES user (id),
    theme   TEXT NOT NULL DEFAULT 'auto'
            CHECK (theme IN ('auto', 'light', 'dark', 'aurora', 'graphite')),
    accent  TEXT NOT NULL DEFAULT 'iris'
            CHECK (accent IN ('iris', 'ember', 'lime', 'sky', 'rose', 'pearl')),
    glass   INTEGER NOT NULL DEFAULT 1 CHECK (glass IN (0, 1))
) STRICT;

INSERT INTO user_preference_next (user_id, theme)
    SELECT user_id, theme FROM user_preference;

DROP TABLE user_preference;

ALTER TABLE user_preference_next RENAME TO user_preference;
