-- Whether an agent's approval counts towards a revision being approved. Off
-- by default: only a person's approval does. An agent's approval is recorded
-- either way.
ALTER TABLE project ADD COLUMN agent_approvals_count INTEGER NOT NULL DEFAULT 0;
