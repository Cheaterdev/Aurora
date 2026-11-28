-- The plan version of a workflow last accepted as sound, by whom and when.
ALTER TABLE workflow ADD COLUMN validated_plan TEXT;
ALTER TABLE workflow ADD COLUMN validated_by INTEGER;
ALTER TABLE workflow ADD COLUMN validated_at INTEGER;
