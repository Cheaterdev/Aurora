-- A paused workflow stays on: its events are still matched, its firings stay
-- `pending` and its queued runs stay `queued` until it is resumed. `paused_at`
-- is set exactly while it is paused; `paused_by` is the user who paused it.
ALTER TABLE workflow ADD COLUMN paused_at INTEGER;
ALTER TABLE workflow ADD COLUMN paused_by INTEGER REFERENCES user (id);
ALTER TABLE workflow ADD COLUMN pause_reason TEXT NOT NULL DEFAULT '';
