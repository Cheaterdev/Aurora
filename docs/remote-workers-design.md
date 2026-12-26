# Remote workers: design

Status: **built, except the parts listed as not built below.** This is the
design as it was proposed, kept for its reasoning; where the code differs, the
code and [workers.md](workers.md) (the user guide) are right.

* **Built:** design (a), the polling worker with leases and long polls; agent
  `placement` and `tool`; pairing codes, worker keys and revoking; claim,
  lease, heartbeat and the lease reaper; output streaming by offset; working
  copies from the worker's own clone (project `repo_url` and per-worker clone
  addresses); the `aurora-worker` program (`pair`, `run`); tool detection and
  matching with "why runs wait"; output adapters with the Claude adapter; the
  Workers page; `install`, `uninstall` and `status` on Windows.
* **Not built:** the Codex adapter (item 10 of the list at the end; a `codex` tool runs with plain-text
  output); signed-in checks (always "unknown"); `install --service`; running the
  completion-policy check on the worker; returning a lost claim to the queue;
  encrypting the key file with DPAPI; `placement` and `tool` on the agent form.
* **Different from this text:** the default lease is 300 seconds, a per-worker
  setting (30 s to 24 h); unsent output is kept in the run's `output.log` on
  disk rather than in a memory buffer, so none is dropped; plain HTTP needs
  `--allow-http`; run branches are never pushed; a context's runs wait for the
  worker that holds its session; a run whose claim answer was lost ends
  `interrupted`.

The server is moving to the NAS. The agents (Claude Code, Codex, builds and
tests) must keep running on the owner's Windows PC, and perhaps later on the NAS
too. Today the runner starts every agent as a child process of the server, on
the server's machine. This document describes how a separate program,
`aurora-worker`, would run agents on another machine while the server keeps the
cards, the queue, the history and the settings.

It is written for someone who has not read the code. Where it names code, the
paths are relative to the repository root.

## How runs work today (short)

1. An event (a card assigned, a mention, a manual start, an automation) reaches
   the runner's **dispatcher** (`crates/aurora/src/runner/mod.rs`,
   `Runner::dispatch_loop`, `handle_trigger`), which asks
   `agents::triggers_for_event` (`crates/aurora-store/src/agents.rs`) what to
   start and creates a run row (`runs::create_run_choosing` in
   `crates/aurora-store/src/runs.rs`), `queued` when a limit is full.
2. The **scheduler** (`Runner::schedule_loop`, `schedule_in_tx`, store
   `runs::schedule`) promotes queued runs oldest first. In one transaction a run
   becomes `starting`, gets its own API key, its working-copy plan and its first
   message (`Runner::render_first_message`).
3. A **run task** (`Runner::execute`, `drive`, `spawn_agent`) makes the git
   worktree (`Runner::make_worktree`, `crates/aurora/src/gitwork/mod.rs`
   `Git::create_worktree`), builds the process (`crates/aurora/src/runner/spawn.rs`
   `prepare`: arguments with `{prompt}`, `{issue}`, `{run_id}`, `{mcp_config}`,
   `{workdir}`, the `AURORA_*` environment, the MCP config file, no shell), starts
   it contained in a Windows job object (`runner/platform/windows.rs` `spawn`,
   `Contained`), writes its output to the transcript
   (`crates/aurora/src/transcript.rs` `TranscriptWriter`), reads cost, tokens,
   session and progress out of it (`runner/usage.rs` `Feed`, `runner/provider.rs`,
   `runner/provider/report.rs`, `runner/limit.rs`), and enforces the timeout and
   budgets.
4. When the process ends, the worktree is inspected and kept or removed
   (`Runner::settle`), and one transaction (`runs::finish_run`) records the
   outcome, revokes the run's key and writes the events.
5. If the server dies, the next start marks every active run `interrupted`
   (`runs::reconcile_startup_with`, after `runner/reap.rs` kills leftovers).
   Nothing is restarted by itself.

The remote worker splits step 3 (and the git part of step 4) off to another
machine. Steps 1, 2 and the database half of 4 and 5 stay on the server.

## The owner's direction

These six points were decided by the owner. The design follows them and does not
reopen them; the section that implements each is named.

| # | Decision | Where in this design |
|---|---|---|
| 1 | Command-line worker, no UI of its own: it polls, claims a run, runs it locally, streams the transcript back, reports the end. | B(a), "The protocol" |
| 2 | Settings live on the server and are edited on a **Workers** page; the worker fetches them with every poll; changes are in the history. | "Settings and the Workers page" |
| 3 | Pairing with a one-time code; a key made only for that worker; stored in a file only the owner's account can read; revoking on the page revokes the key; the worker key never reaches an agent. | "Pairing and the worker key" |
| 4 | Starts with Windows as a Scheduled Task at the owner's sign-in, hidden, restarted on crash; `install`, `uninstall`, `status`. | "Starting with Windows" |
| 5 | AI-independent: the worker executes a run spec; tool-specific knowledge (MCP config, output adapter) stays on the server; several tools at once with limits per worker and per tool. | A, "Output adapters" |
| 6 | Tool detection by version checks only; the server hands a run only to an online worker with the tool and a free slot; the page says why a run waits. | "Tool detection and matching" |

---

## A. What a run needs, and where it comes from

Each line says what the run needs, where it comes from today, and where it comes
from with a remote worker.

| Need | Today (local) | Remote worker |
|---|---|---|
| **First message** | Rendered at promotion (`render_first_message`), stored on the run (`runs::set_message`), written to standard input or the `{prompt}` argument. | Unchanged on the server: rendered when the run is claimed, stored on the run, and sent in the run spec. The worker writes it to standard input or substitutes `{prompt}`, with the same rule that a `.cmd`/`.bat` shim cannot take `{prompt}`. |
| **Run key** | Created at promotion, passed as `AURORA_API_KEY` and inside the MCP config file; revoked by `finish_run`. | Created at claim, sent once in the run spec over TLS. The worker keeps it in memory and in the run's private MCP config file only, deletes that file when the run ends, and scrubs it from the output before sending. The server still revokes it in `finish_run` and when a lease is lost, so a key never outlives its run. |
| **MCP address** | `--public-url` or the listen address, plus `/mcp`. | The server's **public URL** (the NAS address behind the reverse proxy). The agent on the PC calls the NAS directly with the run key; nothing is relayed through the worker. A server without `--public-url` refuses to hand runs to workers and says so on the Workers page. |
| **MCP config file** | `spawn::prepare` writes `runs/<id>/mcp.json` for a command named `claude` or an argument `{mcp_config}`. | The **server** decides the file's content per tool (it is tool knowledge, decision 5) and sends it in the spec as "file name + text"; the worker writes it privately in its run folder and substitutes `{mcp_config}`. The worker does not know what Claude or Codex expects. |
| **Working folder** | A git worktree under `<data>/worktrees/<id>` when the project has `repo_path`; else the agent's `work_dir`; else an empty `runs/<id>/work`. | On the **worker**, under the worker's *working folder* setting: `<working folder>/worktrees/<id>`, or `<working folder>/runs/<id>/work`. An agent `work_dir` is a worker-side path and only valid for a worker that has it (a per-worker override, see Settings). |
| **The repository** | `repo_path` on the server's disk; the server runs `git worktree add`. | The worker keeps its **own clone** per project at `<working folder>/repos/<KEY>`, made from a **clone address** the worker can reach (a new project setting, `repo_url`, or a per-worker override). Before each run it fetches, resolves the base branch, and makes the worktree and branch `aurora/<KEY>-<n>-run<id>` exactly as today. It reports `base_ref` and `base_commit` back. A run that continues earlier work gets `start` in its spec (the revision and its base) and makes the copy there, from its clone or the clone address; it fails when neither has the commit, and a worker that does not say in its polls that it can do this is not offered such a run. **Credentials stay on the worker**: git uses the owner's own credential manager or SSH keys on the PC; the server never sees, stores or sends a git credential. |
| **Who owns the branch** | The run branch lives in the server's repository; a person merges it (Aurora never merges or pushes). | The branch lives in the **worker's clone**. Aurora still never pushes, merges or deletes a branch with changes. The person merges on the PC (the "Next step for a person" text names the worker and its folder), or the agent pushes if its own instructions say so. Whether the worker should push run branches to the remote is an open question. |
| **Keep or remove the copy** | `Runner::settle`: inspected before the run is finished; kept if anything changed. | Same rules, run by the worker before it reports the end; the result (`WorktreeEnd`: state, changed files, commits, uncommitted) travels in the finish report and is recorded by `finish_run` as today. |
| **Transcript** | Appended to `<data>/transcripts/<id>.log` by `TranscriptWriter`, flushed every 250 ms or 8 KiB, capped (8 MiB). | The worker batches output the same way and posts each batch with its **byte offset**; the server appends it through the same `TranscriptWriter`, so the file format, the cap, scrubbing and the live Output panel do not change. A repeated batch (same offset) is ignored. The worker keeps unsent batches in memory (bounded, e.g. 4 MiB) while the server is unreachable, and writes a local copy `runs/<id>/output.log` so nothing is lost if the cap of the buffer is reached; the end report says if output was dropped. |
| **Cost, tokens, session, progress, `NEEDS_PERSON`, limit hits** | Read from the output on the server's side of the pipe (`usage::Feed`, `provider`, `report`, `limit`). | Still read **on the server**, from the streamed transcript, by the tool's output adapter (decision 5). The worker does not parse output. |
| **Cancellation** | `Runner::stop_process` kills the job object. | The server marks the run *cancel requested*. The worker learns it on its next poll (at most a few seconds) and kills the process tree with the same containment code, then reports `canceled`. |
| **Timeout and `max_run_seconds`** | Enforced by the run task. | Sent in the spec and enforced **by the worker** (it owns the clock of the process). The server also enforces them as a backstop through the lease: a run past its time plus a margin is canceled. |
| **`max_cost_micros`** | `Feed::cost_above` while the run is going. | Enforced **by the server**, because only the server's adapter reads cost: when the limit is crossed it marks the run *cancel requested* with `budget_stop`. |
| **Completion** | Exit code, then the outcome rules (`success`, `needs_person`, `limit_reached`, ...). | The worker reports the exit code and how the process ended (exited, killed for timeout, killed for cancel, could not start). The server applies the same outcome rules in `finish_run`. |
| **Completion policy check** (`check_command` in `check_dir`) | Runs on the server when an agent moves a card to Done. | It runs on the server and cannot see the worker's copy, so a remote run's move is refused where the check is required; see Open questions. |
| **Agent contexts (resumed sessions)** | The process starts in the working copy (without one, in `<data>/contexts/<id>`); the session reference is read from output. | The same on the worker (`<working folder>/contexts/<id>` for a run without a copy). A tool's saved session exists only on the machine that made it, so a context remembers the worker it last ran on and its runs prefer that worker (see Open questions for what happens when that worker is gone). |
| **Containment** | Windows job object; Linux process group. | The same code, moved to a shared crate and used by the worker. A worker that dies takes its job object, and so its agents, with it. |
| **Environment** | Server environment minus `AURORA_*`, plus the run's variables. | Worker environment minus `AURORA_*` (which also removes the worker's own key variable), plus the run's variables from the spec, plus the spec's extra environment. Same rule, different machine. |

---

## B. Three protocol designs

### (a) The worker polls, claims a run with a lease, and heartbeats (recommended)

The worker opens every connection; the server never connects to the PC. This
works through NAT, home routers and the reverse proxy without any change, and
the server stays a plain HTTP server.

**The loop.**

1. `POST /api/v1/worker/poll` every 5 seconds (or held up to 25 seconds as a
   long poll when the worker has free slots, so a new run starts within a
   second). The body is the heartbeat: worker version, detected tools, free
   slots, and the state of each run it holds (`running`, pid, last offset). The
   answer: the current settings (with a version number), the runs to cancel, the
   runs whose lease is lost (to abandon), and at most one **offer**.
2. An offer is already a claim: in the same writer transaction the server picks
   the oldest queued run this worker may take, moves it to `starting`, records
   `worker_id`, a fresh **lease id** and `lease_until = now + 60 s`, creates the
   run key, renders the first message, and returns the **run spec**. If the
   answer is lost on the way, the next poll carries no knowledge of that run;
   the lease runs out and the run becomes `interrupted` (it is never handed to a
   second worker by itself).
3. `POST /api/v1/worker/runs/{id}/started` with the lease id, pid, worktree base
   commit: the run becomes `running`.
4. `POST /api/v1/worker/runs/{id}/output` with the lease id, offset and bytes,
   every 250 ms or 8 KiB.
5. Each poll renews the lease of every run it lists.
6. `POST /api/v1/worker/runs/{id}/finish` with the lease id, exit status, how it
   ended, the worktree result and whether output was dropped. This calls the
   existing `finish_run`.

Every write carries a request id (`Idempotency-Key`, the existing
`crates/aurora/src/idem.rs` and store `request_log`), so a repeat after a
timeout returns the first answer.

**Security.** The worker key is a new kind of key bound to one worker. With it
a caller can only call the `/worker/...` routes above, for its own worker id and
for runs whose lease it holds.

- *What a stolen worker key can do:* poll and claim the queued runs this worker
  is allowed to take. A claimed run comes with its first message (card text,
  comments) and a **run key**, which can act in that run's project like the
  agent can, until the run ends or the lease is lost. It can also send false
  output and false results for runs it claimed. This is real, and it is why the
  Workers page shows each claim with its source address and why revoking is one
  click.
- *What it must not be able to do (and cannot):* read cards or any other API
  route, read transcripts, change settings (its own included), pair or create
  keys, claim for another worker, report on a run it does not hold, or keep a
  run key alive after the run ends. Settings travel server → worker only.
- Pausing a worker stops new claims at once; revoking it revokes the key, loses
  the leases of its runs (they become `interrupted`) and revokes their run keys.

**Failure cases.**

| Case | What happens |
|---|---|
| PC sleeps or loses the network mid-run | The agent is frozen; polls stop; after the lease (60 s, a setting) the server marks the run `interrupted` ("worker lost"), revokes its key, comments and moves the card back, exactly like a server crash today. On waking, the worker's next poll lists the run, the server answers *abandon*, and the worker kills the process, keeps the worktree, sends the rest of the output it buffered and stops. |
| Worker or PC dies mid-run | The job object closes and the agent dies with it. The lease runs out: `interrupted`. On the next start the worker finds the run folder, reports it as gone, keeps the worktree. |
| Lease lost while the process still runs (a long network gap) | Same as sleep: the server already decided, the worker obeys *abandon*. A run is never "taken back": once `interrupted`, it stays so. |
| Server restarts while a remote run is going | Unlike a local run, the process is not the server's child and keeps going. Start-up must **not** mark leased remote runs `interrupted`; it gives them until `lease_until` plus a grace period to be reported by their worker. The worker retries polls with backoff and keeps buffering output. Local runs keep today's rule. |
| Duplicate delivery (a poll answer, an output batch or a finish repeated) | Claims are tied to the lease id; output is placed by offset; finish and started are idempotent by request id and by the run's state (a finished run answers "already finished" with its outcome). |
| Answer to a claim lost | The worker never heard of the run; the lease expires; `interrupted`. A person starts it again. (A later improvement could return a run unclaimed when the worker never said `started`; not in the first version, to keep "never restarted by itself" simple.) |
| Two workers poll at once | Claims are made in the single writer task, one transaction each, so a run can have only one lease. |

**Fit with `interrupted` and the event rules.** A lost lease uses the same
transaction as today's start-up reconciliation (`runs::reconcile_startup_with`
generalised to "interrupt this run for this reason"), so the comment, the card
move and the `run.*` events are identical. Every state change (claimed, started,
finished, lease lost) writes its event in the same transaction as the change.
Event consumers already tolerate repeats. Queued runs remain intent and survive
any restart of either side.

**Size.** The largest part is moving the execution code into a shared crate and
writing the worker program; the server side is new routes, a lease reaper and
changes to scheduling and start-up. About eleven cards (see C).

### (b) The server pushes over a connection the worker keeps open

The worker opens a WebSocket (or a server-sent-events stream plus POSTs) to the
server and keeps it open. The server pushes "start this run" and "cancel" the
moment they happen; the worker sends output and results back on the same
connection.

- **Security:** the same worker key and the same limits as (a). One more
  surface: a long-lived connection that must be authenticated once and then
  re-checked when the key is revoked (the server must drop the connection).
- **Failures:** a dropped connection is the same as missed polls, so a lease and
  heartbeat are still needed; reconnect logic, ping intervals, and reverse
  proxies that cut idle connections after their own timeout add work.
  Duplicate delivery after reconnect needs the same lease ids and offsets.
- **Idempotency:** identical to (a); push removes none of it.
- **Size:** larger than (a). It needs a WebSocket dependency on both sides,
  connection management in the server, and proxy configuration in the NAS
  guide. The project's transcripts already avoid sockets on purpose ("a slow or
  vanished browser costs the server nothing"). Its only gain over (a) with long
  polling is a start and cancel delay of milliseconds instead of about a second.
- **When it would make sense:** many workers, or the need for interactive
  sessions streamed live into the browser. Neither is asked for now. (a) can grow
  into (b) later without changing the claim, lease and report rules.

### (c) Agents stay on the NAS; only repository work moves

The worker is not built. Agents keep running as children of the server inside
the NAS container (Claude Code and Codex installed and signed in there); only
the repository and builds move, for example by mounting a share, or by running
tests on the PC through a completion-check command.

- **Security:** simplest: no worker key, no pairing. But the agents' sign-ins,
  the git credentials and the agents themselves live inside the server's
  container, next to the database; an agent can read the data file (see
  "What agents can and cannot do" in security.md).
- **Failures:** the same as today; nothing new.
- **Fit:** poor. Windows builds and tests (this project must work on Windows
  without WSL) cannot run on a Linux NAS; the owner's tools, sign-ins and git
  settings are on the PC; a NAS CPU is slow for builds; a network share as a
  git working copy is slow and fragile with many small files.
- **Size:** smallest (container setup only), but it does not meet the goal.
- **When it would make sense:** for agents that only read and write cards
  (triage, planning, coordinators) and need no build. A worker on the NAS (an
  open question) gives the same thing with the recommended design.

---

## C. Recommendation

**Build (a): the worker polls, claims with a lease and heartbeats, with long
polling when it has free slots.** Keep the local runner exactly as it is for
agents that are not placed on a worker, so nothing that works today changes.

The parts in more detail:

### Placement

An agent definition gets a `placement`: `server` (today's behaviour, the
default for every existing agent) or `worker`, and a `tool` name (`claude`,
`codex`, or a custom tool) that a worker must have. A run of a `worker` agent is
never started by the local scheduler; it stays `queued` until a worker claims it.
The existing limits still apply on the server side (agent `max_concurrent`,
contexts, area holds); the global `--max-runs` stays a limit for local runs.

### Pairing and the worker key

1. **Add worker** on the Workers page creates a pairing code (random, shown
   once, valid 10 minutes, one use, stored hashed) and shows the command:
   `aurora-worker pair https://nas.example:8787 ABCD-EFGH`.
2. `aurora-worker pair <address> <code>` sends the code, the machine name and
   the worker version. The server, in one transaction, consumes the code,
   creates the worker row and a key of the new kind `worker` bound to it, and
   writes `worker.paired`. The key is returned once.
3. The worker stores address and key in
   `%LOCALAPPDATA%\Aurora\worker\worker.toml`, written to a temporary name,
   flushed and renamed, with its access list reduced to the owner's account
   (plus SYSTEM). After that `aurora-worker run` needs no arguments. Manual
   fallback: `--server` and `--key`, or `AURORA_WORKER_SERVER` and
   `AURORA_WORKER_KEY`.
4. The worker refuses a plain `http://` server address unless it is loopback or
   `--allow-http` is given, so the key and run keys never cross the network in
   clear text.
5. **Revoke** on the page revokes the key, ends the leases of the worker's runs
   (`interrupted`) and writes `worker.revoked`.
6. The worker key is never put in an agent's environment, arguments or files;
   the environment rule (drop every `AURORA_*` variable) removes
   `AURORA_WORKER_KEY` too. Each run keeps its own temporary key as today.

### Settings and the Workers page

A new page, **Workers** (owner only), in the existing UI. For each worker: name,
online or offline (last poll within 30 seconds), last seen, current runs (with
links), detected tools with version and path (missing or broken ones marked),
and the address it last polled from. Settings per worker:

- enabled or **paused** (a paused worker claims nothing new; its current runs
  finish);
- runs at once, for the worker and per tool;
- the agents and projects it accepts;
- the working folder;
- tool path overrides and custom tools (a name and a test command);
- per-project clone address overrides.

Settings are stored on the server with a version number. Every poll answer
carries them, so a change applies within seconds. Every change writes a
`worker.settings_changed` event with the old and new values, shown in the
history. The page also lists **why runs wait**: "no online worker with codex",
"all workers with claude are busy", "worker PC paused".

### Tool detection and matching

At start and every 5 minutes the worker runs `<tool> --version` for each known
tool (`claude`, `codex`, `git`) and each custom tool, found on `PATH` (with
`PATHEXT`) and in the usual install folders (for example `%APPDATA%\npm`,
`%USERPROFILE%\.local\bin`, `%LOCALAPPDATA%\Programs`), each with a 10 second
timeout and no window. It records name, version, path and, only where the tool
has a status command that does not start an agent, whether it looks signed in;
otherwise "unknown". It never starts an agent and never reads the tools' sign-in
files. The list goes with every heartbeat.

The server offers a run only to a worker that is online, enabled, accepts the
agent and the project, reports the agent's tool as working, and has a free slot
overall and for that tool. The spec names the tool; the worker turns it into the
path it detected (or the owner's override). The server never assumes a path.

### Output adapters

The code that reads Claude's output today (`runner/usage.rs`,
`runner/provider.rs`, `runner/provider/report.rs`, `runner/limit.rs`) becomes
the **Claude adapter**, chosen by the agent's tool instead of by the command's
file name (`provider::for_command`, `spawn::is_claude`). An adapter reads
transcript lines on the server and gives cost, tokens, session reference,
progress, the `NEEDS_PERSON` line, refused actions and limit hits. A **Codex
adapter** is a separate card. A tool without an adapter still runs: the page
shows plain text and the cost stays "not reported". The same adapter is used for
local runs, so behaviour does not depend on where a run ran. Adapters are
in-process code, registered by tool name, so a later extension can add one
without touching the core.

### Starting with Windows

- `aurora-worker install` registers a Scheduled Task, "Aurora worker": trigger
  *at log on* of the current user, *run only when the user is logged on*, as
  that user, hidden, no time limit, not stopped on battery, restarted after a
  failure (every minute, up to 10 times), and starts it now.
- `aurora-worker uninstall` stops and removes the task (running runs are
  stopped and reported `canceled` first, with a prompt-free `--force` to skip
  waiting).
- `aurora-worker status` says whether the task is installed and running,
  whether the server answers, the worker name, its runs and its tools.
- Logs go to `%LOCALAPPDATA%\Aurora\worker\worker.log`, rotated by size.

**When the PC is not signed in** the worker does not run, the page shows it
offline, and runs placed on it wait `queued` (the existing
`--max-queue-wait-secs` can still cancel them); nothing is lost. A run active
when the PC restarts or signs out loses its lease and becomes `interrupted`;
the worktree stays on the PC.

**Compared with a Windows service.** A service starts before anyone signs in
and survives sign-out, but it runs as another account (Local System or a
service account): it has no user profile, so no Claude or Codex sign-in, no git
credential manager entries, no user `PATH`, and builds would write into another
profile. Signing tools in under a service account is possible but awkward and
easy to get wrong. A service makes sense for a **dedicated build machine** with
its own account set up once for it, or on Linux (the NAS) as a systemd unit or a
container. The worker program can gain `install --service` later; the protocol
does not change.

### Cards this would produce

In order; each is one session. "Server" and "worker" say which side it changes.

1. **Shared execution crate** (refactor, no behaviour change): move
   `runner/spawn.rs` (`Spec`, `prepare`), `runner/platform/*` (`spawn`,
   `Contained`, `resolve_command`, `kill_tree`), `runner/capture.rs` and the
   worktree part of `gitwork/mod.rs` (`Git::create_worktree`, `inspect`,
   `remove_worktree`) into a new crate `crates/aurora-exec`, used by the server
   runner. Tests unchanged.
2. **Workers and worker keys (server, store)**: migration with tables
   `workers`, `worker_settings` (versioned), `worker_tools`, `pairing_codes`;
   key kind `worker` in `crates/aurora-store/src/auth.rs` (`create_key`,
   `authenticate_key`, `Principal`) that can reach only `/worker/...`
   routes (checked in `crates/aurora/src/auth.rs`, `require_auth`); events
   `worker.paired`, `worker.revoked`, `worker.settings_changed`.
3. **Pairing (server + worker)**: pairing codes, `POST /api/v1/worker/pair`,
   `aurora-worker pair`, the private settings file.
4. **Placement, claim, lease and heartbeat (server)**: agent `placement` and
   `tool` (`crates/aurora-store/src/agents.rs`, `crates/aurora/src/agents.rs`);
   run columns `worker_id`, `lease_id`, `lease_until`, `cancel_requested`;
   `runs::schedule` leaves worker-placed runs queued; a claim function beside
   `runs::schedule`; `POST /worker/poll`, `/started`, `/finish`; a lease reaper
   task in `runner/mod.rs` using the interrupt transaction of
   `runs::reconcile_startup_with`; start-up (`Runner::start`,
   `runs::leftover_runs`) skips leased remote runs; `queue_view` gains
   `waiting_on: "worker"` with the reason. Crash tests: kill the server during a
   remote run; let a lease expire.
5. **Transcript streaming (server)**: `POST /worker/runs/{id}/output` appending
   through `TranscriptWriter` by offset; the adapter reads the same bytes;
   server-side `max_cost_micros` sets `cancel_requested`.
6. **Remote working copies (server + worker)**: project `repo_url` and
   per-worker overrides; the worker's clone, fetch and worktree; `WorktreeEnd`
   in the finish report; "Next step for a person" names the worker.
7. **Worker program (worker)**: new crate `crates/aurora-worker`: `run`
   (poll loop, claim, spawn through `aurora-exec`, output batching and buffering,
   timeouts, cancel, abandon, finish with retries and request ids), the local
   run folders and log. Crash tests: kill the worker mid-run; cut the network.
8. **Tool detection and matching (worker + server)**: detection loop, custom
   tools and path overrides, matching in the claim, the "why it waits" text.
9. **Output adapters (server)**: the adapter interface and the Claude adapter
   from `runner/usage.rs`, `runner/provider.rs`, `runner/provider/report.rs`,
   `runner/limit.rs`; per-tool MCP config writer (today in `spawn::prepare`).
10. **Codex adapter (server)**, after the owner answers what it must read.
11. **Workers page (server UI)**: `crates/aurora/src/pages/workers.rs` and a
    view module, the add/pair dialog, settings form, revoke, history. Needs a
    person's look.
12. **Install, uninstall, status (worker, Windows)**: the Scheduled Task, in a
    Windows-only module chosen at build time (like `crates/aurora/src/service`).
13. **Documentation**: `docs/workers.md` (setup, the page, troubleshooting),
    updates to `docs/agents.md`, `docs/security.md` (worker keys), `docs/nas.md`.

### Open questions for the owner

1. **Codex adapter.** Which signals are needed from Codex: tokens, cost (Codex
   reports tokens; a price table would be needed for cost), the `NEEDS_PERSON`
   line, usage-limit hits, resuming a session? This decides the size of card 10.
2. **A worker on the NAS too?** Recommended: not in the first version. The NAS
   keeps the local runner for agents that only work on cards; a worker in a
   second container can come later with the same program.
3. **Lease length.** 60 seconds means a PC that sleeps for a minute loses its
   runs. A longer lease (10 minutes) keeps them through short sleeps but makes a
   dead PC visible later. Which, and should it be a per-worker setting?
4. **Completion-policy checks** run on the server and cannot see a worker's
   copy. Turn them off for worker-placed runs, or run the check command on the
   worker at the end of the run and report its result?
5. **Run branches**: should the worker push a run branch with changes to the
   remote, or keep it only in its local clone for the owner to merge (today's
   rule: Aurora never pushes)?
6. **Contexts tied to a worker**: when the worker holding a context's session is
   offline, should the run wait for it, or start a fresh session elsewhere?
7. **Key file protection**: is an owner-only access list enough, or should the
   key also be encrypted with the Windows account (DPAPI)?
8. **Plain HTTP**: may a worker talk to the NAS over plain HTTP on the home
   network, or is TLS (the reverse proxy) required?
9. **Lost claim answer**: keep "never restarted" (the run becomes
   `interrupted`), or return a run that was claimed but never `started` to the
   queue?
