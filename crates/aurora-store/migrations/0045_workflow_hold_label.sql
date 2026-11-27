-- A card carrying this label is held: the workflow ignores it. No foreign key,
-- so the label can still be deleted; the workflow then refuses to act until its
-- definition is corrected.
ALTER TABLE workflow ADD COLUMN hold_label INTEGER;
