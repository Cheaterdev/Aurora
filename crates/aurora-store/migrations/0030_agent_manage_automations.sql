-- `automation_run_origin` marks a run a firing started (the `start_agent`
-- action) with the chain of rules that caused it, so the events the run writes
-- when it ends, long after the firing, still belong to the chain and a rule
-- cannot restart itself through its own runs. Like `automation_origin`.
CREATE TABLE automation_run_origin (
    run_id INTEGER PRIMARY KEY,
    depth  INTEGER NOT NULL CHECK (depth >= 1),
    chain  TEXT NOT NULL CHECK (json_valid(chain))
);

-- `agent.manage_automations` lets the agent's own keys manage the automation
-- rules of the projects the agent is registered for; a person always may.
-- Off unless an owner turns it on.

ALTER TABLE agent ADD COLUMN manage_automations INTEGER NOT NULL DEFAULT 0
    CHECK (manage_automations IN (0, 1));
