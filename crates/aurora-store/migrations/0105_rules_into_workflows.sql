-- Automation rules become workflows: the conversion itself is code, run in this
-- migration's transaction (`workflows/switch.rs`).
--
-- The rules' consumer may be behind the workflow engine's. While a row is here
-- the engine first takes the events up to `through_event` for the workflows made
-- of rules, moving the `automations` cursor, one event per transaction.

CREATE TABLE rule_handover (
    id            INTEGER PRIMARY KEY CHECK (id = 1),
    through_event INTEGER NOT NULL
);
