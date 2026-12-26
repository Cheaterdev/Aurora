# Operating Aurora: checking a database, crash tests, the soak

## `aurora check`: are the data consistent?

```text
aurora check --db <path> [--json]
```

Runs the invariant checks (`aurora_store::invariants`) on a database file and
prints one line per check, with the details of a failure under it. `--json`
prints the same as one JSON document (`database`, `ok`, `schema_version`,
`run_marker_present`, `checks: [{name, ok, details}]`). Without `--db` it uses
`AURORA_DB`, then `aurora.db`.

| exit code | meaning                                                        |
|-----------|----------------------------------------------------------------|
| 0         | every check passed                                             |
| 1         | at least one check failed                                      |
| 2         | the file could not be opened (missing, not a database, locked) |

The command is read-only. It opens the file the way a reader does: it never
migrates, never takes the write lock and never touches the `.running` marker. All
checks run inside one read snapshot, so it also works **beside a running
server** (SQLite WAL readers do not block the writer) and reports a consistent
view; a note says when the marker file exists. It works on an offline file and on
a copy. If another process holds the file locked so that it cannot be read, the
command exits with 2 and says so; check a copy then.

### What each check proves (and what a clean report does not)

| check | proves |
|-------|--------|
| `sqlite.integrity_check` | SQLite's full `PRAGMA integrity_check`: pages, indexes, rows are well formed |
| `sqlite.foreign_key_check` | no row refers to a row that does not exist |
| `schema.version` | migrations 1..n are recorded without holes and n is what this build expects (an older database fails with "start aurora to migrate it" and the checks that need the new tables are reported as not run) |
| `events.ids` | event ids are 1..n without gaps and the AUTOINCREMENT counter is not behind them |
| `events.immutable_triggers` | the three triggers that make the log append-only are installed |
| `events.state_agreement` | replaying the event log reproduces the tables (see below) |
| `projects.issue_numbering` | per project, the next issue number is above every number, and numbers are unique |
| `documents.revision_chain` | revisions are numbered 1..current and the newest one is the document's title and body |
| `references.same_project` | parents, types, columns, initiatives, links and document links never cross projects |
| `comments.threads` | every reply hangs off a top-level comment of the same issue |
| `consumers.cursors` | no consumer cursor is beyond the newest event |
| `request_log.rows` | every remembered request id belongs to an existing user and a `2xx` response, or the `409` of a refused move that was recorded |
| `search.index` | the full-text index holds exactly the issues, comments and documents that should be in it |
| `prompt_templates.valid` | every stored prompt template parses and uses only known variables, and its issue type belongs to its project, so a run can never start from a template that fails validation |
| `runs.no_orphans` | an active run (`starting`/`running`) has a live key of its agent's user, no finish time, and a pid once `running`; a finished run has a finish time and no live key. (Foreign keys and a unique index cover missing rows and two active runs on one issue.) Offline (`aurora check`) an active run is allowed, because nobody can say whether its process lives; the server's own check right after start-up also demands that every active run belongs to the current boot |
| `runs.queue` | a `queued` run has a queue time, no start or finish time, no process, no key, no working copy and no transcript; every run has a `run.created` event; a queued run has no `run.promoted`, `run.started` or `run.finished` in the log. How many runs are going is deliberately **not** checked against any limit: limits can be lowered while runs are going, and those finish on their own. (A second active run for an issue is impossible by the unique index, which counts `queued`.) |
| `runs.reconciled` | a run that start-up interrupted ("server restarted") and whose process start time was recorded has a `reaped` note; only an interrupted run has one; a recorded process start comes with a pid. Rows from before migration 0018 are never flagged |
| `runs.worktrees` | a run's working copy is consistent with its row: a planned, kept or removed worktree has a folder path, a branch and the repository it belongs to; `removed` never goes with changes (`has_changes`, changed files or commits ahead); a run with no working copy (or one not yet settled) reports no changes; a run that is still active is not `kept` or `removed` yet; and a finished run is no longer `created` (a canceled run may be for the moment before its process is reaped). Only the database can fail this check. A folder that is missing for a `kept` copy, or still there for a `removed` one, is reported as a note and never fails, because the disk can legitimately differ (a person removed it by hand) |
| `runs.transcripts` | a run's recorded transcript size and truncation flag make sense (nothing recorded while the run is active; truncated only with a size), and a recorded size equals the size of `<folder of the database>/transcripts/<run id>.log`: the runner records it once, after its last write and sync, so a different size means the file was edited, cut or replaced. A size of 0 means "not recorded" (a crash, or a run that never had a process) and is never compared, because a crashed run's file may hold more than anyone recorded. A missing file is only a note (a copy of the database checked elsewhere, a backup without the data folder, a person who moved it) |

About `events.ids`: `AUTOINCREMENT` guarantees ids only grow and are never
reused, not that they are contiguous. SQLite updates its counter inside the
writing transaction, though, so a rollback gives the ids back and a committed log
has no holes. A hole therefore means an event was lost, unless retention removed
it: every pruning pass writes an `event_pruned` record in the same transaction,
and the check demands that the number of missing ids (ids issued minus events
present) equals the sum of those records. A lost event, including the newest one,
still fails it.

**Event/state agreement** compares, per entity kind, the model rebuilt from the
log with the tables: projects (key, name), columns (names), issue types,
labels, issues (project, number, title, type, column, assignee, parent,
initiative, priority, labels, archived), initiatives (name, status, target
date), initiative requirements (text, kind, status, order) and links between
initiatives, links, comments (issue, parent, author, mentions, edited, deleted),
documents (parent, title, archived, revision, body length), document links (to
issues and initiatives) and
agents (name, user, triggers, limits, allowed projects), the length of each
project's rules text and each agent's prompt template overrides (project,
issue type, text length). An event kind the
replay does not know is a failure on purpose: a new kind must be taught to
`aurora_store::replay`. **Not covered**, because events do not carry it:
descriptions, comment and document body text (only the revision chain is
checked), the text of prompt templates and project rules (only their length),
the order of columns and of issues within a column, timestamps, the
agent's command and instructions, users, API keys, sessions. The backups
folder is not inspected.

### Adding a check

Append an `Invariant` to `INVARIANTS` in `crates/aurora-store/src/invariants.rs`
with a stable name and a test in `tests_invariants.rs` that corrupts a copy of a
database and proves the check notices. `runs.no_orphans` is a real check (see
the table), and the run queue and process containment extend it for the
supervisor and for processes that outlive the server.

## Secure defaults: TLS, cookies, rate limits

Out of the box the server listens on `127.0.0.1` over plain HTTP. Before
exposing it beyond localhost:

**TLS.** `--tls-cert <file> --tls-key <file>` (env `AURORA_TLS_CERT`,
`AURORA_TLS_KEY`) serve HTTPS from a PEM certificate chain and private key;
both or neither. The server reads them once at start-up: **restart it to pick
up a renewed certificate.** A missing or invalid file, or a key that does not
match the certificate, stops start-up with a message that names the file and
never quotes its contents. Plain HTTP sent to the TLS port is not answered.
With TLS the server also sends `Strict-Transport-Security: max-age=31536000`.
Set `--public-url` to the `https://` address too, because agent runs get that
address in their environment (without it they are told `http://` and the
listen address). Bound to a non-loopback address without TLS the server logs
one warning at start-up and otherwise behaves as before. TLS uses rustls with
the `ring` provider (no C toolchain needed on Windows).

**Cookies.** The session cookie is always `HttpOnly; SameSite=Lax; Path=/`.
It also gets `Secure` and the name `__Host-aurora_session` when the server runs
TLS or `--public-url` is `https://`; behind a reverse proxy that terminates
TLS, give the https `--public-url` and nothing else is needed. A request header
such as `X-Forwarded-Proto` is not believed. Sessions made before switching
this on are not recognised under the new cookie name: people sign in again.

**Rate limits** (in memory, per process: a restart resets them; no event is
written; at most one summary line per minute is logged). 0 turns a limit off.

| Setting | Default |
|---|---|
| failed sign-ins per user name in 15 minutes (`--signin-failures-per-user`) | 5 |
| failed sign-ins per client address in 15 minutes (`--signin-failures-per-address`) | 20 |
| API calls per minute per key, a session counts as its user (`--api-rate-per-key`) | 600 |
| API calls per minute per address, for requests without valid credentials (`--api-rate-per-address`) | 120 |

A locked sign-in is refused with `429` and `Retry-After` before the password is
checked, so the answer does not depend on whether the account exists; a
successful sign-in clears the user name's count but not the address's. Each
table is capped (10,000 entries, oldest dropped first). The client address is
the socket peer; with `--trust-proxy` (env `AURORA_TRUST_PROXY=1`) it is the
last entry of `X-Forwarded-For`, the one your proxy appended. Only turn that on
when every request really comes through your proxy, or a client can pick its
own address.

**Secrets.** Passwords, session tokens and API keys are never logged and never
written to an event or to a replayed response (a key is shown once, in the
response that creates or rotates it). `crates/aurora/tests/secure_defaults.rs`
checks the log and the event log after sign-ins, key creation and rotation,
failed sign-ins and a rate limit.

## `aurora reset-password`: regaining access

```text
aurora reset-password <user> [--db <path>] [--password-stdin]
```

For an owner who forgot their password or a server with no usable owner. Run it
on the server machine **with the server stopped**. It asks for the new password
twice without showing it; with `--password-stdin` it reads one line from standard
input instead (for scripts). The password follows the usual rules (10 to 1024
bytes). The user name is matched without regard to case.

It sets the new password, ends every session of that user and records a
`user.password_reset` event (name and number of sessions, never the password), in
one transaction. API keys are not touched.

It refuses, and changes nothing, when:

* the `.running` marker exists: a server holds the file, or one stopped without
  closing it. After a crash, start the server once and stop it normally, which
  runs the full integrity check and clears the marker;
* the database fails its integrity check (the full check, as after a crash);
* the file does not exist (it never creates a database), the name matches no user,
  or the user is an agent (agents have no password; they use keys).

Exit code 0 on success, 1 on any refusal.

## `aurora backup`, `aurora restore` and `aurora recover`

```text
aurora backup  [--db <path>] [--to <folder>] [--keep <n>]
aurora restore <backup folder> [--db <path>] [--force]
aurora recover [--db <path>] [--from <backup folder>] [--force]
```

A backup is a folder `aurora-backup-<UTC stamp>` with `aurora.db` (an online
copy made with SQLite's backup API, so it is consistent and the server may keep
running and writing), `files/transcripts/` (run transcripts) and
`manifest.json` (schema version, row count of every table, SHA-256 of every
file). It is built under a `.tmp` name, flushed and renamed, so a folder with
the final name is complete. Working copies (`worktrees/`) are not included; they
are git checkouts and their branches live in the repository. A transcript that
is still being written is copied as it is at that moment. Artifact files are not
included either; [artifacts.md](artifacts.md) says how to copy them.

`--to` defaults to the backup folder (`<db>.backups`, or `--backup-dir`). With
`--keep n`, older backups beyond n in that folder are deleted afterwards; only
folders named `aurora-backup-*` that hold a manifest are ever touched, and the
newest verified backup is never deleted, however old (see below).

**Verified.** Every backup (manual, scheduled) is checked from the disk before
it gets its final name: every hash in the manifest is read again, the database
copy is opened and integrity-checked, and its schema version and row counts are
compared with the manifest. The outcome is `verified.json` in the backup folder
(`verified`, `at`, `error`), written atomically. A backup that fails its own
check keeps its final name with `verified: false`, the command exits with an
error and a scheduled backup is reported as failed (below); it is never chosen
by `recover`. The copy taken before a migration is the database only: it is
opened, integrity-checked and compared to the version it came from before it is
renamed, and `<name>.db.verified.json` records its SHA-256 read back from the
disk. The newest ten of those are kept (older ones with a sidecar are deleted,
files without one are never touched).

**Scheduled:** start the server with `--backup-every-hours <n>`
(`AURORA_BACKUP_EVERY_HOURS`, 1 to 8760) and `--backup-keep <n>`
(`AURORA_BACKUP_KEEP`, default 14). A backup is taken at start-up when none
exists or the newest is older than the interval, then every interval. A failure
is logged at error level (`scheduled backup failed`), recorded as a
`backup.failed` event (the reason, with the backup and data folders replaced by
`<backups>` and `<data>`) and the next attempt is on schedule. **A scheduled
backup that fails is silent anywhere else: watch for that log line or event.**
For off-machine safety copy the backup folder elsewhere.

**Restore drill.** While the server runs it restores the newest backup into a
scratch folder inside the backup folder (never the data folder), compares the
schema version, every table's row count and every file's hash with the manifest,
and removes the scratch folder: once about a minute after start-up (sooner if
the interval is shorter), then every `--drill-every-hours <n>`
(`AURORA_DRILL_EVERY_HOURS`, 1 to 8760, `0` turns it off, default 24). A pass is
logged and recorded as `backup.drill_passed` (backup name, table, row and file
counts); a failure is logged at error level (`RESTORE DRILL FAILED`) and recorded
as `backup.drill_failed`. With no backup yet it does nothing. Scratch folders
(`aurora-drill-*`) left by a crash are swept by the next drill.

**Restore** works on a clean machine: install the same or a newer build, run
`aurora restore <folder> --db <new path>`, start the server on that path. It
first verifies the manifest, every file hash, the database integrity, the schema
version and the row counts, and refuses on any difference. It refuses if the
database file (or its `-wal`, `-shm`, `.running`) or the `transcripts` folder
already exists: it never overwrites a data folder. Files are staged first, then
renamed into place, and the database goes last, so a database file only exists
when the restore is complete; a failure (or a kill) removes what the restore
put in place and a second try works. A backup of an older schema is migrated
(with the usual backup first) when the server starts on it; a backup newer than
the build is refused by the server at start.

With `--force`, files in the way (the database and its `-wal`, `-shm`,
`.running`, and `transcripts/`) are first moved, not deleted, into
`replaced-<UTC time>` beside the database, and the command says where; if the
restore then fails they are moved back. The backup is verified before anything
moves. **Stop the server first**: the command cannot tell whether a server is
running, and moving the files from under one is not safe (not tested on any
platform).

**Recover.** After losing or damaging the data folder:

```text
aurora recover --db <path> [--from <backup folder>]
```

It restores the newest verified backup under `--from` (default: the backup
folder of `--db`; `--from` may also name one backup folder). A backup is chosen
only if it passes verification again at that moment, so a backup that rotted
after it was written is skipped in favour of the next older one; backups marked
failed are never chosen, and when none carries a marker the newest one that
verifies is used. It then prints which backup it used, the time of the restored
state (UTC) and how long before now that is, which is the most that can be
missing. Like `restore`, it refuses to touch an existing database and takes
`--force` to move it aside. Transcripts written after the backup are lost with
the rest; the working copies of runs are not part of a backup (see
"Working copies").

## Retention and compaction

By default nothing is ever deleted. Four limits can be set, each on its own
(flag, or environment variable):

| setting | flag | range |
|---------|------|-------|
| `AURORA_RETAIN_EVENTS_DAYS` | `--retain-events-days <n>` | 1 to 3650 |
| `AURORA_RETAIN_TRANSCRIPTS_DAYS` | `--retain-transcripts-days <n>` | 1 to 3650 |
| `AURORA_RETAIN_TRANSCRIPTS_MB` | `--retain-transcripts-mb <n>` | 1 to 16777216 |
| `AURORA_RETAIN_WEBHOOK_LOG_DAYS` | `--retain-webhook-log-days <n>` | 1 to 3650 |

A pass runs 30 seconds after start-up and then every hour (`--retention-every-secs`
exists for tests). It is logged (`retention pass`) when it removed something.

* **Events.** Only operational events are ever removed, and only when older than
  the limit: `backup.failed`, `backup.drill_passed`, `backup.drill_failed` (one
  or more a day) and the `run.started` event of a run that has finished (the run
  row keeps its start time and `run.finished` says how it ended). **Everything
  that is audit or that the replay needs is kept forever**: issue, comment,
  document, link, project, agent, user and key events, `run.created`,
  `run.promoted` and `run.finished`. An event a consumer has not acknowledged is
  never removed (a consumer that stopped for good, or was registered at the
  beginning and never polled, holds pruning back: delete it with
  `DELETE /api/v1/consumers/<name>` if it is dead; an extension's cursor,
  `extension.<name>`, is released by deleting the extension, also when it is
  only switched off), and the newest event always
  stays. The delete trigger of the log is lifted only inside the pruning
  transaction, by a row in `retention_gate` that cannot outlive it; each pass is
  recorded in `event_pruned`, so `aurora check` still notices a lost event
  (`events.ids`). Adding a kind to `PRUNABLE_KINDS` in
  `crates/aurora-store/src/retention.rs` requires that the replay does not
  depend on it.
* **Transcripts.** Of finished runs only (an active or queued run keeps its
  file). By age: a transcript of a run that ended longer ago than the limit.
  By size: the oldest finished transcripts go until the rest fit in the given
  megabytes (size on disk; both limits may be set, either one removes). The run
  row, its last 64 KiB of output and its recorded transcript size stay; reading
  the transcript of such a run answers "no transcript". The database is told
  first (`run.transcript_removed`), then the file is deleted; a crash between the
  two leaves a file that the first pass after the next start deletes. The
  `runs.transcripts` check only notes a missing file.
* **Request ids** have their own retention (`AURORA_REQUEST_RETENTION_DAYS`).
* **Webhook delivery log.** `--retain-webhook-log-days` removes deliveries that
  settled (`delivered` or `failed`) longer ago than the limit, with all their
  tries. A delivery that is still waiting is never removed, and a webhook keeps
  its settings and its failure count. Off by default (nothing is trimmed). The
  events that created the deliveries are audit events and stay (see
  `docs/webhooks.md`).
* **Backups** are limited by `--backup-keep`.

Deleted rows leave free pages that SQLite reuses but never returns to the
operating system. To shrink the file:

```text
aurora compact [--db <path>]
```

Run it **with the server stopped**: it claims the `.running` marker (so it
refuses while a server holds the file, as `reset-password` does), opens the
database with the usual integrity check, checkpoints the WAL, runs `VACUUM` and
reports the size before and after. It needs free disk space about the size of the
database (SQLite writes the new file beside the old one and swaps it in one
transaction, so a crash leaves the old or the new file). Take a backup first if
the disk is nearly full. Compaction does not run on its own.

## Webhooks

Webhooks (`docs/webhooks.md`) are sent by a task inside the server. What the
owner sets, by flag or environment variable:

| setting | flag | meaning |
|---------|------|---------|
| `AURORA_ALLOW_INSECURE_WEBHOOKS=1` | `--allow-insecure-webhooks` | allow plain `http` URLs and targets on private networks for every webhook |
| `AURORA_WEBHOOK_ALLOW_HOSTS` | `--webhook-allow-host <host>` (repeat) | allow these hosts to resolve to private addresses (a receiver on your own network); the list is comma separated in the variable |
| `AURORA_WEBHOOK_TIMEOUT_SECS` | `--webhook-timeout-secs <n>` | how long one try may take, 1 to 120, default 10 |
| `AURORA_WEBHOOK_MAX_IN_FLIGHT` | `--webhook-max-in-flight <n>` | requests at once, 1 to 64, default 4 |
| `AURORA_WEBHOOK_MAX_ATTEMPTS` | `--webhook-max-attempts <n>` | tries per delivery, 1 to 20, default 7 |
| `AURORA_WEBHOOK_MAX_AGE_HOURS` | `--webhook-max-age-hours <n>` | give up on a delivery this long after it began, 1 to 720, default 24 |
| `AURORA_WEBHOOK_DISABLE_AFTER` | `--webhook-disable-after <n>` | failed tries in a row that switch a webhook off, 1 to 10000, default 50 |
| `AURORA_WEBHOOK_RETRY_DELAYS_MS` | `--webhook-retry-delays-ms <list>` | the waits between tries, in milliseconds (for tests); the default is 10 s, 30 s, 2 min, 10 min, 1 h, 6 h |

* **The secret.** A webhook's signing secret cannot be hashed (it signs every
  request), so it is stored as it is in the table `webhook_secret`, apart from
  the webhook rows. It is never in an event, a log line, a request id record or
  an API read; a backup contains it like every credential the server needs to
  run, so protect backups as you protect the data file.
* **Addresses.** Before connecting, the host is resolved once. If any address it
  resolves to is loopback, private, link-local (this includes the cloud
  metadata address `169.254.169.254`), unique-local, shared (CGNAT), multicast
  or reserved, the try is refused (`refused` in the log) and nothing is sent;
  the connection then goes to the address that was checked, so a name that
  answers differently a second time cannot redirect it. `--webhook-allow-host`
  and `--allow-insecure-webhooks` lift the check for the hosts named or for all.
* **Restarts and crashes.** A webhook's cursor and its waiting deliveries are in
  the database. After a restart the sender continues; a try that was in flight
  when the server died is made again once its lease (the timeout plus 30
  seconds) has run out, so a receiver can see one delivery twice.
* **A webhook that is switched off** keeps its cursor, which skips ahead as
  events arrive, so it does not hold back event pruning. A webhook's cursor,
  `webhook.<id>`, is not managed through the consumer endpoints.

## Failpoints (development and tests only)

Failpoints kill the process (`std::process::abort`, as power loss would) at a
named place in the write path. They are listed in one place,
`crates/aurora-store/src/failpoints.rs`.

| name | where it fires | what a restart must show |
|------|----------------|--------------------------|
| `before_commit` | writer thread, change and event written, `COMMIT` not issued | nothing of the change; a retry with the same request id applies it once |
| `after_commit` | writer thread, right after `COMMIT` | the whole change and its event; the request id is recorded |
| `after_commit_before_response` | HTTP layer, committed, response not written | as above; a retry is replayed, not applied twice |
| `before_event_delivery` | live stream or consumer poll: events read, none sent | events still in the log; a consumer that did not acknowledge gets them again (at least once) |
| `mid_migration` | inside a migration's transaction, SQL run, version not recorded | old schema intact; the next start backs up and migrates once |
| `extension_mid_register` | registering an extension: user, key, record, cursor and event written, `COMMIT` not issued | no extension, user, key, cursor or event; registering again applies once |
| `webhook_mid_step` | webhook consumer: delivery rows written for a batch of events, cursor not moved, `COMMIT` not issued | no delivery rows and the cursor where it was; after the restart each matching event has exactly one delivery |
| `workflow_mid_write` | saving an agent workflow: row, nodes and links written, event not yet, `COMMIT` not issued | the definition as it was before (none, for a new one); a retry with the same request id applies once |
| `idea_planner_mid_attention` | workflow engine, a planner run's end read: the idea's attention row and its event written, cursor not moved, `COMMIT` not issued | no attention row and no event; after the restart the run's end is read again and recorded once |
| `gate_recheck_mid_step` | gate re-check, a batch of events read: the new gate decisions written, cursor moved, `COMMIT` not issued | no new decision and the cursor where it was; after the restart each decision is written once |
| `worker_mid_change` | pairing, revoking or changing the settings of a worker: the change and its event written, `COMMIT` not issued | nothing of it: no worker, user or key and the code still unused, or the worker and its settings as they were; a retry applies once |
| `change_mid_write` | a run's end: the task's change and its new revision written, their events not yet, `COMMIT` not issued | nothing of the run's end: no change, revision or event; on restart the run is `interrupted`, then its kept copy is read and the change, revision and events of the commits found there are recorded together (see "Working copies") |
| `integration_after_provider` | integrating a change: the attempt committed as `pending`, the provider answered (the base branch may have moved), the answer not recorded | the attempt `pending`, the change as it was, the base branch at its old or new revision; the same request id records the outcome once, with no second merge |
| `integration_mid_finish` | integrating a change: the outcome (and the change's state) written, its event not yet, `COMMIT` not issued | the same as `integration_after_provider` |
| `mid_ack` | consumer ack transaction, cursor updated, not committed | the cursor where it was; the events are delivered again |
| `backup_mid_copy` | `aurora backup` (or the scheduled one), database and files copied into the `.tmp` folder, manifest not written | no accepted backup: `restore` and `recover` refuse the `.tmp` folder, and the next backup sweeps it |
| `restore_staged` | `aurora restore` / `recover`, files copied into the staging folder, nothing placed | no database file and no data folder; a second restore works |
| `run_after_create` | runner, run row committed as `starting`, process not spawned | the run is `interrupted` ("server restarted"), its key revoked, no second run for the event |
| `run_after_spawn` | runner, process spawned, run not yet marked `running` | same; on Windows the job died with the server, so no process is left (note `pid unknown`) |
| `run_before_finish` | runner, process exited, the finish not yet committed | same |
| `run_after_worktree` | runner, the run's git worktree and branch made, process not spawned | the run is `interrupted`, its working copy is `kept` (never claimed removed, never deleted), the folder and the branch are still there, no second run; the leftover is for a person to remove (see "Working copies") |
| `copy_after_set_aside` | removing a kept working copy: checked and renamed to `<run id>.removing`, nothing deleted or recorded | the run still says `kept`; the next start deletes what was set aside and records the removal once |
| `run_after_transcript_write` | runner, a batch of output appended to the run's transcript, the process still running | the run is `interrupted` ("server restarted"), no second run, `aurora check` passes; the transcript file exists and is readable up to its last complete line (a half-written last line is ignored, never an error); its size is not recorded (`transcript_bytes` 0) and no end marker was written |
| `run_after_queue` | runner, a run committed as `queued` (a limit was reached), nothing else done | after the restart the run is still `queued` (no key, no process, no worktree), it is promoted and runs exactly once, the redelivered trigger makes no second run, `aurora check` passes |
| `run_after_promote` | scheduler, a queued run committed as `starting` (key minted, working copy planned, message written), process not spawned | the run is `interrupted` ("server restarted") like any run that was active, its key is revoked, nothing starts twice, `aurora check` passes |
| `reconcile_after_kill` | start-up, a leftover process was killed, the database not yet updated | the next start finds the process gone (`process already gone`); the run ends `interrupted` once, with one comment and one card move; `aurora check` passes |

Arm one with `AURORA_TEST_FAILPOINT=<name>` (first hit) or `<name>:<n>` (the n-th
hit of that point in this process). `before_commit` and `after_commit` cover
every write of the server except the start-up/hourly purge of old request ids.

They exist only in builds made for tests: `aurora-store` compiles them when built
for its own tests or with the `failpoints` cargo feature, which `aurora` enables
for its dev-dependency, so `cargo test` builds a failpoint-capable binary and
`cargo build` / `cargo build --release` do not. To check a release binary, search
it for the variable name; there must be no match:

```powershell
cargo build --release
Select-String -Path target\release\aurora.exe -Pattern AURORA_TEST_FAILPOINT -Quiet   # False
```

## The runner (runs)

The server starts one run when an issue is assigned to a registered agent's user
or a comment mentions it (and the agent is enabled, allowed on the project and
has that trigger switched on), or when a person starts one (`POST
/api/v1/agents/{id}/runs`, or "Run on a card now" in the agent team's window). The
rules are in `docs/api.md` (Runs); this is what runs where.

- **Dispatcher.** An event consumer named `runner`, registered at the newest
  event the first time (history is never replayed into runs), polled twice a
  second and acknowledged after each batch. Delivery is at least once:
  `UNIQUE(trigger_event_id, agent_id)` makes a repeat harmless, and the partial
  unique index `run_one_active_per_issue` allows one `starting`/`running` run per
  issue. A trigger for an issue that already has an active run (`queued`,
  `starting` or `running`) is dropped (logged at info): a queued run is the
  pending intent for its issue.
- **A run's life.** Optionally `queued` (see "Limits and the queue"), then
  `starting` (row, message, key and `run.created` event in one transaction) then
  `running` (`run.started`, with the pid) then one of
  `succeeded`, `failed` (exit code other than 0, timeout, command not found, bad
  working folder), `canceled` (a person) or `interrupted` (the server stopped or
  was killed). The end, the revocation of the run's key and `run.finished` are one
  transaction. A start-up pass marks every run left active by a previous boot
  `interrupted` ("server restarted") and revokes its key; a clean shutdown stops
  the children, waits up to 7 seconds and marks what is left `interrupted`
  ("server stopped"). **`interrupted` is the outcome of a crash**: it says "the
  server went away while this run was active", which is not the same as `failed`
  (the process ran and went wrong), and is what "runs left active by a crash are
  marked failed on start" means here. A timeout is a `failed` run with the error
  `timed out after N s`; the process tree is killed and the transcript ends with
  `run timed out`.
- **The process.** The agent's command, as registered, is launched as a plain
  child process: no shell, so quoting in `args` is not interpreted. The first
  message goes to standard input, or into every `{prompt}` argument. `{issue}`,
  `{run_id}` and `{mcp_config}` are substituted too. The environment adds
  `AURORA_URL`, `AURORA_MCP_URL`, `AURORA_API_KEY` (a write key created for this
  run), `AURORA_RUN_ID`, `AURORA_ISSUE`, `AURORA_PROJECT` and `AURORA_TRIGGER`.
  The working folder is, in this order: the run's own git worktree (see "Working
  copies" below), the agent's `work_dir` (it must exist; no isolation) or, when
  neither applies, a fresh `runs/<id>/work/` next to the database. The
  environment also carries `AURORA_WORKDIR` (that folder) and, for a worktree,
  `AURORA_BRANCH`. `runs/<id>/` also holds
  `mcp.json` for a command named `claude` (or when `{mcp_config}` is used); it
  is written to a temporary name, flushed and renamed, and holds the key, so it
  is as private as the data folder. Standard output and error are read as they
  arrive into the transcript (see "Transcripts"); the last 64 KiB are also stored
  on the run row.
- **Windows.** The command is looked up on `PATH` with `PATHEXT` and may be an
  `.exe`, `.cmd` or `.bat`. A `.cmd`/`.bat` shim is run through the command
  interpreter with the arguments quoted for it, and an argument holding `{prompt}`
  is refused for a shim (a prompt cannot be quoted safely for `cmd.exe`: use
  standard input). No console window is opened. Stopping a run (cancel, timeout,
  shutdown) ends the whole process tree with `taskkill /T /F`; on other systems
  the child leads its own process group and the group gets the signal.
  Nothing besides the aurora binary and the agent's command is needed, except
  `git` when a project has a repository (see "Working copies").
- **Containment.**
  *Windows:* each run's agent starts suspended, is put in a job object of its own
  (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, no breakaway flag) and only then
  resumed, so it cannot start a grandchild before it is contained. When the
  server process ends in any way (crash, `taskkill /F`), the OS closes the job
  and kills the agent and all its descendants. Cancel, timeout and shutdown
  call `TerminateJobObject` (instant, whole tree); when the agent exits by
  itself, whatever it left running in the job is killed too. A child that asks
  for `CREATE_BREAKAWAY_FROM_JOB` is refused by the OS. Jobs nest on Windows 8
  and later, so a server started inside another job (terminal, IDE, service
  host) still works. If a job cannot be made or the process cannot be assigned,
  a warning is logged and that run falls back to `taskkill /T /F` (it then does
  **not** die with the server). The code is the only `unsafe` in the server:
  `crates/aurora-exec/src/platform/windows.rs`, using `windows-sys`.
  *Elsewhere (best effort, written but **not run** on the machine that made
  it):* the agent leads its own process group; cancel/timeout/shutdown send
  `SIGTERM`, wait 300 ms and send `SIGKILL` to the group with the `kill`
  program. It does **not** die with the server (no `PR_SET_PDEATHSIG`, no
  cgroup), and a descendant that calls `setsid` or double-forks leaves the
  group. Start-up reconciliation (below) is the safety net there, and only on
  Linux (identity comes from `/proc`; without `/proc` a leftover is left alone).
- **At start-up, in order.** For every run left `starting`/`running` by an
  earlier boot: (1) its recorded pid is looked at; it is killed with its tree
  **only if** a process with that pid exists and its creation time equals
  `run.pid_started_at` (never by name; Windows: `taskkill /T /F` on the
  verified pid, because a job cannot be recovered after a restart); a pid whose
  creation time differs is left alone. (2) One transaction marks the run
  `interrupted` ("server restarted"), revokes its key, stores the `reaped` note
  (`killed leftover process <pid>`, `process already gone`, `pid reused, left
  alone`, `pid unknown`), adds an `[Aurora]` comment on the issue (as the run's
  agent: no paths, no secrets, the branch of a kept working copy) and, if the
  issue's card is in a `started` column, moves it to the end of the first
  `unstarted` column (a card a person moved is left alone; without such a column
  the comment says so). Only start-up does this; cancel, timeout, failure and a
  clean shutdown add no comment and move no card. A second start-up finds
  nothing active and changes nothing. (3) The data folder is scanned (see
  "Housekeeping"). (4) The dispatcher and scheduler start, which may promote
  runs that were *queued* before (a person or rule queued them). **Nothing is
  restarted:** an interrupted run is never run again. The crash test is
  `reconcile_after_kill` (a process killed, the database not yet updated).
- **Honest limits.** A leftover whose agent already died but whose
  grandchildren live on cannot be found after a restart (Windows jobs make this
  case rare; elsewhere it exists). The check-then-kill of a pid is not atomic.
  If the server itself runs in a job that forbids nested jobs, every run uses the
  taskkill fallback.

## Agent contexts in runs

A team's thread on a card ([agents.md](agents.md)) is such a context, made by
Aurora: it starts in `<data folder>/contexts/<id>` too, and Claude Code is given
the run's working copy with `--add-dir` (with
`CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD=1`, so it reads the repository's
`CLAUDE.md`). A thread forked from the team's base starts in the base's folder,
`<data folder>/base-folders/<name>`, instead; keep those folders, the sessions
cannot be continued without them. A team's threads in one project share one build
folder. Nothing removes old threads yet. A worker's runs save their session too,
so a later run of the same context or thread on that worker resumes it.

A run that uses an agent context (`docs/api.md`, "Contexts in runs") continues
the context's saved session, saves the session the agent reports as soon as it
reports it and again when the run ends, and runs one at a time per context (a
second run waits as `queued`, `waiting_on: "context"`). Everything that is
specific to the agent program is in `crates/aurora/src/runner/provider.rs`;
the core stores the reference as opaque text.

- **Where the agent starts.** In `<data folder>/contexts/<context id>`, a folder
  the runner creates, named by the context's id and never used for another
  context. Reason: the Claude program stores its sessions per working folder
  (`~/.claude/projects/<folder name>/<session id>.jsonl`, found by reading file
  names on a machine that has it; no model was called), so a resume from a
  different folder, like the new working copy every run gets, may not find the
  session. This was **not** proven by a real resume from another folder; the
  safe choice is the default, and the working copy is still named in the first
  message as the place to work. `AURORA_CONTEXT_FOLDERS=0` (or `false`) starts
  the agent in the working copy instead; set it only after the manual check
  below shows resume works from another folder.
- **Build folders use disk.** Each context and project keeps
  `<data folder>/builds/<context id>/<project key>` between runs, named to the
  agent through `AURORA_BUILD_FOLDER_VARS` (default `CARGO_TARGET_DIR`; an
  empty value turns it off). A compiled project can take gigabytes and the
  folder only grows. Reset or delete the context to remove it, or delete the
  `builds` folder while no run is going; the next run builds again. They only
  hold a cache. See [agents.md](agents.md).
- **What the runner needs from the agent program.** `--output-format
  stream-json` in the agent's arguments (with `-p` and `--verbose`, as the
  program requires), so every message carries `session_id`. Without it nothing
  is saved and the context never resumes. A program without a provider
  (anything not called `claude`) runs without resuming.
- **A crash.** The saved reference is written when the agent reports it, so a
  crash during a run keeps it; start-up marks the run `interrupted` and nothing
  restarts it. Read the saved session of a context with `GET
  /api/v1/contexts/{id}` (people only); it is never in an event, a log line or
  an agent's view.
- **Manual check with a real model** (the owner runs this; it costs a few
  tokens). In an empty folder `A`, then an empty folder `B`:

  ```
  cd A
  claude -p "Remember the word PINEAPPLE. Say OK." --output-format stream-json --verbose
  ```

  Copy the `session_id` from the first line. Then:

  ```
  cd B
  claude -p "What word did I ask you to remember?" --resume <session_id> --output-format stream-json --verbose
  ```

  If the answer names the word, resume works from another folder and
  `AURORA_CONTEXT_FOLDERS=0` is safe. If the program says `No conversation
  found with session ID`, keep the default (this is also what the runner treats
  as a failed resume: it starts the context fresh once and says so).

## Housekeeping

`GET /api/v1/admin/housekeeping` (owner only) and the "Housekeeping" panel of
the Teams tab list: entries of `<data folder>/worktrees/` that no run accounts
for (unknown), runs whose `created`/`kept` working copy folder is missing, the
kept copies, and the `reaped` note of every reconciled run. The server also logs
one line per unknown or missing copy at start-up.

A kept copy of this server is listed with its size, its uncommitted files and
how many commits the base branch does not have. **Remove** (or
`POST /api/v1/admin/housekeeping/copies/{run}/remove`) is offered when nothing
would be lost: no uncommitted or untracked file (ignored files, such as build
output, do not count). Commits the base branch does not have stay on the run's
branch; otherwise the branch goes too. A locked copy, one with a submodule or
with files git is told not to look at, one whose checked-out commit is on no
branch, and the copies of a card with a run going stay.

Unknown entries are **never** deleted by Aurora; see "Working copies" for the
manual commands. An unknown folder may be a copy of a run from a database that
was restored from a backup: look inside first.

## The attention inbox (derived, nothing to clear)

The inbox (`/inbox`, `GET /api/v1/inbox`, the MCP tool `get_inbox`) is
computed on every read from the state that already records each decision:
cards ready for confirmation, a card's newest run ending `needs_person` or
succeeding with files left uncommitted, or ending `failed`, `interrupted` or
`stopped_by_budget`,
workflow links waiting for confirmation, open "Waiting for a person" markers,
cards carrying an enabled workflow's hold label, and ideas at `needs_answers`
or `breakdown_proposed`. No item is stored, so there is no queue to repair or
purge: an item leaves when its cause is resolved by any route (the inbox, the
card or idea page, the API, archiving or finishing the card). The only inbox
tables are `inbox_triage` (assignee and put-aside day per card or idea) and
`inbox_history` (what was done from the inbox); a stale triage row has no
effect once its item is resolved. A wrong or missing item therefore means wrong
source state: look at the card, run, workflow or idea it names. The rules per
kind and the measured cost are in `docs/inbox.md`.

## Limits and the queue

How many runs go at once is bounded, and what does not fit waits in a visible
queue. The rules and the JSON are in `docs/api.md` (Runs, `GET /queue`);
this is how to set and read it.

| setting | flag | default | range |
|---------|------|---------|-------|
| `AURORA_MAX_RUNS` | `--max-runs <n>` | 4 | 1 to 64: runs `starting` or `running`, all agents together |
| `AURORA_MAX_QUEUED_PER_AGENT` | `--max-queued-per-agent <n>` | 20 | 0 to 1000: queued runs one agent may have; a trigger beyond it is dropped and counted |
| `AURORA_MAX_QUEUE_WAIT_SECS` | `--max-queue-wait-secs <n>` | 0 (never) | 0 to 604800: a queued run that waited this long is canceled with "queue wait exceeded" |

Automation rules (`docs/automations.md`) have two limits against loops:

| setting | flag | default | range |
|---------|------|---------|-------|
| `AURORA_AUTOMATION_MAX_DEPTH` | `--automation-max-depth <n>` | 5 | 1 to 20: how many firings deep a chain of rules may go |
| `AURORA_AUTOMATION_PER_MINUTE` | `--automation-per-minute <n>` | 30 | 1 to 1000: how often one rule may fire in a minute |

The per-agent limit is the agent's `max_concurrent` (1 to 16, default 1) and the
timeout is the agent's `timeout_seconds` (60 to 86400, default 3600, always set,
so there is no separate global default: a change of the stored default is a
change of what new agents get). The timeout starts when the process does; a
queued run never times out while it waits.

- **Where the decision is made.** In the single writer, in the transaction that
  creates the run: it counts the runs that are `starting`/`running`, so two
  triggers cannot both take the last slot. A new run goes to the queue also when
  an older queued run could start (first come, first served). A queued run has no
  process, key, working copy or transcript; it keeps the trigger (reason, event,
  person, comment, manual message and base branch).
- **The scheduler.** One task, woken when a run ends, a run is queued or
  canceled, an agent is changed, and by a 5-second tick. It first cancels queued
  runs that may no longer start (agent or its user disabled, project access
  removed, issue archived, queue wait exceeded), then promotes the oldest queued
  runs while the overall limit has room; a run whose agent is at its limit is
  skipped, not waited for. Promotion is one transaction: `queued -> starting`,
  the key, the working copy plan, the first message and `run.promoted`. A panic in
  the scheduler is logged and the loop starts again after a second.
- **Restarts.** Queued runs survive a restart and are promoted by the first
  scheduler pass; active runs are marked `interrupted` first, so their slots are
  free. `run_after_queue` and `run_after_promote` (see Failpoints) are the crash
  tests of both sides.
- **Lowering a limit** never stops a run that is going: the queue just waits until
  the count is under the new limit.
- **A cancel** frees the slot when it commits; the canceled process tree may take
  a few seconds to go, so for that moment more processes than the limit can exist.
- **Seeing it.** `GET /api/v1/queue`; the issue page's Runs section (a "Queued
  (position n)" chip and a Cancel button); the run page ("waiting for a free
  slot"); and "Queue and start" in the agent team's window (running against the limits and
  the agent's queued runs; it shows the state at page load).
  `queue_full_drops` in the API counts dropped triggers since the server started.

## Cost and budget

What a run cost and took is recorded when it ends (fields and the JSON are in
`docs/api.md`, Runs and `GET /usage`).

- **Duration** is always recorded: the runner measures it from the process
  start to the end of the run.
- **Tokens and cost** are recorded only when the agent reports them on its
  standard output (a JSON line with `"type": "result"` or `total_cost_usd`,
  as Claude Code's `stream-json` prints). A run whose agent reports nothing
  shows "not reported" and adds nothing to the cost sums; the sums say how many
  runs reported.
- **Budget per agent**: `max_run_seconds` and `max_cost_micros` (the team window's Engine section, or
  `PATCH /agents/{id}`). A run over a limit is stopped like a cancel (the whole
  process tree) and ends `canceled`, marked "stopped by budget limit", with the
  limit in its `run.finished` event. The time limit always works. The cost limit
  needs an agent that reports its running cost while it works; an agent that
  reports only at the end, or never, is not stopped by it (its cost is recorded
  afterwards). Lowering a limit does not affect a run that is already going: the
  limits are read when the process starts.
- **Usage limit of the provider**: a run that fails after its agent printed
  that the provider's usage limit was reached ends `canceled` with "usage limit
  reached", not `failed`, with the reset time when the provider gave one, and a
  `run.limit_hit` event is written in the transaction that ends the run. The
  dashboard shows each agent's tokens and working time for today and the last 7
  days, its limit hits, the last hit and the expected reset. Nothing pauses
  delegation yet; the event is for a later workflow rule.
- **Crash behaviour**: usage is written in the same transaction as the end of the
  run, so a crash leaves either the finished run with its usage or an active run
  that start-up marks `interrupted` without usage.

## Completion checks

The build check of a project's completion policy (`docs/api.md`) is a command
the server runs itself, so it must be installed on the server's machine and
work from a clean checkout: a card with work in the repository is checked on a
copy of its newest commit under `<data folder>/checks` (see
[agents.md](agents.md#completion-policy-and-confirmation)), and copies a crash
left are removed at the next start. It is started like an agent's process: no
shell, no `AURORA_*` variables, no standard input, the whole process tree killed
at its time limit (default 600 s, at most 3600 s) and at shutdown (Windows: a job
object; elsewhere a process group). At most two checks run at once. Nothing is
written while a check runs; a crash or kill leaves the card where it was and
the agent repeats the move. Decisions are in the event log:
`issue.completion_refused` for a refusal, a `policy` note (`bypassed` or `check`) in
the `issue.moved` payload, `completion_policy.updated` for a setting.

Human confirmation (`docs/api.md`) is a state per card in the database, changed
only together with its event: `issue.confirmation_required`,
`issue.ready_for_confirmation`, `issue.confirmed`, `issue.sent_back`. It runs
nothing on the server and has no settings.

## Transcripts (live output)

The output of a run is written, as it arrives, to `<data folder>/transcripts/<run
id>.log` (the data folder is the database's folder; the folder is created on
demand). It is an append-only file of JSON lines `{"t","s","d"}`, with `s` of `o`
(stdout), `e` (stderr) or `x` (a note from Aurora); the exact format, the
scrubbing of the run's key and the repository path, the flush rule (every 250 ms
or 8 KiB) and the reading rules are in `docs/api.md` (Runs) and at the top of
`crates/aurora/src/transcript.rs`, the one module that knows the format.

- **Cap.** 8 MiB per run by default; `AURORA_TRANSCRIPT_MAX_BYTES` (or
  `--transcript-max-bytes`) sets it, from 1024 bytes to 1 GiB. At the cap the file
  gets one `transcript truncated at N bytes` note and no more output; the process
  is not stopped.
- **Durability.** An append log: no rename-into-place, one `sync_data` when the run
  ends. A crash loses at most the last batch (250 ms or 8 KiB) and can leave a
  half-written last line, which readers ignore. The database records the file's
  size (`run.transcript_bytes`) and the truncation flag once, when the run ends
  (for a run canceled by a person, a moment after the cancel); no event is written
  per chunk. Reconciliation at start-up never touches the file. `aurora check`
  (`runs.transcripts`) fails when a recorded size does not match the file and only
  notes a missing file.
- **End notes.** The file ends with `run canceled`, `run timed out`, `server
  stopped` or `process exited with code N` when the server was alive to write it;
  a successful exit adds none, and a crash leaves none.
- **Reading and the page.** `GET /api/v1/runs/{id}/transcript` (polled with
  `after=next`) and `.../transcript.txt`; the run page and the issue's Runs
  section show a live Output panel that polls every second (every 3 seconds once
  nothing new arrives) until the run is done, with Follow and Download. The
  panel draws the session as a conversation: the prompt first, the agent's
  messages as rendered markdown (code blocks have a Copy button), one folded
  card per tool call with its result inside (an error opens), a quiet folded
  Thinking item, the agent's task list as a checklist that updates in place,
  hook and other system lines as one short line each (a hook's output is in a
  fold), a header with model and folder, a summary card at the end, "Jump to
  latest" and a "Working" line while the run is active. The Raw output switch
  shows the transcript text and is the only place JSON lines appear. There are
  no sockets: a slow or vanished browser costs the server nothing. Windows opens
  the file for the writer with std's default sharing, so a reader can open it
  while it is appended to.
- **Cancel.** The Cancel button (run page and Runs section; owners and members)
  calls `POST /api/v1/runs/{id}/cancel`: the process tree is ended
  (`taskkill /T /F` on Windows), the run becomes `canceled`, its key is revoked,
  the transcript keeps everything up to the kill and its `run canceled` note.
- **Backups.** Transcripts live under the data folder, outside the database. A
  backup that is meant to bring runs back with their output must include the
  `transcripts/` folder (`aurora backup` does; the copy taken before a migration
  is the database only). Nothing deletes a transcript, and there is no
  retention for them yet.
- **Not in MCP.** Agents cannot read transcripts through MCP or with their key: the
  output of one run can hold what another run's agent must not see.

## Working copies (git worktrees)

A project with a repository (`repo_path`, set by the owner; see `docs/api.md`)
gives every run of an agent without a `work_dir` its own git worktree. Aurora
runs the `git` it finds on `PATH` (or the program named by `AURORA_GIT`); on
Windows that is Git for Windows and nothing else is needed, WSL included.

- **Layout.** `<data folder>/worktrees/<run id>/`, a checkout of a new branch
  `aurora/<KEY>-<n>-run<id>` that starts at the base branch's commit (recorded in
  the run as `base_ref` and `base_commit`). The repository's own folder is never
  used as a working folder and its checked-out branch is never switched.
- **What git is asked.** Only `git` with an argument list (never a shell and never
  a command line built from text): `rev-parse`, `symbolic-ref`,
  `check-ref-format`, `worktree add`/`remove`/`prune`, `branch -D`,
  `status --porcelain --untracked-files=all` and `rev-list --count`. (`worktree
  remove --force` is used only to undo a worktree that was made a moment ago and
  failed to start, never on one a run has used.)
  Every call has a 60 second timeout (the process is killed and the step
  reported), at most 16 KiB of its error text is kept, prompts are off
  (`GIT_TERMINAL_PROMPT=0`), `GIT_OPTIONAL_LOCKS=0` is set and the language is
  fixed so the output can be read. All calls for one repository are serialised
  inside the server, because `git worktree add` and `remove` take the repository's
  lock; on Windows the repository's path is compared without regard to case. The
  repository's folder is removed from the error text stored on the run, because
  agents can read run errors.
- **Windows.** `git` runs with `core.longpaths=true` and without a console window.
  A `\\?\` prefix on a path (from canonicalisation) is stripped, and the forward
  slashes git prints are turned into backslashes, before a path is stored or
  compared. Keep the data folder path short anyway: a deep folder plus a deep
  repository can still exceed what other tools accept.
- **What is kept.** When the run ends, the worktree is inspected before the run's
  end is committed. If `git status` lists anything (untracked files too) or the
  worktree's `HEAD` is not `base_commit`, the folder and the branch are **kept**
  when the run ends, on any path: success, failure, cancel, timeout,
  shutdown (later removal: below). If it is untouched, the worktree and its branch are removed (a plain
  `git worktree remove`, without `--force`, so git itself refuses if it disagrees;
  Aurora then deletes only a folder it can prove is `…/worktrees/<digits>` and
  clean). When anything is uncertain the copy is kept with a note on the run.
  Problems while cleaning up never fail the run.
- **After integration.** When a card's change is integrated (and at each start),
  the card's kept copies on this server that have no uncommitted or untracked
  file and whose commits are all in that branch are removed with their branch,
  ignored build output included. The others stay. The folder is first renamed to
  `<run id>.removing` and only then deleted, so a crash leaves either the whole
  copy or one the next start finishes deleting. The run records
  `run.worktree_removed`. Copies of a remote worker are not touched.
- **Crashes.** If the server dies after a worktree was made, the next start marks
  the run `interrupted` and its working copy `kept`, then, before answering
  requests, reads the copy and records what it holds, so the next run on the
  card continues from changes found there (`run_after_worktree` is the crash
  test of an untouched copy). This is not done for a card on which a later run
  has already started; a copy that cannot be read is left "not inspected" and
  tried again at the next start. Recovery itself deletes nothing, even an
  untouched copy: it is then a kept copy like any other (see "After
  integration" above and "Housekeeping"). Start-up reports kept and unknown
  copies.
- **Looking at and removing a kept copy.** The run page and the issue's Runs
  section show the branch, folder, base and the number of changed files. To
  remove one by hand once its work is no longer needed:

  ```powershell
  git -C <repository> worktree remove <worktree folder>      # add --force for a dirty one
  git -C <repository> branch -D aurora/<KEY>-<n>-run<id>
  git -C <repository> worktree prune                          # if the folder was deleted by hand
  ```

  `aurora check` (`runs.worktrees`) reports a kept copy whose folder is gone, or a
  removed one whose folder is still there, as a note, never as a failure.
- **Not exposed to agents.** The repository's folder (`repo_path`) is not in the
  prompt, the environment, an MCP tool or an agent's view of the project or of a
  run. Agents learn only the worktree's folder, `AURORA_WORKDIR`, and branch.

## The crash tests

`crates/aurora/tests/runner_crash.rs` kills the real binary at each `run_*`
failpoint while the fake agent (`crates/aurora/examples/fake_agent.rs`) is being
launched, restarts it and checks that the run is `interrupted` exactly once, its
key is revoked, redelivery of the assignment makes no second run and `aurora
check` passes. `run_after_worktree` is tested against a project with a real
(temporary) git repository: the working copy and its branch survive the crash and
the restart. `run_after_transcript_write` kills the server while the agent is
still running and has printed part of its output: after the restart the run is
interrupted, the transcript file is readable (a torn last line is ignored) and
the checks pass. `run_after_queue` and `run_after_promote` are tested with the
global limit set to 1: a queued run survives a crash and is promoted exactly once
after the restart; a run killed between its promotion and its spawn is
`interrupted` and nothing starts twice. The rest of this section is about the
write-path matrix.

`crates/aurora/tests/crash_matrix.rs` runs the real binary built by `cargo test`.
For every failpoint above and several hit counts (1, 2, 5, 17 where there are
enough writes), it starts a server on a temporary data folder, runs a script of
about 26 API writes (projects, types, labels, agent, issues, comments, links,
documents, initiatives, a consumer that polls and acknowledges) against a server
armed to die at that hit, and then:

1. checks the crashed files (library and `aurora check`),
2. restarts on the same folder, which must notice the crash,
3. checks again, and verifies over HTTP that every change the client saw
   acknowledged is there,
4. retries the request that was in flight with its original `Idempotency-Key`
   and proves it was applied exactly once (and that repeating it is a replay),
5. verifies a consumer is given every event after its cursor, once.

Further cases: the live event stream with `before_event_delivery` (the event is
delivered after the restart), and `mid_migration` on a database with data at the
previous schema (killed, then migrated by the restart, with a backup), and on new
databases at the first, a middle and the last migration. Run them with `cargo test
-p aurora --test crash_matrix` (about 15 seconds).

## The kill-loop soak

`crates/aurora/tests/soak.rs` is ignored by default. It runs the real binary on
a temporary folder under load from four client threads (create issues, comments,
moves, links, documents, archives, immediate repeats of a request with the same
`Idempotency-Key`) and a consumer thread polling and acknowledging, and every 2 to
10 seconds (random) kills the server process and starts it again. After **every**
restart it:

* runs the invariant checks on the crashed files and again after the restart
  (the library each time, the `aurora check` command every fifth round),
* verifies that everything the clients saw acknowledged since the last round, and
  a random sample of older facts, is present,
* compares the number of soak issues in the database with the creates
  acknowledged (no loss, no duplicate), and that no title exists twice,
* clients resend a request that got no answer with the same `Idempotency-Key`.
* a run thread starts runs of a fake agent (which sleeps two seconds) on fresh
  issues, faster than they finish, with the overall limit at 2
  (`AURORA_MAX_RUNS=2`), cancels some of what waits, and watches
  `GET /api/v1/queue`: never more than 2 runs started at once and queue
  positions 1, 2, 3 ... in order. After every restart the check also finds no
  more than 2 runs `starting`/`running` and no run promoted or finished twice,
  and the invariant checks cover the rest (`runs.queue`, `runs.no_orphans`,
  event replay). Run `cargo build --examples -p aurora` first: the agent is an
  example binary. A killed server's fake agents die with it on Windows (job
  objects); at the end the soak lists the fake agents it started and fails if any
  is still alive after the final shutdown (Windows).

It prints a summary (kills, restarts, writes acknowledged, resends, checks,
runs by status, duration) and fails on any violation. Memory stays bounded: only the unverified
acknowledgements and a reservoir of 2000 older facts are kept.

```powershell
# two minutes (default)
cargo test -p aurora --test soak -- --ignored --nocapture
# the one-hour acceptance run
$env:AURORA_SOAK_SECONDS = "3600"
cargo test -p aurora --test soak -- --ignored --nocapture
```

Only the soak's own child process is killed. Leave the machine alone while it
runs (it uses a temporary folder and a random localhost port). The test is
considered passed when the process exits successfully and the summary shows
`violations: 0`.

## Running as a service

```text
aurora service install [--name <name>] [--now] [--user <account>] [server flags]
aurora service uninstall [--name <name>]
```

Run from an administrator prompt (Windows) or as root (Linux). The server flags
given to `install` (`--db`, `--port`, `--tls-cert`, ...) are what the service
starts with; relative paths are made absolute and `--db` is always saved.
**Environment variables are not saved**: a service does not see them, so pass
settings as flags. The default name is `aurora`.

| | Windows | Linux |
|---|---|---|
| what is installed | service `<name>`, automatic start, runs as Local System | `/etc/systemd/system/<name>.service`, enabled (`WantedBy=multi-user.target`) |
| restart | after a failure, 5 s pause, at most 5 restarts in 10 minutes, then it stays down; a non-zero exit counts as a failure | `Restart=on-failure`, `RestartSec=5`, `StartLimitBurst=5` in `StartLimitIntervalSec=600` |
| stop | the stop control runs the normal graceful shutdown (up to 60 s) | SIGTERM, `TimeoutStopSec=60` |
| why it stopped | `aurora-service.log` beside the database: the stop reason (service stop, computer shutdown), the error of a failed server, panics | `journalctl -u <name>` (systemd adds the exit status or signal) |

A deliberate stop (`sc stop`, `systemctl stop`) is never restarted. `uninstall`
stops the service, waits for it, then removes it. After the restart limit is
used up, start it by hand once the cause is fixed (`sc start <name>`,
`systemctl reset-failed <name>` then `systemctl start <name>`). The Windows log
file is appended to and not rotated.
