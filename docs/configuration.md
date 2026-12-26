# Configuration

Every setting is a command-line flag and an environment variable. A flag wins
over the variable. A value out of range stops the start with a message that
names the flag or variable. Flags accept `--name value` and `--name=value`.
Environment variables are read by `aurora` itself, so on Windows set them with
`$env:AURORA_PORT = "9000"` in PowerShell before the command.

The list was read from `crates/aurora/src/config.rs` and checked against
`aurora --help`. Settings that are not in `--help` are marked "hidden": they
work, but they are meant for tests or rarely needed.

For a switch (a flag without a value), the variable is on when it is `1` or
`true`, unless the row says otherwise.

## Server options

| Flag | Variable | Default | Meaning |
|---|---|---|---|
| `--db <path>` | `AURORA_DB` | `aurora.db` | The database file. All other data (transcripts, contexts, working copies, backups) sits next to it. Also read by every subcommand. |
| `--host <ip>` | `AURORA_HOST` | `127.0.0.1` | The IP address to listen on. A name is not accepted. Use `0.0.0.0` or `::` to listen on all addresses (read [security.md](security.md) first). |
| `--port <port>` | `AURORA_PORT` | `8787` | The TCP port. |
| `--public-url <url>` | `AURORA_PUBLIC_URL` | none | The `http(s)://` address people reach the server at (a trailing slash is dropped). Used for absolute links in the first message of an agent run and for the environment of runs. With `https://` the session cookie gets `Secure` (see [operations.md](operations.md#secure-defaults-tls-cookies-rate-limits)). The address can also be saved by the owner in **Settings › Network** (`/settings/network`, see [settings.md](settings.md)); the flag wins over the saved one, and a stored change applies to the next run, pairing command and sign-in without a restart. |
| `--allow-unsafe-location` | `AURORA_ALLOW_UNSAFE_LOCATION` | off | Start although the database is on a network share or in a cloud-synced folder. Development only: committed data may be lost. Also accepted by `compact` and `reset-password`. |
| `--tls-cert <file>`, `--tls-key <file>` | `AURORA_TLS_CERT`, `AURORA_TLS_KEY` | none | Serve HTTPS from a PEM certificate chain and a PEM private key. Give both or neither. Read once at start: restart to use a renewed certificate. |
| `--trust-proxy` | `AURORA_TRUST_PROXY` | off | Take the client address for rate limits from the last entry of `X-Forwarded-For`. Only behind a proxy you run, and only if all requests come through it. |
| `--worker-program <file>` | `AURORA_WORKER_PROGRAM` | `aurora-worker.exe` beside the server program | The Windows worker program the owner can download on the Workers page. When there is no such file the page says so. See [workers.md](workers.md). |
| none | `RUST_LOG` | `info` | The log filter (the `tracing` syntax, for example `RUST_LOG=aurora=debug`). Logs go to standard error. |

## Runner and queue

| Flag | Variable | Default | Meaning |
|---|---|---|---|
| `--max-runs <n>` | `AURORA_MAX_RUNS` | `4` | How many agent runs go at once, all agents together. 1 to 64. More runs wait in the queue. |
| `--max-queued-per-agent <n>` | `AURORA_MAX_QUEUED_PER_AGENT` | `20` | How many queued runs one agent may have. 0 to 1000. With 0 nothing waits: a trigger over the limit is dropped. Hidden. |
| `--max-queue-wait-secs <n>` | `AURORA_MAX_QUEUE_WAIT_SECS` | `0` (never) | A queued run that waited this long is canceled. 0 to 604800. Hidden. |
| `--transcript-max-bytes <n>` | `AURORA_TRANSCRIPT_MAX_BYTES` | `8388608` (8 MiB) | The size cap of one run's transcript file. 1024 to 1073741824. Hidden. |
| none | `AURORA_LIMIT_RETRY_WAIT_SECS` | `3600` | How long a run that hit the model provider's usage limit waits before it is restarted when the provider gave no reset time. 60 to 86400. See [agents.md](agents.md). |
| none | `AURORA_LIMIT_RETRIES` | `3` | How many restarts in a row are tried when the provider gave no reset time. 0 to 20. |
| none | `AURORA_CONTEXT_FOLDERS` | on | `0` or `false` starts a run that uses an agent context and has no working copy in the run's own folder instead of a stable folder `contexts/<id>` under the data folder. A run with a working copy always starts there. See [agents.md](agents.md). |
| none | `AURORA_BUILD_FOLDER_VARS` | `CARGO_TARGET_DIR` | The environment variables (separated by commas or spaces) set to the build folder `builds/<context id>/<project key>` under the data folder for a run that has a context, in place of any value the server's own environment has. Empty turns it off. Read by the server and by a worker. The folder grows. See [agents.md](agents.md). |

Per-agent limits (concurrency, budgets, timeouts) are set on the agent, not
here; see [agents.md](agents.md).

## Automations

| Flag | Variable | Default | Meaning |
|---|---|---|---|
| `--automation-max-depth <n>` | `AURORA_AUTOMATION_MAX_DEPTH` | `5` | How deep a chain of automations may go (an automation whose action triggers another). 1 to 20. Hidden. |
| `--automation-per-minute <n>` | `AURORA_AUTOMATION_PER_MINUTE` | `30` | How many times one automation rule may fire in a minute. 1 to 1000. Hidden. |

See [automations.md](automations.md).

## Request ids

| Flag | Variable | Default | Meaning |
|---|---|---|---|
| `--request-retention-days <n>` | `AURORA_REQUEST_RETENTION_DAYS` | `7` | How long a request id (the idempotency key of a write) is remembered. 1 to 3650. Hidden. |

## Backups

| Flag | Variable | Default | Meaning |
|---|---|---|---|
| `--backup-dir <path>` | `AURORA_BACKUP_DIR` | `<db file name>.backups` beside the database | Where backups and the copies taken before a migration are kept. Also the default of `backup` (`--to`) and `recover` (`--from`). |
| `--backup-every-hours <n>` | `AURORA_BACKUP_EVERY_HOURS` | off | Take a full backup this often while the server runs. 1 to 8760. |
| `--backup-keep <n>` | `AURORA_BACKUP_KEEP` | `14` | How many scheduled backups to keep. 1 to 1000. |
| `--drill-every-hours <n>` | `AURORA_DRILL_EVERY_HOURS` | `24` | Restore the newest backup into a scratch folder this often and compare it with its manifest. 1 to 8760; `0` turns it off. |
| `--backup-every-secs <n>` | `AURORA_BACKUP_EVERY_SECS` | none | Like `--backup-every-hours`, in seconds (1 to 31536000). Hidden, for tests. |
| `--drill-every-secs <n>` | `AURORA_DRILL_EVERY_SECS` | none | Like `--drill-every-hours`, in seconds. Hidden, for tests. |

## Retention

By default nothing is deleted. See [operations.md](operations.md#retention-and-compaction).

| Flag | Variable | Default | Meaning |
|---|---|---|---|
| `--retain-events-days <n>` | `AURORA_RETAIN_EVENTS_DAYS` | off | Remove operational events (backup reports, the start event of finished runs) older than this. 1 to 3650. The audit trail is never removed. |
| `--retain-transcripts-days <n>` | `AURORA_RETAIN_TRANSCRIPTS_DAYS` | off | Delete transcripts of runs that ended longer ago than this. 1 to 3650. |
| `--retain-transcripts-mb <n>` | `AURORA_RETAIN_TRANSCRIPTS_MB` | off | Delete the oldest finished transcripts until the rest fit in this many megabytes. 1 to 16777216. |
| `--retain-webhook-log-days <n>` | `AURORA_RETAIN_WEBHOOK_LOG_DAYS` | off | Remove webhook deliveries (and their tries) that settled longer ago than this. 1 to 3650. |
| `--retention-every-secs <n>` | none | 3600 | Time between retention passes (the first is 30 s after start). 1 to 31536000. Hidden, flag only. |

## Webhooks

See [webhooks.md](webhooks.md). The URL rules are in [security.md](security.md).

| Flag | Variable | Default | Meaning |
|---|---|---|---|
| `--allow-insecure-webhooks` | `AURORA_ALLOW_INSECURE_WEBHOOKS` | off | Let webhooks use plain `http` and reach private addresses. |
| `--webhook-allow-host <host>` | `AURORA_WEBHOOK_ALLOW_HOSTS` | none | Let webhooks reach this host even if it resolves to a private address. Repeat the flag, or comma-separate the variable. |
| `--webhook-timeout-secs <n>` | `AURORA_WEBHOOK_TIMEOUT_SECS` | `10` | How long one try may take. 1 to 120. Hidden. |
| `--webhook-max-in-flight <n>` | `AURORA_WEBHOOK_MAX_IN_FLIGHT` | `4` | Requests at once. 1 to 64. Hidden. |
| `--webhook-max-attempts <n>` | `AURORA_WEBHOOK_MAX_ATTEMPTS` | `7` | Tries per delivery. 1 to 20. Hidden. |
| `--webhook-max-age-hours <n>` | `AURORA_WEBHOOK_MAX_AGE_HOURS` | `24` | Give up on a delivery this long after it began. 1 to 720. Hidden. |
| `--webhook-disable-after <n>` | `AURORA_WEBHOOK_DISABLE_AFTER` | `50` | Failed tries in a row that switch a webhook off. 1 to 10000. Hidden. |
| `--webhook-retry-delays-ms <list>` | `AURORA_WEBHOOK_RETRY_DELAYS_MS` | 10 s, 30 s, 2 min, 10 min, 1 h, 6 h | Comma-separated waits between tries, each 1 to 86400000 ms. Hidden, for tests. |

## Rate limits

In memory; a restart resets them. `0` turns a limit off. 0 to 1000000. See
[operations.md](operations.md#secure-defaults-tls-cookies-rate-limits).

| Flag | Variable | Default | Meaning |
|---|---|---|---|
| `--signin-failures-per-user <n>` | `AURORA_SIGNIN_FAILURES_PER_USER` | `5` | Failed sign-ins for one user name in 15 minutes before `429`. |
| `--signin-failures-per-address <n>` | `AURORA_SIGNIN_FAILURES_PER_ADDRESS` | `20` | Failed sign-ins from one address in 15 minutes before `429`. |
| `--api-rate-per-key <n>` | `AURORA_API_RATE_PER_KEY` | `600` | API calls per minute for one key (a session counts as its user). |
| `--api-rate-per-address <n>` | `AURORA_API_RATE_PER_ADDRESS` | `120` | API calls per minute for one address without valid credentials. |

## Variables given to agent runs and extensions

These are not settings of the server. The runner sets them for the program it
starts (`AURORA_URL`, `AURORA_API_KEY`, `AURORA_RUN_ID`, `AURORA_ISSUE`,
`AURORA_PROJECT`, `AURORA_TRIGGER`, `AURORA_WORKDIR`, `AURORA_MCP_URL`,
`AURORA_BRANCH`): see [agents.md](agents.md). The git extension reads
`AURORA_URL`, `AURORA_EXTENSION_KEY`, `AURORA_GIT_WEBHOOK_SECRET`,
`AURORA_GIT_LISTEN`, `AURORA_GIT_STATE` and `AURORA_GIT_CONFIG`: see
[git-extension.md](git-extension.md). The server and a worker run the `git` on
`PATH`, or the program `AURORA_GIT` names (see
[version-control.md](version-control.md)). A project's repository, base branch
and "allow integration" are project settings, not options of the server (see
[api.md](api.md)). `AURORA_TEST_FAILPOINT` and the
`AURORA_*_HELPER_*` variables belong to the crash tests; do not set them (see
[operations.md](operations.md#failpoints-development-and-tests-only)).

## Subcommands

`aurora` with no subcommand runs the server. Exit code 0 means success and 1
means failure for every subcommand, except `check` and `import --verify`, which
have their own codes.
A bad flag prints the usage and exits with 1. `--help` or `-h` after any
subcommand prints the usage and exits with 0.

| Command | Options | What it does | Exit codes |
|---|---|---|---|
| `aurora` | the server options above | Run the server. | 0 after a graceful stop; 1 if it could not start or failed |
| `aurora check` | `--db <path>`, `--json` | Run the invariant checks without changing the database; may run beside a server. | 0 all checks passed; 1 a check failed; 2 the database could not be opened |
| `aurora backup` | `--db <path>`, `--to <folder>`, `--keep <n>` (1 to 1000) | Take a full verified backup (database and transcripts); safe beside a running server. `--keep` deletes older backups beyond n afterwards. | 0; 1 on failure or if the backup failed its own check |
| `aurora restore <backup folder>` | `--db <path>`, `--force` | Restore a backup into a clean place; refuses if the database exists. `--force` moves files in the way to `replaced-<time>` first. Stop the server first. | 0; 1 |
| `aurora recover` | `--db <path>`, `--from <folder>`, `--force` | Restore the newest backup that still verifies, and say how old the restored state is. | 0; 1 |
| `aurora compact` | `--db <path>`, `--allow-unsafe-location` | Rewrite the database without free pages. Server stopped; needs free disk about the size of the database. | 0; 1 |
| `aurora reset-password <user>` | `--db <path>`, `--password-stdin`, `--allow-unsafe-location` | Set a new password and end the user's sessions. Server stopped. Asks twice, or reads one line from standard input. | 0; 1 |
| `aurora import <bundle.json>` | `--db <path>`, `--map-users <file>`, `--dry-run`, `--into-existing`, `--no-backup`, `--backup-dir <path>`, `--allow-unsafe-location` | Load a project from an import bundle, after a backup, all or nothing. Server stopped. See [import.md](import.md). | 0; 1 |
| `aurora import --verify <bundle.json>` | `--db <path>` | Compare the bundle's issues, links, comments and documents with the database. Server stopped. | 0 they match; 2 they differ; 1 the comparison could not be made |
| `aurora service install` | `--name <name>` (default `aurora`), `--now`, `--user <account>` (systemd), and the server options | Install the server as a Windows service or a systemd unit. Run as administrator or root. | 0; 1 |
| `aurora service uninstall` | `--name <name>` | Stop and remove the service. | 0; 1 |

`AURORA_DB` is read by every subcommand, `AURORA_BACKUP_DIR` is the default of
`backup --to`, `recover --from` and `import --backup-dir`, and
`AURORA_ALLOW_UNSAFE_LOCATION` is read by `compact`, `reset-password` and
`import`, so one set of variables serves the server and the tools.
Details and examples for backup, restore and recover, reset-password, compact
and service are in [operations.md](operations.md).

### Examples

```bash
aurora check --db aurora.db
```

```text
Checking aurora.db (schema version 32)
ok    sqlite.integrity_check     integrity_check: ok
...
All 19 checks passed.
```

(The list of checks is longer than shown. The exit code is 0.)

```bash
aurora check --db missing.db; echo "exit=$?"
```

```text
cannot open missing.db: database error: missing.db is not a file
exit=2
```

```bash
aurora restore aurora.db.backups/aurora-backup-20261125T085250Z --db copy/aurora.db
```

```text
Restored aurora.db.backups/aurora-backup-20261125T085250Z to copy/aurora.db (schema version 32, 47 tables, 40 rows, 0 files). Start aurora with --db copy/aurora.db to use it.
```

Run again, it refuses and exits with 1:

```text
aurora: copy/aurora.db already exists; restore only into a clean location (move or remove it first)
```

```bash
echo 'a new password phrase' | aurora reset-password ada --db copy/aurora.db --password-stdin
```

```text
Password set for ada. 1 session(s) ended. API keys are unchanged.
```

On Windows PowerShell the same commands work with `aurora.exe` and backslashes.
Pass the password on standard input only in scripts you control: it ends up in
the shell history of whoever types it.
