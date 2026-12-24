-- Which automation rule a workflow stands for.
--
-- `rule_id` is the id the rule had, or the next one of the same series for a
-- rule made through the view of workflows as rules, so that the firing log
-- (`automation_firing`) goes on under it. `rule_json` is the rule as last
-- written through that view; it holds what the blocks cannot (the rule's name
-- as typed, a repeated start of one agent) and is true while the workflow is at
-- `from_rule_version`.

CREATE TABLE workflow_rule (
    rule_id     INTEGER PRIMARY KEY AUTOINCREMENT,
    workflow_id INTEGER NOT NULL UNIQUE REFERENCES workflow (id) ON DELETE CASCADE,
    rule_json   TEXT NOT NULL CHECK (json_valid(rule_json))
);
