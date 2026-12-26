-- Which of its team's build folders in a project a run uses, so that runs at
-- once never share one. NULL: not chosen, the first folder.
ALTER TABLE run ADD COLUMN build_slot INTEGER;
