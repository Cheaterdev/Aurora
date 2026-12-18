-- Remote working copies: a worker keeps its own clone of a project's
-- repository, made from a clone address it can reach. The address is a
-- project setting (a worker may override it per project in its settings).
-- It never carries a credential: the worker's git uses the credentials of
-- the account it runs as.
ALTER TABLE project ADD COLUMN repo_url TEXT;
