-- Server settings that can change while the server runs. One row per key; a
-- cleared setting keeps its row with a NULL value so its events keep naming
-- the same entity.
CREATE TABLE setting (
    id      INTEGER PRIMARY KEY,
    key     TEXT NOT NULL UNIQUE,
    value   TEXT,
    updated INTEGER NOT NULL
);
