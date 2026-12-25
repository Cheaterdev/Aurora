# Remote workers

A **worker** is another machine that runs agents for an Aurora server. The
typical setup is the server on a NAS and a worker on your Windows PC, where
Claude Code, git, your sign-ins and your builds already are. The server keeps
the cards, the queue, the history and the settings; the worker asks it for
runs, runs them with the PC's own tools, streams the output back and reports
how each one ended.

The worker is a separate command-line program, `aurora-worker`. It has no
window or pages of its own: you manage it on the server's **Workers** page,
**Settings › Workers** (`/settings/workers`).

This page covers setup, the Workers page, how a run finds a worker, what
happens when the PC sleeps or signs out, troubleshooting and security. The
routes the worker calls are in [api.md](api.md#remote-runs).

## How it works

1. An agent is **placed on a worker** (`"placement": "worker"`) and names the
   **tool** a worker must have, for example `claude`. The server's own runner
   never starts runs of such an agent; they wait `queued`.
2. The worker polls the server (`POST /api/v1/worker/poll`). Each poll is the
   heartbeat: it lists the runs the worker holds and, when they changed, the
   tools it found. With a free slot the server holds the poll for up to 25
   seconds, so a new run starts within about a second.
3. When a queued run fits this worker, the poll's answer **claims** it: the
   run becomes `starting` under a **lease**, gets its own run key, and the
   answer carries the run's spec (program, arguments, first message, working
   copy, time limits).
4. The worker makes the working copy, starts the program, and sends its
   output to the server in batches. The run page's Output panel shows it live.
5. Every poll renews the lease of the runs it lists. When the process ends the
   worker reports `finish`; the server records the outcome exactly as for a
   run on the server, and revokes the run's key.

The worker opens every connection; the server never connects to the PC. This
works through home routers and a reverse proxy without any change.

## What you need

* An Aurora server reachable from the PC, with a **public URL**
  (`--public-url`, or `AURORA_PUBLIC_URL` in the container, or saved by the
  owner in **Settings › Network**; the flag wins when both are set). A server
  without one hands no runs to workers: the agent on the PC calls the server's
  MCP endpoint at that address directly, with its run key. Until it is set the
  Workers page warns "No public address is set. Runs are not handed to workers
  until the server has one. Set it in Settings › Network."
* Preferably HTTPS for that address (see [Security](#security)). A plain
  `http://` address on the home network works only with `--allow-http`.
* On the PC: the tools the agents use (`claude`, `git`, ...), installed and
  signed in under your own Windows account. Building the worker yourself also
  takes a Rust toolchain (see [install.md](install.md)).

## Set up a worker on a Windows PC

`https://aurora.example.com` stands for your server's address.

1. Sign in as the owner and open **Settings**, then the **Workers** tab (only
   the owner sees it). Press **Add worker**, then **Make a pairing code**.
2. In the dialog, press **Download worker (Windows)**.
3. Copy the command the dialog shows and paste it into PowerShell:

```powershell
& "$HOME\Downloads\aurora-worker.exe" setup https://aurora.example.com ABCD-EFGH
```

If the browser saved the file elsewhere, open PowerShell in that folder and
start the line with `.\aurora-worker.exe`. The program is not signed, so Windows
may warn about it. The code is shown only once, is valid for 10 minutes and
pairs one machine.

`setup` does steps 3 and 5 below in one go:

* copies the program to `%LOCALAPPDATA%\Aurora\worker\aurora-worker.exe` (beside
  the worker file, when `--config` names another);
* pairs the PC with the server;
* installs the sign-in task for that copy and starts it;
* prints what `status` prints, with the tools the worker found.

It is safe to run again. **To update the worker**, download it again and run
the same kind of command: a PC already paired with that server keeps its key
(the code is then not used, so any text does), a running worker is asked to
stop, which cancels its runs, and starts again with the new program. A revoked
worker is paired anew with the code. `setup` takes the options of `pair`, and
like `install` it exists on Windows only.

The server offers the `aurora-worker.exe` beside its own program, or the file
`AURORA_WORKER_PROGRAM` names (see [configuration.md](configuration.md)). The
NAS image and `scripts/deploy-nas.ps1` include it (see [nas.md](nas.md)). Only
the owner, signed in, can download it, and it holds no code or key.

## Set up by hand

The same in single steps, for a program you build yourself or for Linux and
macOS.

### 1. Build the program

In the repository folder:

```powershell
cargo build --release -p aurora-worker
```

This makes `target\release\aurora-worker.exe`. To offer it for download on a
server you run from the same build, keep it beside `aurora.exe`. For the steps
below copy it to a folder where it stays, for example
`C:\Tools\Aurora\aurora-worker.exe`: the Scheduled Task (step 5) starts the
program from the place `install` was run from, so moving the file later breaks
it. Check it:

```powershell
C:\Tools\Aurora\aurora-worker.exe --version
C:\Tools\Aurora\aurora-worker.exe --help
```

### 2. Make a pairing code on the server

As above: **Settings › Workers**, **Add worker**, **Make a pairing code**.

### 3. Pair

Run on the PC (with the full path to the program if its folder is not on
`PATH`), with the address and code of the dialog:

```powershell
C:\Tools\Aurora\aurora-worker.exe pair https://aurora.example.com ABCD-EFGH
```

```text
Paired with https://aurora.example.com as worker "MYPC" (id 1). The address and key are saved in C:\Users\me\AppData\Local\Aurora\worker\worker.toml.
```

The worker's name is the machine name; `--name "Build PC"` chooses another.
The address and the worker key are written to
`%LOCALAPPDATA%\Aurora\worker\worker.toml`, readable only by your account
(and SYSTEM). `--config <file>` keeps it elsewhere; then give the same
`--config` to every other command.

Options of `pair`:

| Option | Meaning |
|---|---|
| `--name <name>` | The worker's name on the server. Default: the machine name. A name already used by a worker that is not revoked is refused. |
| `--allow-http` | Permit a plain `http://` address that is not this machine. The choice is saved with that address in the worker file. |
| `--config <file>` | Where to save the worker file. |

If the server applied the pairing but its answer was lost, `pair` says so:
revoke the new worker on the Workers page and pair again with a new code.

### 4. Try it in the foreground

```powershell
C:\Tools\Aurora\aurora-worker.exe run
```

The worker logs to the console and to `worker.log` next to the worker file. On
the Workers page it shows **Online** within a few seconds, with the tools it
found. Stop it with Ctrl+C: runs still going end with it and the server marks
them `interrupted` when their leases run out.

`run` reads the address and key from the worker file. Instead, `--server` and
`--key`, or the variables `AURORA_WORKER_SERVER` and `AURORA_WORKER_KEY`, can
give them (each value is taken from the command line, else the environment,
else the file).

### 5. Start it with Windows

```powershell
C:\Tools\Aurora\aurora-worker.exe install
```

This registers the Scheduled Task **Aurora worker** and starts it now. The
task:

* starts `aurora-worker run` when you sign in, as you, and only while you are
  signed in, so the worker has your profile, your tool sign-ins, your git
  credentials and your `PATH`;
* needs no administrator rights and no password: it uses your own sign-in;
* runs hidden (through `conhost --headless`, so no console window opens);
* has no time limit, keeps running on battery, and is restarted after a
  failure every minute, up to 10 times.

`install` refuses until the worker is paired. Running it again replaces the
task's definition and leaves a running worker alone (the new definition
applies from its next start). The task is in Task Scheduler under Task
Scheduler Library; it is hidden, so turn on View, Show Hidden Tasks.

```powershell
C:\Tools\Aurora\aurora-worker.exe status
```

```text
Scheduled Task "Aurora worker": installed, running
Worker name: MYPC
Server https://aurora.example.com: answers
The worker's last poll was answered 3 s ago
Runs: none
Tools: claude (2.1.0 (Claude Code)); codex missing; git (git version 2.47.1.windows.1)
```

`status` asks the Task Scheduler about the task, checks the server's
`/health`, and reads `status.json`, which the running worker rewrites after
every poll (its runs, its tools, when the server last answered and the last
problem). A worker paired before names were saved shows "not recorded" as its
name until it is paired again.

To stop the worker for good:

```powershell
C:\Tools\Aurora\aurora-worker.exe uninstall
```

`uninstall` asks the running worker to stop by writing a file
`stop-request` into the worker folder. The worker claims nothing more, stops
each of its runs, reports them `canceled` and exits; `uninstall` waits for that
up to 2 minutes, then ends and removes the task. `uninstall --force` does not
wait: runs still going become `interrupted` on the server. Running `uninstall`
when nothing is installed only says so.

`install`, `uninstall` and `status` exist on Windows only; on Linux and macOS
they say they are not supported there. `pair` and `run` work on all three.

### 6. Place an agent on the worker

The agent form does not show placement yet; set it through the API with an
owner key (see [agents.md](agents.md#running-an-agent-on-a-worker)):

```bash
curl -s -X PATCH -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"placement": "worker", "tool": "claude"}' $AURORA/agents/1
```

From now on runs of that agent wait for a worker that has `claude`.

### 7. Give the project a clone address

A run on a worker gets its own working copy only when the project has a
**clone address** the PC can reach: the project's `repo_url`, or the worker's
own override for the project (**Clone addresses** in the worker's settings).
Set `repo_url` with the API (owner):

```bash
curl -s -X PATCH -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"repo_url": "https://github.com/me/myproject.git"}' $AURORA/projects/DEMO
```

The address must not contain a password or token: git on the PC uses the
credentials of your account (Git Credential Manager, SSH keys). The server
never sees, stores or sends a git credential.

Without a clone address, and for an agent with a fixed `work_dir` (a folder on
the PC), the run gets no working copy: it starts in the agent's `work_dir`, or
in an empty folder of its own.

**Rework and hand-ons.** A run continues the card's open change
([Continuing earlier work](agents.md#continuing-earlier-work)). The worker
takes the commit from its own clone when it made it. A commit made by the
server or another worker must be at the clone address: push the run branch
there, or have the agent do it. If the server's repository is the clone
address, the server's commits are already there. The other way round, a run on
the server needs a worker's branch brought into the project's repository, for
example with `git fetch <worker clone> <branch>:<branch>`.

## The worker folder

Everything the worker keeps is in its folder,
`%LOCALAPPDATA%\Aurora\worker` (on Linux and macOS
`$XDG_CONFIG_HOME/aurora/worker`, else `~/.config/aurora/worker`), unless the
worker's **Working folder** setting names another place for the run data:

| Path | What it is |
|---|---|
| `worker.toml` | The server address and the worker key. Written by `pair`. |
| `worker.log` | The log. At 5 MiB it is renamed to `worker.log.1` (replacing the older one). It never holds the worker key or a run key. |
| `status.json` | What `status` shows; rewritten after every poll. |
| `stop-request` | Written by `uninstall`, removed by the worker when it sees it. |
| `runs/<run id>/` | One folder per run: `output.log` (the run's whole output), and while the run is going its MCP config file (with the run key) and a marker `active`. |
| `repos/<KEY>/` | The worker's own bare clone of each project, fetched before every run. |
| `worktrees/<run id>/` | The run's working copy, on its own branch `aurora/<KEY>-<n>-run<id>`. |
| `contexts/<id>/` | The folder a context's runs start in, when the agent uses contexts. |

`worker.toml`, `worker.log`, `status.json` and `stop-request` always stay in
the worker folder; the Working folder setting moves only `runs`, `repos`,
`worktrees` and `contexts`.

**Working copies.** The rules are the server's: at the end of a run the
working copy is removed only when it has no changes; anything else is kept for
a person. The run page's "Next step for a person" names the worker and the
folder on its machine. Nothing is ever pushed: you merge the run branch from
the worker's clone, or the agent pushes if its own instructions say so.

## The Workers page

**Settings › Workers** (`/settings/workers`, owner only; `/workers` redirects
there) lists each worker. Its name opens a window, which has:

* **Online**, **Offline** or **Paused**. Online means it polled in the last 30
  seconds.
* Last seen, the address it last polled from, its version and the first
  characters of its key.
* **Runs now**, with links.
* **Tools**: each tool found, with version, path, state (Found, Missing,
  Broken), signed in and when it was checked.
* **History**: pairing, settings changes (which settings, and by whom) and
  revocation.

**Why runs wait** lists the queued runs of worker-placed agents with the reason
no worker takes them, for example `no worker has codex`, `no online worker
with claude`, `worker MYPC paused`, `no online worker with claude takes this
agent in DEMO`, `all workers with claude are busy`, or `its context's session
is on worker MYPC, which is offline`.

**Revoke** (after a confirmation) stops the worker's key at once; its active
runs end `interrupted` and their run keys are revoked. Revoked workers are
listed at the bottom. A revoked worker cannot come back: pair the machine
again with a new code.

### Settings

**Settings** opens the worker's window at **Limits**. The settings are kept on the
server with a version number; the worker picks a change up with its next poll,
and every change is in the history.

| Setting | Meaning | Default |
|---|---|---|
| Takes new runs (Overview) | Off means paused: it claims nothing new; its runs finish. | on |
| Runs at once (Limits) | Runs on the whole worker at the same time (1 to 32). | 1 |
| Runs at once per tool (Limits) | A number beside each tool. A tool without one is limited by the number above. | none |
| Lease (Limits) | How many seconds a claimed run stays this worker's without a heartbeat (30 to 86400). | 300 |
| Agents (What it runs) | Any agent placed on a worker, or only those picked. | any |
| Projects (What it runs) | Any project, or only those picked. | any |
| Use another copy (Tools) | The program to use instead of the one found, such as `C:\tools\claude.exe`. | none |
| Your own tools (Tools) | A name and the command that tests it, such as `mytool` and `mytool --version`. | none |
| Working folder (Folders) | Where the worker keeps run folders, clones, working copies and context folders. | the worker folder |
| Clone addresses (Folders) | The address this worker clones a project from, beside its key. | none |

## Tools and how a run finds a worker

**Detection.** When it starts and then every 5 minutes (and at once after the
tool settings change), the worker runs `<tool> --version` for `claude`,
`codex` and `git`, and the test command of each custom tool. It looks for each
program where **Use another copy** says, else on `PATH` (with `PATHEXT`), else in
the usual install folders: `%APPDATA%\npm`, `%USERPROFILE%\.local\bin`, and
`%LOCALAPPDATA%\Programs` with its program folders. Each check has 10 seconds,
no window and no standard input. A tool is **Found** (with the first line it
printed as its version), **Missing** or **Broken** (it was there but the check
failed). Detection never starts an agent and never opens a tool's files, so
"signed in" is always reported as unknown.

**Matching.** The server offers a run only to a worker that:

* is online, not paused and not revoked;
* accepts the agent and the project (its settings);
* reported the agent's tool as Found (a missing or broken tool counts as none);
* has a free slot overall and for that tool;

and only when the agent is below its `max_concurrent`, the run's context is
free, and no workflow or area hold keeps the run back. The oldest such run is
claimed first.

**The program.** On the worker the run starts the program from the Tool paths
setting for the agent's tool, else the program the last check found, else the
agent's `command` as written. The arguments, the first message and the MCP
config come from the server.

**Contexts.** A context's saved session exists only on the machine that made
it. After a context's run starts on a worker, the context is tied to that
worker, and its later runs wait for that worker (the reason says so when it is
offline or revoked).

**Output adapters.** How the output is read (cost, tokens, the session,
progress, the final report, limit hits) is decided on the server by the
agent's tool, the same for local and remote runs. Only Claude Code has an
adapter. Another tool, `codex` included, still runs: its output is plain
text, its cost is "not reported", it does not resume a saved session, and it
gets an MCP config file only when its arguments name `{mcp_config}`.

**Limits.** The worker enforces the agent's `timeout_seconds` and
`max_run_seconds` (the smaller of the two). The server enforces
`max_cost_micros` and the transcript size cap: it reads the streamed output,
and asks the worker to stop the run when a limit is passed.

## When the PC sleeps, signs out or loses the network

The worker runs only while you are signed in. A locked screen is still signed
in; sleep, sign-out, restart and shutdown are not.

| What happens | Result |
|---|---|
| PC not signed in | The worker does not run and shows Offline. Runs placed on it wait `queued`; nothing is lost (`--max-queue-wait-secs` on the server still cancels a run that waits too long). |
| Network gone or PC asleep, back within the lease | The run goes on. The worker kept its output in `runs/<id>/output.log` and sends the rest when the server answers again. |
| Gone longer than the lease (default 5 minutes) | The server ends the run `interrupted` with the error `worker lost`, revokes its key, comments on the card and moves it back, as after a server crash. When the worker is back, the server tells it to abandon the run: it stops the process and reports nothing more. The working copy stays. |
| Sign-out, restart or worker crash during a run | The agent's process ends with the worker (it is held in a Windows job object). On its next start the worker deletes the run's MCP file (with the run key) and keeps the working copy; the server marks the run `interrupted` when the lease runs out. |
| A person cancels a run | The worker learns it within a poll, stops the process and reports `canceled`. |
| The server restarts during a run | The run keeps going on the PC. The server leaves leased runs alone and gives each at least a full lease from its start; the worker keeps retrying and buffering output meanwhile. |
| The poll answer that claimed a run is lost | The worker never heard of the run; its lease runs out and it becomes `interrupted`. Start it again by hand. |

Nothing is restarted by itself: an `interrupted` run stays so. A longer lease
keeps runs through longer sleeps, but a PC that is really gone is noticed
later.

## Troubleshooting

Start with `aurora-worker status`, the worker's log
(`%LOCALAPPDATA%\Aurora\worker\worker.log`) and the Workers page.

| Symptom | Cause and fix |
|---|---|
| `refusing plain http:// to ...` | The address is `http://` and not this machine. Use the `https://` address, or add `--allow-http` if the network is trusted. |
| `pair`: `the server refused the pairing (HTTP 401)` | The code is unknown, used or expired. Make a new one. Five wrong codes from one address in 15 minutes give `429` for a while. |
| `pair`: `HTTP 409` | A worker that is not revoked already has the name. Use `--name`, or revoke the old one. |
| Log: `the server refused the worker key (HTTP 401 ...)` and the worker stops | The worker was revoked. Pair it again with a new code. |
| Log: `the server says: this server has no public URL ...` | Save the address in **Settings › Network** (used at once), or set `--public-url` / `AURORA_PUBLIC_URL` on the server and restart it. |
| Worker Online but runs wait | Read **Why runs wait** on the Workers page: a missing tool, a paused worker, the agent or project not accepted, or every slot busy. Check that the agent has `"placement": "worker"` and the right `tool`. |
| A tool shows Missing | It is not on `PATH` or in the usual folders for your account. Give its program under **Tool paths**. Note the task's `PATH` is the one you sign in with. |
| A tool shows Broken | Its `--version` failed or took more than 10 seconds. Run it yourself in PowerShell. |
| Run failed: `the worker could not make the working copy: ...` | The clone or fetch failed, or the base branch is missing. Clone the address yourself in PowerShell to check git's credentials. |
| Run failed: `the revision ... to continue from ... is neither in this worker's clone nor at ...` | The card's work is on another machine. Push the branch the message names to the clone address and run again, or start fresh. |
| A run waits: `... the aurora-worker on ... is too old for` | It continues earlier work, which that program cannot start from. Download the current `aurora-worker` from the Workers page and replace it, or cancel the run and start a fresh one. |
| `status`: `Not paired` | Run `pair` first; with `--config`, give the same file to `status`. |
| `status`: `installed, not running` | The task stopped (10 failed restarts, or it was ended). Look at the log, then sign out and in, or `install` again. |
| `status`: `The worker file could not be read` | `worker.toml` is damaged or not readable by you. Revoke the worker and pair again. |
| A run is `interrupted` with `worker lost` | The PC slept, signed out or lost the network for longer than the lease. Raise **Lease, in seconds** if that is normal for this PC. |

## Security

**The worker key.** Pairing creates a user for the worker and a key of the
kind `worker` bound to it. That key reaches only the routes under
`/api/v1/worker/` (poll, and the started, output and finish reports); on every
other route, MCP and the pages included, it gets `403`. With it the worker can
report only on runs it holds, under the lease it was given. Every other key,
the owner's included, gets `403` on those routes, so nobody can claim runs or
report for a worker by hand.

*What a stolen worker key can do:* poll and claim the queued runs this worker
may take. A claimed run comes with its first message (card text, comments) and
a run key, which can act in that run's project as the agent can, until the run
ends or its lease is lost. It can also send false output and false results for
runs it claimed. The Workers page shows the address each worker last polled
from; **Revoke** stops the key at once.

*What it cannot do:* read cards, transcripts or any other route, change any
settings (its own included), pair or create keys, claim for another worker,
report on a run it does not hold, or keep a run key alive after the run ends.

**The key file.** `worker.toml` is written to a temporary name whose access
list allows only your account and SYSTEM, then flushed and renamed into place.
The key is not encrypted beyond that: anyone who can act as your Windows
account, or as an administrator, can read it. If the file may have been
copied, revoke the worker on the Workers page and pair again.

**The key never reaches an agent.** Every `AURORA_*` variable of the worker,
`AURORA_WORKER_KEY` and `AURORA_WORKER_SERVER` among them, is dropped from the
agent's environment; the agent gets only its run's own key. The run key is
removed from the output before it is sent or written to `output.log`, and the
MCP file that holds it is deleted when the run ends (or, after a crash, when
the worker starts again).

**Plain HTTP.** The worker refuses a plain `http://` server address unless it
is this machine (`localhost`, a loopback address) or `--allow-http` is given;
over plain HTTP the worker key and the run keys cross the network unencrypted.
The permission is saved for that one address only.

**TLS advice.** Put the server behind HTTPS before pairing a worker over any
network you do not fully trust: a reverse proxy with a certificate (see
[nas.md](nas.md#reverse-proxy-and-tls)), with `--public-url` set to that
`https://` address so the agents on the PC reach MCP over HTTPS too. The worker
checks the certificate against the public root certificates built into the
program (Mozilla's list), not the Windows certificate store: use a certificate
from a public authority such as Let's Encrypt; a self-signed certificate or a
private authority is not accepted.

**On the PC.** The agent runs as you, with your files, tools and sign-ins, in
a job object so it can be stopped, but not sandboxed. See "What agents can and
cannot do" in [security.md](security.md#what-agents-can-and-cannot-do).

## What is not built

* **A Codex adapter.** `codex` is detected and can be an agent's tool, but its
  output is read as plain text: no cost, tokens or resumed sessions.
* **Signed-in checks.** Every tool is reported "signed in: unknown".
* **A Windows service** (a worker that runs before anyone signs in). Only the
  per-user Scheduled Task exists; `install`, `uninstall` and `status` are
  Windows only.
* **Completion-policy checks on the worker.** A project's `check_command` runs
  on the server and cannot see the worker's working copy, so where the check is
  required a remote run's move to Done is refused and a person moves the card.
* **Returning a lost claim to the queue.** A run whose claim answer was lost
  ends `interrupted`.
* **Placement on the agent form.** Set `placement` and `tool` through the API.
* **Encrypting the key file** with the Windows account (DPAPI); it is protected
  by its access list only.
