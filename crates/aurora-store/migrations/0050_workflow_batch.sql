-- A firing for a batching node that passed its checks waits here for its batch.
-- It stays `pending` while `run_id` is empty; the batch's run then fires every
-- firing in it. `added` starts the time window.
CREATE TABLE workflow_batch_item (
    firing_id INTEGER PRIMARY KEY REFERENCES workflow_firing (id) ON DELETE CASCADE,
    workflow_id INTEGER NOT NULL,
    node TEXT NOT NULL,
    added INTEGER NOT NULL,
    run_id INTEGER
);
CREATE INDEX workflow_batch_item_waiting
    ON workflow_batch_item (workflow_id, node, added) WHERE run_id IS NULL;

-- The list of a batch run's items, put into its first message as written.
ALTER TABLE run ADD COLUMN workflow_batch TEXT;
