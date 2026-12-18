-- The output a worker streams for a remote run. The worker numbers the bytes
-- it sends from 0; `output_offset` is how many the server has appended to
-- the run's transcript file, and `output_file_bytes` how long that file was
-- right after (it was synced first). After a crash the file is cut back to
-- that length, so a batch the server wrote but never recorded is appended
-- once more when the worker resends it, never twice. Both stay NULL for a
-- run that never streamed output.
ALTER TABLE run ADD COLUMN output_offset INTEGER;
ALTER TABLE run ADD COLUMN output_file_bytes INTEGER;

-- Why the server itself asked the worker to stop a run (`cancel_requested`
-- with no person behind it): the reported cost passed the agent's
-- `max_cost_micros` (`cost`, in millionths of a dollar) or the streamed
-- output passed the transcript size cap (`transcript`, in bytes).
ALTER TABLE run ADD COLUMN stop_limit TEXT
    CHECK (stop_limit IS NULL OR stop_limit IN ('cost', 'transcript'));
ALTER TABLE run ADD COLUMN stop_max INTEGER;
ALTER TABLE run ADD COLUMN stop_observed INTEGER;
