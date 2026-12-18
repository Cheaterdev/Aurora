-- Remote runs: an agent can be placed on a worker instead of the server, and
-- a run of such an agent is claimed by a worker under a lease that the
-- worker renews with every poll.

-- `server`: started by the server's own runner (every agent so far).
-- `worker`: waits queued until a worker that has `tool` claims it.
ALTER TABLE agent ADD COLUMN placement TEXT NOT NULL DEFAULT 'server'
    CHECK (placement IN ('server', 'worker'));
ALTER TABLE agent ADD COLUMN tool TEXT;

-- The worker that holds the run, the lease it holds it under and until when.
-- All three are set by the claim and stay on the row after the run ends, so
-- the history says where a run ran. A run claimed but never started that
-- goes back to the queue has them cleared again.
ALTER TABLE run ADD COLUMN worker_id INTEGER REFERENCES workers (id);
ALTER TABLE run ADD COLUMN lease_id TEXT;
ALTER TABLE run ADD COLUMN lease_until INTEGER;
-- When a person asked to stop a remote run (milliseconds) and who. The run
-- ends when its worker reports it stopped, or when the lease runs out.
ALTER TABLE run ADD COLUMN cancel_requested INTEGER;
ALTER TABLE run ADD COLUMN cancel_requested_by INTEGER REFERENCES user (id);

CREATE INDEX run_worker_active ON run (worker_id)
    WHERE status IN ('starting', 'running');

-- The worker the context's saved session lives on: its runs go to that worker.
ALTER TABLE agent_context ADD COLUMN worker_id INTEGER REFERENCES workers (id);
