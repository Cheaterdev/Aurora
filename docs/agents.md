# Agents and the runner

An **agent** is a program Aurora starts to work on a card (an issue): a coding
assistant, a script, anything that can read standard input and call HTTP. A
**run** is one start of that program for one card. The **runner** is the part of
the server that decides when to start runs, starts them, watches them and
records what happened.

This page is for the person who registers agents. The full field lists are in
[api.md](api.md) (Agents, Runs, Agent contexts); the operating details are in
[operations.md](operations.md).

The examples use `curl` against a server on `127.0.0.1:8787` and an owner key:

```bash
AURORA=http://127.0.0.1:8787/api/v1
KEY=aur_...          # an owner's key, see "API keys" in install.md
```

In PowerShell use `curl.exe` and write the JSON bodies to files
(`-d '@agent.json'`), because PowerShell changes quotes and backslashes.

## The pieces

| Piece | What it is |
|---|---|
| agent user | A user of kind `agent`. It appears as the assignee, the author of comments, and the actor of events. |
| registry entry | The agent's settings: command, arguments, limits, allowed projects. Created by the owner. |
| key | The agent user's own API key. A run also gets a key of its own that lives as long as the run. |
| run | One start of the command for one card. It has a status, a transcript and (when reported) a cost. |
| context | A named, saved session of the agent program, kept between runs. Optional. |

## Register an agent

Only the owner registers agents. `agent.json`:

```json
{
  "name": "builder",
  "command": "D:/tools/fake_agent.exe",
  "args": ["--say", "hello from the agent", "--comment", "done by the fake agent", "--cost", "0.02"],
  "projects": ["DEMO"],
  "max_concurrent": 1,
  "create_key": true
}
```

(`fake_agent` is the test agent described at the end of this page. Use forward
slashes in JSON paths, or double every backslash.)

```bash
curl -s -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d @agent.json $AURORA/agents
```

```text
{"agent":{"id":1,"user_id":2,"name":"builder","command":"D:/tools/fake_agent.exe",
"args":["--say","hello from the agent","--comment","done by the fake agent","--cost","0.02"],
"enabled":true,"max_concurrent":1,"timeout_seconds":3600,"projects":["DEMO"],...},
"key":"aur_82d8...","key_info":{...}}
```

(Shortened. `key` is shown once; store it. `create_key` is optional: you can make
a key later with `POST /api/v1/keys` and `user_id`.)

| Field | Meaning | Default |
|---|---|---|
| `name` | The agent user's name. Unique. Used for `@name` mentions. | required |
| `command` | The program to start (1 to 500 characters). No shell is used, so quoting is not interpreted. | required |
| `args` | Arguments, at most 50. `{issue}`, `{run_id}`, `{prompt}` and `{mcp_config}` are replaced, and an argument that is exactly `{workdir}` (see below). | none |
| `projects` | Project keys the agent may use. **An empty list means no project at all.** | none |
| `on_assign`, `on_mention` | Start a run when a card is assigned to the agent, or a comment mentions it. | both on |
| `enabled` | A disabled agent starts nothing, and its keys get `403` except on `GET /auth/me`. | on |
| `max_concurrent` | Runs of this agent at once, 1 to 16. | 1 |
| `timeout_seconds` | A run that takes longer fails. 60 to 86400. | 3600 |
| `max_run_seconds`, `max_cost_micros` | Budget limits (see Budgets). | none |
| `work_dir` | An absolute folder the agent always starts in. Gives up the per-run working copy. | none |
| `model`, `description`, `instructions` | Text for people; `instructions` replaces the built-in first message (see below). | empty |
| `context_mode` | `multi` (named contexts) or `single` (one lasting context). | `multi` |
| `manage_contexts`, `manage_automations`, `manage_workflows` | Let the agent's own key change its contexts, or the automation rules or [agent workflows](workflows.md) of its projects. | off |
| `role` | `worker` or `coordinator`. Set by the owner; it grants nothing the other settings do not. (A `worker` role has nothing to do with remote workers.) | `worker` |
| `placement` | `server` (this server starts the runs) or `worker` (a remote worker claims them; see below). | `server` |
| `tool` | The tool the agent's program is: `claude`, `codex` or a custom tool's name (1 to 40 characters of `A-Z a-z 0-9 . _ -`). Required with `placement: worker`. It also chooses how the output is read. | none |

An agent can also be the model of the project's coordinator, which uses its
program and model for single calls that can only reply; see [the coordinator's
model](api.md#the-coordinators-model).

A project can pin one of its documents as its **coordinator notes** (`PUT
/projects/{key}/notes`, owners only; see [api.md](api.md)). Archiving that
document unpins it. A run of an agent with role `coordinator` that is
registered for the project starts with the notes, then a generated **Handoffs**
list (the last agent comment on each card in a completed column, newest 20,
each with a link to the comment) and a **Board state** section (cards per state
type, and the open cards that need a person: labelled `decision` or waiting for
confirmation). These come from the built-in message, or from the variables
listed under "The first message" in a custom template. A worker, and an agent
not registered for the project, gets none of it. The pin, its Edit link and the
controls to pin and unpin are under **Project settings › Coordinator notes**;
the role is **Sort** in the agent team's window, under Overview.

On the pages an agent is an **agent team**, and everything in the table above is
in its window (**Settings › Teams**). The old addresses `/agents`, `/agents/{id}`
and `/agents/{id}/contexts...` lead there.

A registered agent is **restricted**: its key can use only the projects in
`projects`, cannot create projects, cannot read the consumers or webhook
endpoints, cannot read transcripts and cannot start runs. See
[security.md](security.md).

### Registering a real coding assistant

Aurora passes the first message on standard input. For the Claude Code command
line the arguments below make it read standard input and print JSON lines
(needed for contexts and cost). For a command named `claude` the runner also
writes a file that points the program at Aurora's MCP endpoint with the run's
key, and adds `--mcp-config <that file>` itself:

To edit files, use Aurora's tools and commit without asking, `args` are these,
one per line (the defaults of a new agent team):

```text
-p
--output-format
stream-json
--verbose
--permission-mode
acceptEdits
--strict-mcp-config
--allowedTools
mcp__aurora
Bash(git add *)
Bash(git commit *)
```

`-p` is print mode. A run has nobody to answer a permission question, so without
`--permission-mode acceptEdits` the program cannot edit files, and without
`--allowedTools mcp__aurora` it cannot use Aurora's tools, and without the two git
patterns it cannot commit. Running other commands needs its own `Bash(...)`
patterns (see below).

```json
{
  "name": "claude-builder",
  "command": "claude",
  "args": ["-p", "--output-format", "stream-json", "--verbose",
    "--permission-mode", "acceptEdits", "--strict-mcp-config",
    "--allowedTools", "mcp__aurora", "Bash(git add *)", "Bash(git commit *)"],
  "projects": ["DEMO"],
  "max_run_seconds": 3600
}
```

Such a run needs no key or `claude mcp add` of yours: Aurora gives it both.

**The Instructions field replaces the card's text.** When it is not empty it is
the whole first message in place of the built-in one, so the program gets the
card only if your text includes it, for example with `{{issue.key}}`,
`{{issue.title}}` and `{{issue.description}}` (see "The first message").

#### Claude Code settings in the team window

When the command is named `claude`, the team window offers settings instead of a
plain argument box (under Rights, Base session and Engine). They only write
`args`: the API and the stored data are the same as for any other program, which
keeps the plain box. Engine, under **More**, shows the resulting command line.
The flags were checked against the `--help` of version 2.1.337.

| Setting | Arguments | New agent |
|---|---|---|
| (always) | `-p --output-format stream-json --verbose` | on |
| Edit files without asking | `--permission-mode acceptEdits` | on |
| Use Aurora's tools without asking | `--allowedTools mcp__aurora` | on |
| Use only Aurora's tool connection | `--strict-mcp-config` | on |
| Commit its work | `--allowedTools "Bash(git add *)" "Bash(git commit *)"` | on |
| Run commands, with one pattern per line | `--allowedTools "Bash(<pattern>)"` | off |
| Extra folders | `--add-dir <folder>...` | none |
| Pass the Model field | `--model <model>` | on |
| Keep one session between runs | the default context (below), and `--add-dir {workdir}` | off |
| Extra arguments | as written, placed before the others | none |

There is no setting that skips all permission checks.

**Commit its work** allows no push. `git commit` runs the repository's hooks, so
in a repository whose hooks are files the agent may edit, committing can run
what the agent wrote; turn the setting off there. Agents registered earlier keep
their arguments: tick the setting (or add the two patterns) to let them commit.

- **Existing agents** are read into the settings only where a flag and its values
  mean exactly what a setting means; everything else stays in the extra
  arguments. Saving without changing these settings (or the command) leaves
  `args` untouched. Changing one rewrites `args` in the order above, which also
  adds the fixed flags if they were missing.
- **Keep one session** sets the default context `main`; clearing it removes the
  default context, but context rules (set through the API) still apply. The session grows with every
  run, so each run costs more. The form still passes `--add-dir {workdir}`; a
  run with a working copy starts in it, so the argument changes nothing there.
- **Instructions** that are not empty replace the built-in first message; the
  form says so. Preview the message in the team window, under Instructions.

Not run on the reference machine: it needs the `claude` program and a model
account, and a run costs money. Check the arguments against the program's own
`--help` for your version.

### Running an agent on a worker

An agent can run on another machine, a **worker** (for example your PC while
the server is on a NAS). Setting up the worker program is described in
[workers.md](workers.md). To place an agent there (owner only), set **Runs on**
and **Tool a worker must have** in the team window under Engine, or:

```bash
curl -s -X PATCH -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"placement": "worker", "tool": "claude"}' $AURORA/agents/1
```

* This server's runner then never starts the agent's runs: they wait `queued`
  until a worker that is online, accepts the agent and the project, reported
  the tool as found and has a free slot claims one. The global `--max-runs`
  limit does not count them; `max_concurrent`, contexts and area holds still
  apply. The Workers page says why a run waits.
* On the worker the program is the worker's own path for the tool (set on the
  Workers page, or found by its tool check), else `command` as written.
  `args`, the first message, the time limits and the MCP config come from
  here, as for a run on the server. A `work_dir` is a folder on the worker.
* The run's working copy is made on the worker from the project's clone
  address (`repo_url`, set with `PATCH /projects/{key}`, or the worker's own
  override), not from `repo_path`. It continues the card's
  [earlier work](#continuing-earlier-work) like a run here.
* `placement: server` with a `tool` runs on the server as before; the tool
  only chooses how the output is read. Without a tool, a command named
  `claude` is read as Claude Code's, as before.

**Output and tools.** How cost, tokens, sessions, progress, the final report
and limit hits are read depends on the agent's tool, and is the same wherever
the run ran. Only `claude` has this support. Any other tool, `codex` included,
runs with its output as plain text: no cost, no resumed sessions, and an MCP
config file only when its arguments name `{mcp_config}`. The plain-text
signals (the `NEEDS_PERSON` line, a verdict, item marks, a limit line) are read
for every tool.

## What starts a run

| Trigger (`reason`) | When |
|---|---|
| `assigned` | A card is assigned to the agent's user, and the agent has `on_assign`. |
| `mentioned` | A comment contains `@name`, and the agent has `on_mention`. |
| `manual` | The owner starts one: `POST /api/v1/agents/{id}/runs` or the button in the agent team's window. |
| `schedule` | An automation rule starts it (see [automations.md](automations.md)). |

A run starts only if the agent is enabled and the card's project is in its
`projects`. A card has at most one active run (`queued`, `starting` or
`running`); a trigger that arrives meanwhile is dropped. Runs are never
replayed from old events: the runner starts at the newest event the first time
the server runs.

### Asking a team why

When a **person** mentions a team, or replies to what it wrote, the team is only
asked a question. The reply needs no mention: it goes to the team that last
wrote in the thread, if that team worked on the card or was asked before.

A team that worked on the card answers from its thread on it. A team that did
not is **summoned**: it starts from its base, reads the card, the handoffs and
the change, and its answer says it did not do the work. It gives its opinion.
Only a team with the right to create cards (`creates_tasks`, see
[api.md](api.md#planning-in-a-chat)) may also propose tasks
with lines of the form `PROPOSE: title | what and why | how to tell it is done`
(a coordinator: `PROPOSE for <team>: ...`). All three parts are needed; a line
without them, or naming a team that cannot take a card, makes no task and the
answer says so. Aurora makes at most five of them into backlog tasks of the
team, tagged with its area if it owns exactly one, each waiting for the card it
came from. Creating them starts no run, and no workflow reacts to the new task
or to that link: a person decides what becomes of them.

A workflow asks a team the same way with an
[`ask_team` block](workflows.md#asking-a-team).

A **team does not call a team**: a mention in a comment an agent wrote starts
nothing, unless a workflow wrote it, in an action or from one of its runs. To
hand work on otherwise, assign the card.

The run that answers changes nothing:

- its key only reads, it gets no working copy and never the agent's
  `work_dir`, and Claude Code is started with `Edit`, `Write`, `NotebookEdit`,
  `Bash` and `PowerShell` disallowed (another program gets no such arguments);
- it is not the card's active run, and waits only for a free slot and for the
  same team's other run on the card;
- no hold, gate or workflow applies to it, and it is not restarted;
- Aurora posts what the program said last as a reply in the question's thread.
  Names in that reply mention nobody.

So to have such a team **work** again, move or assign the card, or start a run;
a mention no longer does it.

```bash
curl -s -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -H "Idempotency-Key: demo-run-0001" \
  -d '{"issue":"DEMO-5"}' $AURORA/agents/1/runs
```

```text
{"id":2,"agent_id":1,"agent":"builder","project":"DEMO","issue":"DEMO-5",
"reason":"manual","status":"starting",...}
```

The request id (`Idempotency-Key`) makes a repeat safe: no second process starts.

## Runs of a workflow

An [agent workflow](workflows.md) can start agents by itself. The links of its
nodes act only when the server is started with `AURORA_WORKFLOW_ENGINE=1`; its
[action blocks](workflows.md#action-blocks) run either way, so by default only a
block starts a run.

- A run a workflow node started may do only what the node's `rights` and `scope`
  allow, on top of the agent's own permissions. A node without `rights` may only
  read. A refused call is `403`. Runs it sets off itself, and runs automations
  start in answer to it, keep the same limits (see [Rights and
  scope](workflows.md#rights-and-scope)).
- The node's `message` is the first-message variable `workflow.message`; a run
  reports where it came from as `workflow_step`.
- Budgets and round limits of the workflow stop its links, not hand-ons between
  agents (see [Limits](workflows.md#limits)).
- An agent with `manage_workflows` may pause a workflow of its projects, and may
  resume only a pause an agent made. It may not turn a workflow on, cancel runs
  with a pause, or answer for a person (confirm, reject, dismiss, accept a plan).
  In a node's run the node needs that right too.
- Some nodes are asked for a fixed last line: the [plan
  validator](workflows.md#the-validator) and a [batching
  node](workflows.md#batching).
- What is not done or not tested is under [Known
  gaps](workflows.md#known-gaps).

## The process a run starts

The command is started as a plain child process, with no console window. On
Windows it is looked up on `PATH` with `PATHEXT` (`.exe`, `.cmd`, `.bat`).

| Part | Value |
|---|---|
| Standard input | The first message, then end of file. If an argument contains `{prompt}`, the message goes there instead. |
| Arguments | `{issue}` is `DEMO-5`, `{run_id}` the run's number, `{mcp_config}` the path of a JSON file with the MCP address and the run's key. An argument that is exactly `{workdir}` is the working copy (`AURORA_WORKDIR`). |
| `AURORA_URL` | The server's address (`--public-url` if set). |
| `AURORA_MCP_URL` | The MCP endpoint, `AURORA_URL` plus `/mcp`. |
| `AURORA_API_KEY` | A write key made for this run. Revoked when the run ends. |
| `AURORA_RUN_ID`, `AURORA_ISSUE`, `AURORA_PROJECT`, `AURORA_TRIGGER` | The run, the card (`DEMO-5`), the project key, and the reason. |
| `AURORA_WORKDIR` | The folder the process starts in. |
| `AURORA_BRANCH` | The git branch of the working copy, when there is one. |

The working folder is, in this order: a **git worktree** of its own when the
project has a `repo_path` (set by the owner, see api.md) and the agent has no
`work_dir`; the agent's `work_dir`; or an empty folder `runs/<id>/work` next to
the database. A worktree is a new branch `aurora/DEMO-5-run2` made from the
project's base branch, so two agents never write to the same files. When the
run ends the worktree is removed if nothing changed, and kept (with its branch)
if something did: Aurora never deletes work. A run that ends with new commits
adds a revision to the task's change (the Changes tab of the task, see
[version-control.md](version-control.md)). Details: "Working copies" in
[operations.md](operations.md).

Everything the process prints is stored as the run's **transcript**, one JSON
line per piece, in `transcripts/<run id>.log` beside the database. The run's own
key is replaced by `[key]` in it. The transcript can still contain secrets the
agent printed: see [security.md](security.md).

A run ends as `succeeded` (exit code 0), `failed` (another exit code, a timeout,
a command that cannot start), `canceled` (a person, a budget or a usage limit)
or `interrupted` (the server stopped or crashed while it was active).

## The first message

Aurora makes revisions from commits only, so for a run with a branch of its own
the built-in message asks the agent to commit there and never to push; a run
without one is told not to commit. Aurora does not commit for the agent: it
could not tell the task's files from scraps and build output. A template of your
own should ask for the commit too. What a successful run leaves uncommitted is
listed in the inbox under "Needs a person", also when the card is already
completed, until a person comments on the card, a newer run starts, or the card
is archived or canceled. The files stay in the run's kept working copy.

The first message is made from a template, so an agent starts with the card,
why it was started, the recent comments, the open blockers and the project's
rules. The template that applies is the first of: the agent's override for the
project and issue type, its override for the project, its `instructions`, the
built-in text. The language has `{{variable}}`, `{{#if}}`, `{{#each}}` and
comments, nothing else; a value is inserted as it is and never read again as a
template. Every variable is in api.md (Prompt templates) and in
`GET /api/v1/prompt/variables`.

Variables you will use most:

| Variable | Value |
|---|---|
| `issue.key`, `issue.title`, `issue.description` | The card. |
| `issue.column`, `issue.state_type` | Where it is. |
| `comments` | The last 30 comments (`author`, `body`, `is_trigger`). |
| `blockers` | Open blockers (`key`, `title`). |
| `standing` | What holds for every run of a session: the context's area, the other contexts, the project rules and how to work. A resumed session gets it again only when it changed. |
| `project.rules` | The project's rules text. |
| `project.readiness_checks` | The intake gate's checks for the card, one per line. |
| `removal.facts` | The open removal request of the card and what is linked to it; empty without one. |
| `coordinator`, `project.notes` | Coordinator runs only: the pinned notes (at most 32 KiB; a longer text ends with a marker and the document link). |
| `handoffs`, `board.counts`, `board.needs_person` | Coordinator runs only: the last agent comment on each finished card (newest 20), the cards per state type, and the open cards that need a person. |
| `trigger`, `trigger.comment`, `trigger.actor`, `trigger.workflow` | Why the run started. A run a workflow started has `trigger` `manual`, `trigger.manual` false and the step in `trigger.workflow`. |
| `workdir`, `run.branch` | The working copy. |
| `artifacts.enabled` | True while artifacts are on (the default): the built-in text then tells the agent it may hand in a screenshot, report or build with the MCP tool `attach_artifact` (a path inside the working copy, or base64). The run, agent and commit are recorded by the server. |
| `context.name`, `context.resumed`, `context.instructions` | The context (see below). |
| `validation.policy`, `validation.now`, `validation.completion`, `validation.postponed` | The checks of the task under the validation policy. The message says which to run now and which are postponed, and to which trigger; a template that uses none of these variables gets that section after it. Without a policy the message has nothing about checks. |
| `workflow.message` | The message of the [workflow](workflows.md) node that started the run. For an idea's planner it is followed by the idea, its discovery report or the request to record one first, and how to answer (see "Planning ideas" in workflows.md). |

Save an override for a project and look at the result before any run uses it:

```bash
curl -s -X PUT -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"project":"DEMO","body":"Task {{issue.key}}: {{issue.title}}\n{{#if blockers}}Blocked by:\n{{#each blockers}}- {{this.key}}\n{{/each}}{{/if}}Reason: {{trigger}}.\n"}' \
  $AURORA/agents/1/templates

curl -s -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"project":"DEMO","number":7}' $AURORA/agents/1/prompt-preview
```

```text
{"text":"Task DEMO-7: limit card\nBlocked by:\n- DEMO-8\nReason: manual.\n",
"chars":61,"template_source":"project","template_id":1,"truncated":false,
"variables_used":["blockers","issue.key","issue.title","trigger"]}
```

A mistake is refused with its place: `unknown variable issue.titel ... (line 1,
column 1)`. The message a run was sent is stored with the run (`message`, visible
to the owner only), so editing a template later never changes history.

## Limits and the queue

At most `--max-runs` runs (default 4) are active at once, all agents together,
and at most the agent's `max_concurrent`. A run over a limit is created
`queued`. It has no process, key or working copy yet; its first message is made
when it starts. Queued runs start oldest first, and survive a restart.

```bash
curl -s -H "Authorization: Bearer $KEY" $AURORA/queue
```

```text
{"limit":4,"queue_full_drops":0,"running":1,
 "queued":[{"agent":"slow","agent_id":2,"issue":"DEMO-6","position":1,
 "project":"DEMO","queued_at":1795597793642,"reason":"agent at its limit",
 "run_id":3,"waiting_on":"agent"}]}
```

`waiting_on` is `agent` (the agent is at `max_concurrent`), `global` (the server
limit), `context` (another run of the same context is going), `area` (the
task touches the same code as a run that is going; see below), `blocked` or
`cycle` (the project starts only cards of its open cycle; see
[The cycle hold](gates.md#the-cycle-hold)).

### Blocked tasks wait

Assigning a task that another one blocks starts no run yet: the run waits in
the queue with the reason `blocked by DEMO-n` and starts by itself when the
last blocker is in a completed column and, where the project allows
integration, its change is integrated. A canceled blocker keeps it waiting. A
person can start it sooner with "Run anyway"; a mention is answered at once.
See [The blocker hold](gates.md#the-blocker-hold).

### Tasks that touch different code run together

A task can list the areas it touches (`PUT
/api/v1/projects/{key}/issues/{number}/areas`, or the Areas box on the issue
page): folders or files of the repository, or a named area such as `@store`,
which stands for the paths of the [project context](#project-contexts) named
`store`. A
run waits in the queue, with the reason `touches the same code as DEMO-n`, while
a run of another task in the same repository has an overlapping area; a person
can release it with "Run anyway" (`POST /api/v1/runs/{id}/override-hold`). A
task with no areas is never held and never holds another one. A task in a
[project context](#project-contexts) with paths touches those too. When a run ends
with changes, the files it changed are compared with the declared areas and a
mismatch is shown on the issue (and, for a task with no areas, the folders of
the changed files are offered to declare). The issue and the run page then show
"Next step for a person": the branch of the kept working copy and the
`git switch` and `git merge --no-ff` commands to bring it in. Where integration
is allowed and the task has a change, they point to its Changes tab instead,
except for a run on a worker, which keeps its commands. Two working copies
can still conflict when they are merged. Aurora never merges by itself: a person
runs those commands, or, where the owner has turned on "allow integration", a
person or a coordinator agent integrates the task's change from its Changes tab,
the API or the MCP tool `integrate_change`, and conflicts are reported without
changing anything (see [version-control.md](version-control.md)). Agents with an
MCP key use `get_issue_areas` and `set_issue_areas`.

A coordinator (an agent with a single context) sees which open tasks could run
in parallel and which must wait in its first message (`parallel.can_run`,
`parallel.must_wait`, `parallel.undeclared`; `GET /projects/{key}/parallel`
gives the same lists).

Cancel a run, queued or active, with `POST /api/v1/runs/{id}/cancel`. A queued
run is canceled at once; an active one has its whole process tree stopped.

An agent may have at most 20 queued runs (`--max-queued-per-agent`); more
triggers are dropped and counted in `queue_full_drops`. A queued run can be
canceled automatically after `--max-queue-wait-secs`. Runs waiting for
blockers are not counted by either.

## Budgets, usage and limit hits

Every run records `duration_ms`. If the agent prints JSON lines with
`"type": "result"` or a `total_cost_usd`, the run also records `cost_micros` and
token counts. An agent that reports nothing leaves them `null`, which means "not
reported", never zero.

```bash
curl -s -H "Authorization: Bearer $KEY" "$AURORA/usage"
```

```text
{"from":"2026-10-27","to":"2026-11-25","total":{"runs":1,"runs_with_cost":1,
"cost_micros":20000,"duration_ms":38,"limit_hits":0,...},"by_project":[...],
"by_agent":[...],"by_day":[...]}
```

Two limits per agent stop a run: `max_run_seconds` always works; `max_cost_micros`
works only if the agent reports its cost while it runs. A stopped run ends
`canceled` with `budget_stop` set:

```text
"status":"canceled","error":"stopped by budget limit: the run took longer than 2 s",
"budget_stop":"duration"
```

**Usage limit hits.** If a run fails and its last 30 lines of output say the
model provider's usage limit was reached, the run ends `canceled` (not `failed`),
with `limit_hit: true` and, when the provider gave one, `limit_reset_at`. A
`run.limit_hit` event is written, which an automation can use to stop giving
work to that agent until the reset time.

```text
"status":"canceled","error":"usage limit reached; the provider did not say when it resets",
"limit_hit":true,"limit_reset_at":null
```

**Restart after a usage limit.** Unless the agent's `auto_restart` is off (a
setting of the agent; default on), a limit hit queues one new run of the same
agent, card and context in the same transaction that records the hit. It
carries `restart_of` (the limited run), `restart_attempt` (1 for the first) and
`not_before`: the reset time plus one minute, or, when the provider gave no
reset time, now plus a wait (default one hour,
`AURORA_LIMIT_RETRY_WAIT_SECS`, 60 to 86400), tried at most
`AURORA_LIMIT_RETRIES` times in a row (default 3, 0 to 20). After the last
try, or when none is made, the usual `limit_reached` notification tells a
person; while a restart is waiting it does not. Reset times that keep
repeating stop after 10 restarts in a row.

The waiting run is an ordinary queued run, so it survives a server restart and
there is never more than one per limited run. The card and the run page show
"waiting until <time>" with **Cancel** and **Start now** (`POST
/api/v1/runs/{id}/start-now`). It starts only when its time has come and the
usual gates, budgets and limits allow. It is canceled instead (reason on the
run) when the card was completed or archived, the card is no longer assigned
to the agent (for a run the assignment started), the agent or its context was
disabled or archived, or another run of the card came after the limited one.
Until the reset, the agent's other queued runs are not started either, so they
do not hit the same limit; they start once it has passed.

Lowering a limit never stops a run that is already going.

## How a run ends

Every finished run has one `outcome`: `success`, `failed`, `interrupted`,
`canceled`, `stopped_by_budget`, `needs_person` or `limit_reached`, with a
short `outcome_reason` and the evidence in `outcome_detail` (fields and the
matching of rules: "Run outcomes" in [api.md](api.md),
[automations.md](automations.md)).

**Asking for a person.** An agent asks with the MCP tool `ask_person`: one
question and ready answers, up to three to pick one of, or with `multiple` up to
six of which several may be picked. A tool that does not call it ends with a
line `NEEDS_PERSON: <one sentence>`, which the ready answers may follow, one per
line:

```
NEEDS_PERSON: Which colours should the theme have?
- [ ] Blue
- [ ] Green
```

`- text` is pick one, `- [ ] text` pick several. With too many answers, or one
over 80 characters, the question is asked without them and the lines stay in the
shown text. The line and its answers count only at the end of the final answer
(a result statement may follow): of the `result` text when the program streams
JSON, of the standard output otherwise. The built-in first message names both
ways and asks for ready answers; a template of your own should too.

Either way the card shows one open question, the same one as the inbox item: the
text, the answers as buttons or tick boxes, a field for another answer and
Dismiss. Ticked answers and typed text are sent together. An answer stays as a
comment with the question quoted above it, the ticked answers listed, and starts
the team again. A name inside a ready answer mentions nobody. The block shows
the card's newest run only, so a later run that asks nothing removes it.

**Marks are not shown as text.** Where an agent's comment, chat message or run
session is shown, the lines Aurora reads as marks are left out:
`NEEDS_PERSON:`, `FINISHED`, `NOT_FINISHED:`, `PLAN_OK`, `NEEDS_REPLAN:` and
`ITEM <n>: DONE|FAILED`, and in a run session also `PROPOSE…:`. All but the
question leave a small badge with what they said. A line is left out only where
it would be read, so the same words inside other text stay. The stored text and
transcript keep every line, and the API returns them unchanged.

**Refused actions.** The `permission_denials` list of a Claude `stream-json`
result line is recorded as tool and short target (a command's program, a file's
name, an address's host), at most 20.

A run that exits with code 0 and either of these is `needs_person`.

**The repository.** For a run with a working copy, `outcome_detail.repo` says
where it started, whether the head moved, the commits made and what is still
uncommitted. A `success` with uncommitted changes stays `success`, has
`uncommitted: true`, is shown as "Finished with uncommitted changes" and waits
in the inbox (see "The first message").

**Notifications.** A run that ends `needs_person`, `limit_reached`, `failed`,
`interrupted` or `stopped_by_budget` notifies every owner and member (the
**Notifications** page). A card whose newest run failed, was interrupted or was
stopped by a budget also waits in the [inbox](inbox.md#item-kinds).

## Continuing earlier work

A run of a card whose change is still open (`open` or `published`) goes on from
the newest revision of that change, whatever the run that made it came to, so
rework after "request changes" builds on what was reviewed and the new revision
holds the earlier ones.

A run that is stopped halfway (it ran out of time, its process failed, the
server stopped, its budget or the model provider's usage limit was reached)
also leaves its working copy kept, with commits and uncommitted files. The next
run of the card takes over that state.

- The new run gets a **working copy of its own** on its own new branch: at the
  revision, or at the head of the stopped run's copy with that copy's
  uncommitted and new files carried over. Earlier copies and branches are only
  read, never changed or removed.
- The recorded base of the new run is the earlier run's base, so its changes
  show everything done on the card so far.
- The first message ends with a paragraph saying what the run continues from.
  The run page shows "Continues: the work of run N". A message a person wrote is
  sent as written, without the paragraph.
- A stopped run's copy is used when it is the card's **latest run that
  started**, ended `failed`, `interrupted` or canceled by a usage limit or a
  budget (not `success` and not a cancel by a person), left a kept copy with
  changes in the same repository, ran on this server and, where the card has an
  open change, was itself built on its newest revision. Otherwise the run starts
  from that revision; uncommitted files stay in the copy that holds them. A card
  with neither starts from the base branch.
- If the stopped copy is gone or cannot be read, or its uncommitted changes are
  larger than 64 MiB, the run starts from the revision, or from the base branch
  when there is none. The first message and the run page say so.
- **Runs on workers.** A run on a worker starts from the same revision, with the
  same first message. Only commits travel between machines: uncommitted files
  stay on the machine that holds them, also when the next run is on the same
  worker, and the first message says which run left them.
- **A commit made on another machine** has to be fetched. A worker looks in its
  own clone, then at the project's clone address. This server looks in the
  project's repository. Aurora never pushes, so bring the run branch there
  yourself (or have the agent push it). If the commit cannot be had, the run
  fails and says where it is; it does not start from the base branch.
- An `aurora-worker` too old to start at a revision is not given such a run: it
  stays queued, and the queue says to update the worker.
- **Start fresh.** `POST /api/v1/agents/{id}/runs` takes `"fresh": true`, and the
  start form has "Start fresh from the base branch". A run that names a
  `base_branch` also starts fresh. Automatic runs (assignment, mention, restart
  after a usage limit) continue.
- **Integration keeps earlier work.** A revision whose history does not hold the
  change's earlier revisions (after a fresh start or a rebase)
  is not integrated: the attempt is `failed` and names them. Run the card again
  and have the agent merge them (`git merge`), or record that they are left out
  on purpose (`git merge -s ours`), then integrate the new revision. Resolve
  conflicts with the base branch by merging, not rebasing.

## Project contexts

A **project context** (also called an area) is a part of one project, such as UI
or Packaging: instructions, folders and a path limit. On the pages it is what a
team holds in a project:

- **Settings › Teams**, the team's window, **Projects**: add a project to the
  team, then edit that project's instructions, folders and path limit, approve
  instructions the team wrote, read earlier versions, or remove the project.
- **Project settings › Teams** (`/p/{key}/settings/teams`): who holds what, the
  areas no team holds (give one to a team, or archive it) and the shared paths.

There is no separate contexts page. The old addresses
`/p/{key}/settings/contexts...`, `/p/{key}/contexts` and `/p/{key}/areas` lead to
Project settings › Teams; the address of one context leads the owner to the
window of the team that holds it.

A context's name, its one-line `owns`, the agents linked to it and their model
and effort, and restoring an archived context are set through the API only
([api.md](api.md#get-apiv1projectskeycontexts)).

Choose a **Context** when creating or editing an issue. The assignee picker
shows which agents will use that context. You can still select another agent
with access to the project. That run uses the agent's defaults and skips the
project context. The issue keeps its tag when reassigned. The Board can filter
by that tag, and run details show the context and overrides that were applied.

Each agent link keeps its own resumable session where the runner supports it.
Changing a context or its overrides starts a fresh session for future runs.
Queued runs keep the instructions and overrides selected when they were created.

The owner can also give a context **paths**, one per line, written like a task's
areas. Every task in the context touches them in addition to its own areas: they
hold overlapping runs, are compared with the changed files and choose tests in
the validation policy. The task page marks which come from the context. A run
keeps the list it was created with, so editing a context's paths affects later
runs only. An archived context adds no paths.

A context with paths is also the named area `@name`, when its name is letters,
digits and `- _ . :`. Areas that reference it, on tasks or in workflows,
use its current paths, also after it is archived. A project's earlier named areas
became contexts of the same name; where one already existed, the area's paths
were added to it.

### Limiting changes to a context's paths

With **Limit changes to these paths** on, a run in the context reads everything
but may change only the context's paths and the project's **shared paths**
(edited by the owner under Project settings › Teams). The switch is on for a new context and
off for contexts that existed before it. The task's own areas do not extend the
limit. The run keeps the limit it was created with, and its first message
states it.

When the run ends, its changed files are compared as areas are (by whole path
components, case included; a rename counts at both its old and new path). A file
outside, or a list of more than 500 files, which cannot be checked, means the
revision cannot be approved or integrated. Later revisions of the same change
carry the files too, because integrating them brings the earlier work along.
The run page, the Changes tab and the inbox name the files.

The owner can allow one revision, giving a reason; both are recorded on the
task. A newer revision needs a new decision. An agent cannot allow it, and
cannot move a task out of a context that limits it.

### Work that belongs to another context

The first message of a run on a task with a context lists the project's other
contexts and tells the agent to ask for changes that belong to one of them with
`create_follow_up` (see [mcp.md](mcp.md)). The new task sits in that context,
unassigned, and blocks the task that asked. That task shows what it waits on;
once the blockers are completed or canceled it says it can be started. Nothing
starts it by itself.

`POST /api/v1/projects/{key}/contexts/import` copies approved instructions
from an agent context into a project context. Old sessions and run history stay
attached to their original records. After the first project context is created,
runs in that project use the issue tag and agent link to select a context. A context
that only lists paths, with no instructions or linked agents, does not switch
this on.

## Chats on a card

A person can talk with a team from a card's window: **Ask a team**, or **Start
planning** on a card that is still an idea. The chat is separate from the
comments and is kept, so it can be closed and continued later. A team only
reads and answers, and what it decides or thinks it posts to the card's
comments. Each message is a run of the team, so it counts toward its limits and
costs.

**The planner** also adds the card's subtasks from its chat, and can change and
link them, but nothing outside the card. Under an idea card nothing starts.
Aurora makes the team `planner` at the first **Start planning**. It is the only
team that creates cards until the owner gives another the right: Settings ›
Teams, the team, Rights, **Create and propose tasks**. The same switch takes it
away ([api.md](api.md#planning-in-a-chat)).

Opening the planning of a new idea (in an idea column, without subtasks and not
yet planned in a chat) sends the first message itself and starts the planner.
Opening a chat again starts nothing. If it could not start, the chat shows
**Start planning**. Once the card has subtasks, no run that would work on it
starts, so a workflow's planning step does not plan it a second time.

When the planner's program is not found (or, for a team on a connected computer,
no computer has its tool), its chat says **No AI tool chosen**. The owner picks
one there and presses **Use it**; this changes the planner team's program, model
and place, and starts the planning of a new idea. Offered are the tools found on the server's `PATH` and on connected
computers. Today only Claude Code is offered. Whether it is signed in is not
checked.

The owner can give a team **chat rules** (Settings › Teams, the team, Chats):
text added to the first message of every chat with it, for example what to ask
before deciding. Protocol and API: [api.md](api.md#chats).

## Teams and assignment

Work is assigned to teams. Every agent is an **agent team** with the same name,
user and settings. Every person has a **human team** of their own, `<name>-team`,
with them as its only member; a new account gets one too. Assigning a card to a
person puts it on that team, through pages, API, MCP, automations and workflows,
and a filter by the person finds it.

A project context (an area) has at most one owning team. Assigning a card to an
agent team that owns exactly one area of the card's project also sets the card's
context, unless the same change names one, or the change is made by an agent that
may not change the context. A human team that owns no area leaves it as it is.

A run of an agent team works from the team's own area: the card's context when
the team owns it, else the only area the team owns in the project. That area
gives the instructions, folders and path limit, with no agent link needed (a link
there only holds the team's model and effort). The card is not changed. A team
that owns no area in the project (or several, none of them the card's) goes by
the card's context and its agent links as before. When a change of the team's
engine (program, arguments, model, effort, fixed folder) ends the saved session,
the run says so and the new session is given the latest comments agents left on
the card.

### Cards of a human team

Aurora starts no run to do a card which a human team holds: not on assignment or
a mention of the team, not from a workflow step, an automation, a manual start, a
restart or the queue. A run already queued is canceled. Each says why: the card
reads `no_run`, a comment that mentions the team answers with `notices`, a manual
start is refused, a workflow or automation records the refusal in its log. A
workflow cannot delegate the card to an agent, and the coordinator cannot give it
to another team.

Still started on such a card: an agent team whose duty is `role` (a reviewer or
tester), an agent that is mentioned by name or asked to review, and the check of
a workflow's plan.

A member does the card with their own agent over MCP, see
[`get_brief`](mcp.md#get_brief). Their handoff comment is what later runs read.

### What the upgrade converted

The upgrade to teams happens in one transaction: if it fails or is interrupted,
the data stays as it was. It starts no run and sends no notice.

| Before | After |
|---|---|
| A context with one linked agent that has no other context | The agent's team owns the area. |
| One agent linked to several contexts | Each of those contexts where it is the only agent gets a copy, `<agent>-<context>`, which owns the area. The original stays, without these areas, and keeps its links. |
| A context with several agents | No owner, because an area has one team. The agents stay linked. |
| A context without agents, paths only, or archived | No owner. |
| A card assigned to a person | On the person's own team; its context is unchanged. |
| A card with a context, assigned to its agent | On the team that now owns the area. |
| A person named as assignee in a workflow or a waiting workflow step | Their own team. |

Automation conditions that name a person, or an agent that was copied, still
match the team that stands for it.

A copy has the engine, rights, instructions templates and workflow access of its
original, works only in the context's project and starts with fresh sessions.
It shares the original's limits: the two together run no more cards at once than
before, wait in one queue and wait out one usage limit. The lower of their
`max_concurrent` values applies, so raising only the copy's has no effect.
Editing or disabling the original later does not change its copies. Runs already
queued stay with the original. An agent with copies cannot be deleted.

## Legacy agent contexts

These have no pages: they are made and changed through the REST API and the MCP
tools. Past runs keep the context's name, and **Runs** can be filtered by team.

A context keeps an agent program's own session (its working memory) from one
run to the next. Aurora stores the name, the instructions and an opaque
session reference; resuming is done by the program. Resume works today for a
command named `claude` run with `--output-format stream-json`; for any other
program a context still names the run and its instructions but nothing is
resumed.

```bash
curl -s -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"name":"web","instructions":"Work on the web UI. Keep changes small."}' \
  $AURORA/agents/1/contexts

curl -s -X PUT -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"rules":[{"kind":"label","value":"ui","context":"web"}],"default_context":"main"}' \
  $AURORA/agents/1/context-rules

curl -s -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"issue":"DEMO-5","context_name":"web"}' $AURORA/agents/1/runs
```

The run then says why it has this context:

```text
"context_id":1,"context_name":"web","context_resumed":false,
"context_reason":"chosen by hand"
```

How a run gets its context, first match wins: named by hand in the request; the
only context of a `single` agent; the first rule that matches the card's label
or issue type (rules are tried in order, names compared without regard to case);
the agent's `default_context`; none. A rule may name a context that does not
exist yet: it is created empty the first time it is needed. A run of a context
waits while another run of the same context is active.

**Instructions and approval.** The instructions are put in the first message
when a session starts fresh and again after they change. Instructions a person
wrote are used at once. Instructions an agent wrote (it needs `manage_contexts`)
are **not sent** until a person approves that version with
`POST /api/v1/contexts/{id}/approve-instructions`. So an agent cannot give a
later run of itself orders without a person seeing them.

**A thread per card and team.** A run of a program that can continue a session
(Claude Code), with no context chosen by a person or a rule, uses the team's own
**thread** on the card: the owner team, a reviewer, a tester and any other team
each have one, and a later run of the same team on the same card continues it.
A card's area (when the team has one) supplies the instructions, sent again after
they change. A thread is replaced by a new one, with the card's latest handoffs,
when the team's engine changed, the saved session is gone, it was made on
another machine, or its worker was removed or no longer takes the team's work in
the project (a run does not wait for such a worker; an offline or paused one is
expected back); the run says so. A run shows `thread_first_run`, the first run
of its thread. Threads are not listed with the agent's contexts.

**What changed since.** A resumed thread's first message names the commits and
files (capped) that differ from the commit the thread last saw: the one checked
out when its latest successful run ended. It also says that the run has a new
working copy. A run with no working copy of Aurora's (a fixed `work_dir`) records
no commit, so is told nothing about the code.

**Forked from the base.** When the team has an approved base, a new thread, or
one that replaces a lost or changed one, forks it (`--resume <base>
--fork-session`), and later runs resume the fork. The base itself is never
written to. The first message also says whether the team's rules and areas and
the code changed since the base was made, and the run page says the thread was
forked. Without a base that can be used (none, or made on another computer) the
run is a fresh session as before, and says why when there is a base. A fork
that fails also ends in a fresh session.

**Where a run starts.** In its working copy (the run's git worktree, or the
agent's `work_dir`), so the repository's `.claude/settings.json` (permission
rules, hooks, environment) and `CLAUDE.md` apply. A base is built in its
checkout for the same reason. A run with no working copy starts in a stable
folder, `<data folder>/contexts/<context id>` (or the base's,
`<data folder>/base-folders/<name>`, for a forked thread). A session is
continued by its id from whichever folder the run is in; Claude Code documents
this from version 2.1.223. An older one reports the session as missing, and the
run starts over as below.

**Reviews.** A review never continues the session that did the work, and its own
session is then not kept, so a card sent back resumes the work. A team that only
reviews a card keeps its thread and continues it at the next review. A run is a
review when a review request started it, when its workflow node's key or role
(for a block without a node: the block's key) contains `review` or `validat`,
or when the first word of its message does; a restart of a review is one too. A
review asked for in any other way (a mention, a run started by hand) is not
recognised.

**Resume that fails.** If the program reports that the saved session is gone,
the run starts again once without a session; the context's `restarts` count goes
up, the run's `context_note` says so and the card gets one comment. A crash keeps
the saved session. `POST /api/v1/contexts/{id}/reset` drops it by hand.

**Build folder.** A run that has a context also gets a folder that the next run
of the same context reuses, `<data folder>/builds/<context id>/<project key>`,
so a compiled project is not built from nothing each time. The run's process
gets the folder in the environment variables named by `AURORA_BUILD_FOLDER_VARS`
(names separated by commas or spaces; default `CARGO_TARGET_DIR`, so Rust
builds into it). For another toolchain list its variable, for example
`AURORA_BUILD_FOLDER_VARS=CARGO_TARGET_DIR,GOCACHE`; Aurora does not detect
toolchains. The build folder replaces a value of these variables that the
server's own environment has, so that runs going at once never share one; to
keep the server's value, leave the variable out of the list. A run without a
context is unchanged. A remote worker does the same under its own data folder
and reads the setting from its own environment.
**The folder grows** with every build and nothing prunes it. Resetting or
deleting the context removes it (on the server; a worker's folder stays until
removed by hand).

## Completion policy and confirmation

Two rules can limit what an agent may do when it moves a card into a column of
the completed kind. They bind agents only; a person can always move a card.

**Completion policy** (owner sets it per project):

```bash
curl -s -X PATCH -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"require_blockers_done":true}' $AURORA/projects/DEMO/completion-policy
```

```text
{"require_blockers_done":true,"require_check":false,"check_command":null,
"check_dir":null,"check_timeout_seconds":600}
```

With `require_blockers_done`, an agent's move to Done is refused while a
blocker is open:

```text
HTTP 409
{"error":"completion refused: these blockers are not done yet: DEMO-8 \"budget card\" (in Backlog)",
 "refusal":{"blockers":[{"column":"Backlog","identifier":"DEMO-8","title":"budget card"}],
 "refused":true,"rule":"blockers_done"}}
```

With `require_check`, the server runs `check_command` (a program and arguments,
no shell, in `check_dir`, killed after `check_timeout_seconds`) and refuses the
move unless it exits with 0. The refusal carries the exit code and the end of
the output. The move leaves the card where it was, adds one comment and one
event, and a repeat with the same request id gives the same answer.

**What the check tests.** The card's newest work, in a fresh detached copy of
the repository under `<data folder>/checks`, removed after the check:

1. the commit at the head of the working copy of the run that asks for the move;
2. if that run committed nothing, or the agent asking has no run on the card
   with a working copy, the newest recorded revision of the card's change that is
   not yet integrated;
3. a card with neither is checked in `check_dir` itself.

So **agents must commit before they move a card**: uncommitted and ignored
files are not in the copy, and neither is anything built before (dependencies,
`.env` files, build folders), so the command has to work from a clean checkout
within its time limit. Commits made while the check runs are not seen.

In the copy, a `check_dir` inside the repository means the same folder of the
copy, and an empty one means its top. A `check_dir` outside the repository
cannot test the work, so the move is refused. A program given with a relative
path (`./check.sh`) is taken from that folder of the copy; one given with an
absolute path runs from where it is.

A run on a remote worker cannot be checked, because its working copy is on
another machine: its move is refused and a person has to move the card.

**Human confirmation** is for results a person must look at. A person marks the
card (`PUT .../confirmation {"required": true}`). The agent must then send a
`note` with its move saying exactly what to look at; without it the move is
`422`. With the note the move is **not applied**: the card becomes `ready`, one
comment quotes the note, and the answer is `409` with `"rule":"confirmation"`.
Only a person can then confirm (the card moves to Done) or send it back with a
reason.

```text
HTTP 422  {"error":"this card needs a person to confirm it: give a note saying exactly what to look at"}
HTTP 409  {"error":"completion refused: only a person can confirm this card; it is now ready for confirmation",
           "refusal":{"note":"Open /p/DEMO/6 and check that the title is correct.",
           "refused":true,"rule":"confirmation","state":"ready_for_confirmation"}}
```

## Containment and crashes

Each run's process tree is contained. On Windows the agent starts in a job
object that is closed when the server ends in any way, so a crashed server does
not leave agents running. On Linux and macOS the agent gets its own process
group and is stopped by signal on cancel, timeout and shutdown; it does **not**
die when the server is killed, and start-up looks for leftovers (Linux only).
The Linux and macOS paths were written but not run on the reference machine.

If the server stops or crashes while a run is active, the next start marks it
`interrupted`, revokes its key, comments on the card and moves a card that is
still in a started column back to the first unstarted column. **Nothing is
restarted by itself.** Start the run again by hand or assign the card again.

Checked on Windows by ending the server with `taskkill /F` while a run was
active: the agent process was gone at once, and the next start logged
`previous run did not shut down cleanly; running the full integrity check`,
marked the run `interrupted` with the error `server restarted` and
`"reaped":"process already gone"`, and added this comment to the card and moved
it from In Progress back to Todo:

```text
[Aurora] Run 11 was interrupted because the server restarted. Process: process already gone. The card was moved back to Todo.
```

## Trying it without a model: the fake agent

`crates/aurora/examples/fake_agent.rs` is a small stand-in agent used by the
tests. Build it and register it:

```bash
cargo build --release --example fake_agent
# the program is target/release/examples/fake_agent  (fake_agent.exe on Windows)
```

It prints its standard input (the first message), the names of the `AURORA_*`
variables it got (never the values), its arguments and working folder, and then
does what its own flags say:

| Flag | Effect |
|---|---|
| `--say <text>` | Print a line. |
| `--sleep <seconds>` | Wait, so the run stays active (queue, cancel, budget tests). |
| `--exit <code>` | Exit with this code. |
| `--comment <text>` | Call the MCP tool `add_comment` with the run's key, proving the key works. |
| `--cost <usd>` | Report a running cost, like a real agent does. |
| `--report <in>,<out>,<usd>` | Print a final result line with tokens and cost. |
| `--stderr <text>` | Print a line on standard error (use `usage limit reached` to test a limit hit). |
| `--touch <file>`, `--commit` | Change the working copy, and commit in it. |

Example from the run above: `--say "hello from the agent" --comment "done by
the fake agent" --cost 0.02`. After assigning a card to its user the run
succeeded in 38 ms, the card had the comment, and `GET /usage` showed
`cost_micros` 20000.

## Troubleshooting

| Symptom | Likely cause and what to do |
|---|---|
| Assigning a card starts nothing | The card's project is not in the agent's `projects` (an empty list means none); the agent is disabled; `on_assign` is off; or the card already has an active run. Look at `GET /api/v1/runs?issue=DEMO-5`. |
| A run stays `queued` | `GET /api/v1/queue` says why: `waiting_on` is `agent`, `global`, `context`, `area`, `blocked` (finish the blocker, or "Run anyway"), `cycle` (put the card in the open cycle) or `coordinator` (switch the coordinator on again). Raise `max_concurrent` or `--max-runs`, or cancel the run in front. The scheduler checks every 5 seconds. |
| A run fails at once with `could not create worktree` | The project's `repo_path` is not a git repository with a commit, or `git` is not on `PATH`. The message names the reason. |
| `failed` with the command not found | The `command` is not on the server's `PATH`. Use an absolute path. On Windows a `.cmd` shim cannot take `{prompt}`; use standard input. |
| `failed` with `timed out after N s` | Raise `timeout_seconds`, or the agent is stuck. The transcript ends with `run timed out`. |
| `canceled` with `usage limit reached` | The model provider's limit. `limit_reset_at` has the reset time if the provider gave one. Wait, or assign another agent. |
| `canceled` with `stopped by budget limit` | `max_run_seconds` or `max_cost_micros` was reached. The cost limit works only if the agent reports cost while running. |
| `interrupted`, error `server restarted` | The server crashed or was killed during the run. Start it again by hand; nothing restarts by itself. The card has an `[Aurora]` comment. |
| A context never resumes | The command is not named `claude`, or `--output-format stream-json` is missing from `args`, so no session id is seen. |
| An agent's context instructions are not used | An agent wrote them and no person approved that version. The run's `context_note` says so. |
| Agent gets `403 this agent may not access project KEY` | The project is not in its `projects`. |
| Agent gets `403 agent is disabled` | Enable it: `POST /api/v1/agents/{id}/enable`. |
| A transcript is empty or ends early | The process printed nothing, or the size cap (8 MiB by default, `--transcript-max-bytes`) was reached; the run itself keeps going. |
