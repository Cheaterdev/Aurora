-- Whether agents start only cards of the project's open cycle. Off by default.
ALTER TABLE project ADD COLUMN require_open_cycle INTEGER NOT NULL DEFAULT 0;
