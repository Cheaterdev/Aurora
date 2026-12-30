-- The right to create and propose cards. A team without it only gives its
-- opinion; the planner Aurora makes for the first planning chat has it.
ALTER TABLE agent ADD COLUMN creates_tasks INTEGER NOT NULL DEFAULT 0
    CHECK (creates_tasks IN (0, 1));
ALTER TABLE agent ADD COLUMN builtin_planner INTEGER NOT NULL DEFAULT 0
    CHECK (builtin_planner IN (0, 1));
