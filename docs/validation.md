# Validation

Validation is how Aurora checks a task's work itself: named commands, run on the
server against a revision of the task's change, at the moments workflows name.
No agent or model takes part in a run, and a result is what the command's exit
code said.

This page explains how the parts fit. The fields, routes and errors are in
[api.md](api.md#test-definitions).

## A definition runs on the server

**A test definition is a command that the Aurora server executes, as the
server's user, on code that may have been written by an agent a moment ago.
Nothing sandboxes it.** `cargo test` runs the revision's build scripts and tests
with every right that user has: its files, its credentials, the network, and the
Aurora data folder. Runs a workflow requires start without anyone pressing a
button.

- Only the owner creates, changes and removes definitions and the workflows
  that require or run them, or starts a run. Turning such a workflow on is
  permission for every later run it causes.
- A run gets the server's environment without the `AURORA_` variables, then the
  definition's `env`. Any other secret in the server's environment is visible to
  the command.
- Definitions, their `env` and the output of runs are readable by everyone who
  can read the project, agents included. Output is not redacted. Keep secrets
  out of all three.
- If that is more than you trust the code with, run Aurora as a user of its own
  with little access, in a container or on a machine you can afford to lose.
  See [security.md](security.md).

## What it needs

The project needs a repository ([version-control.md](version-control.md)), at
least one test definition and at least one
[workflow that requires tests](workflows.md#requiring-tests). Without them,
triggers queue nothing and every task is `not_required`. The programs the
definitions call (`cargo`, `npm`, ...) must be installed on the server.

A run copies the revision from the project's repository. A revision that only a
[worker machine](workers.md) holds cannot be copied, and its run is
`inconclusive`.

## Where to work with it

Each project has a **Validation** entry in its sidebar:

| Page | What it does |
|---|---|
| `/p/{KEY}/validation` | Two tabs. **Tests**: the definitions with their last ten results. **Results**: recent runs. Above the tabs are **Run now**, **Check a card** (the effective policy of a task or an area) and a link to **Workflows**, where it is set what runs when |
| `/p/{KEY}/validation/runs` | The same page with **Results** open |
| `/p/{KEY}/validation/runs/{id}` | One run and its output, with **Run again** |

Members read these pages; the forms are the owner's. They do not refresh by
themselves. A definition with a line break in an argument or value, or with an
empty last argument, can be edited only through the API. The task page shows the
task's validation state but has no run button.

## Test definitions

A definition has a unique `name` and a `command`: the program and its arguments
as a list. No shell is involved, so pipes, `&&` and variable expansion do not
work; put those in a script in the repository and call it. A program written
with a folder (`scripts/check.sh`) is looked for from the working folder,
otherwise on `PATH` (the definition's `env` may set one).

| Field | Meaning | Default | Limit |
|---|---|---|---|
| `name` | How workflows refer to it | required | 100 characters; ASCII case ignored |
| `command` | Program and arguments | required | 64 items of 1000 characters |
| `dir` | Working folder inside the repository | its root | relative, no `..` |
| `env` | Variables added for this command | none | 64 variables |
| `timeout_seconds` | Time limit | 600 | 21600 |
| `cost_class` | `cheap`, `normal` or `expensive`; a label | `normal` | |
| `areas` | Paths and `@names` it is about; a description | none | |
| `evidence` | What counts as passing | `exit_code` | only `exit_code` |

`cost_class` and `areas` on a definition do not decide when it runs. Workflows
do. A project has at most 200 definitions, and one that a workflow names cannot
be removed. A run keeps a copy of the definition as it was when it was queued.

## Policy

A workflow's [`require_tests` block](workflows.md#requiring-tests) says: when
this happens, these definitions are due.

```json
{"key": "compile", "on": "change.revision_added",
 "action": {"kind": "require_tests", "definitions": ["compile"]}}
```

The blocks of the workflows that are on make up the policy: what a trigger
queues, the effective policy, the state of a task and the gate below, and what
agents are told.

### Levels and inheritance

A block is about the **project**, an **area** (a path such as
`crates/aurora-store`, or `@name` for the paths of the project context with that
name) or one **task**. They apply in that order.

- A block keeps what the broader levels give for the trigger. One with `replace`
  drops it, for that trigger only; with no definitions it switches the trigger
  off.
- Within one workflow a later block about the same definition and scope wins.
- Work that touches several areas gets the union over them. An area without
  blocks keeps the project's.
- An area's `replace` works only where the area contains the whole of the path
  or area concerned; where they merely overlap, it adds. Among area blocks,
  running a definition wins over postponing it.
- `postpone_to` moves the definitions to a later trigger, in the order
  `revision`, `task_completion`, `initiative_completion`. A postponed
  definition runs there even if a block replaces that trigger's list. Nothing
  can be postponed to `manual`.

The effective policy (on the page, or `GET .../validation-policy` of a task)
names the workflow each definition comes from.

## Upgrading from validation rules

Aurora used to have rules of its own beside the workflows. The upgrade turns
them into workflows, one for each scope: **Tests for the project**, **Tests for
area …** and **Tests for KEY-n**. They are on, queue the same runs, and only the
events the rules had not handled yet reach them. A project without rules gets
none. The routes that wrote rules are gone.

Workflows that already required tests beside rules are still resolved apart
from the converted ones until they are edited: a `replace` in them drops nothing
a converted workflow asks for, and the reverse.

## Triggers

| Trigger | When | What is tested |
|---|---|---|
| `revision` | A change gets a new revision | That revision |
| `task_completion` | The task enters a completed column from one that is not | Its newest revision |
| `initiative_completion` | An initiative is completed | See below |
| `manual` | The owner asks | The task's newest revision |
| `workflow` | A workflow's [test block](workflows.md#running-a-test) | The event's revision, else the task's newest |

No `require_tests` block names `workflow`; the test block is what makes its runs
due.

For an automatic trigger the areas are those of the changed files. When the
files are unknown or only partly recorded, the task's declared areas and the
project's blocks count too.

At an initiative's completion, one batch tests the newest integration result
among its completed tasks and lists as `covered` the tasks whose newest revision
was integrated into that branch up to then. Their work is in that commit; that
does not prove each one by itself. A completed task outside it is tested on its
own revision.

The owner can also start runs by hand: **Run now** with "Everything the policy
lists by hand" queues the `manual` definitions, and choosing one definition runs
it whether or not a workflow names it. **Run again** repeats a run's definition, as
it is defined now, on the same revision.

A trigger queues one run per definition, revision, tested commit and trigger.
Editing a definition therefore does not re-run it on an old revision; start it
by hand. A workflow counts from when it is turned on: earlier events are not
replayed.

## Runs and states

| Run state | Meaning |
|---|---|
| `queued` | Waiting |
| `running` | The command is executing |
| `passed` | Exit code 0 |
| `failed` | The command ended any other way |
| `inconclusive` | No verdict: time limit, missing command, folder or revision, or the server stopped |

At most two runs execute at once, one per project, oldest first. A project has
at most 200 waiting; a trigger that finds the queue full records
`validation_run.skipped` on the task. At the time limit and at shutdown, the
command and what it started are killed. A queued run survives a restart; one
that was running becomes `inconclusive`.

A failed run is an item in the [inbox](inbox.md) until a later run of the same
definition on the task passes. An inconclusive one is not.

### The state of a task

A task's validation is about the **newest revision** of its change, and is
separate from its column. The required checks are those due at `revision` and
`task_completion`. Checks left to `initiative_completion` or `manual` are not
required of a task. For each check the newest run on that revision counts.

| Task state | Meaning |
|---|---|
| `not_required` | Nothing is due, or there is no revision |
| `failed` | A required check failed |
| `inconclusive` | None failed, but one gave no verdict |
| `pending` | A required check is queued, running or has not run |
| `passed` | All required checks passed |

A new revision makes an earlier pass stale; the task then names the revision
that did pass (`stale_pass`). The state follows the enabled workflows as they
are now, so adding one can turn a task `pending` with nothing queued. Start
that run by hand. A name a workflow requires that no definition has is
`inconclusive`.

## The gate

Validation blocks nothing by default. It never stops a card from moving; the
[completion policy](api.md#completion-policy) does that separately.

With **Validation first** on (Integration in the project settings, or
`PUT .../validation-requirement`; owner only), a change is integrated only while
the task is `passed` or `not_required`. `task_completion` checks are queued only
when the card is completed, so complete it first, or start those runs by hand.

The owner can override the block for one revision, from the Changes tab or with
`POST .../change/validation-override`. It is recorded on the task with the
person and the reason (the API requires one; the page fills in "No reason
given." when it is left empty). A newer revision needs its own override. See
[gates.md](gates.md) and [review.md](review.md).

## What agents are told

When a workflow block of an automatic trigger reaches a task, the first message of a run has a section
**Checks for this task**: what to run for a change, what to run before finishing
and what is postponed to which trigger. It tells the agent to run those instead
of the whole suite, unless the run's instructions ask for more. A custom
template can place this itself with the `validation.*` variables
([api.md](api.md#prompt-templates)); one that uses none of them gets the
section appended.

Agents can read and cannot change or start anything:

| MCP tool | Answers |
|---|---|
| `list_test_definitions` | The definitions |
| `get_test_definition` | One, by name |
| `get_validation_policy` | What is required of a task alone and its effective policy |
| `get_issue` | Includes the task's `validation` state |

A check an agent runs in its own working copy is not recorded as a validation
run. Only Aurora's runs count for the state and the gate.

## API and MCP

All paths are under `/api/v1/projects/{key}`. Details are in
[api.md](api.md#test-definitions) and [mcp.md](mcp.md#list_test_definitions).

| Call | Who | Purpose |
|---|---|---|
| `GET`, `POST /test-definitions` | read: anyone; write: owner | List, create |
| `GET`, `PATCH`, `DELETE /test-definitions/{id}` | read: anyone; write: owner | One definition |
| `GET /validation-policy` | anyone | What is required of the project and its areas |
| `GET /issues/{number}/validation-policy` | anyone | A task's effective policy |
| `GET /validation-runs`, `GET /validation-runs/{id}` | anyone | Runs; output only for one run |
| `POST /validation-runs` | owner | Run a definition on a revision |
| `POST /issues/{number}/validation-runs` | owner | Queue the `manual` checks |
| `GET`, `PUT /validation-requirement` | read: anyone; write: owner | The gate's setting |
| `POST /issues/{number}/change/validation-override` | owner | Override the gate |

"Anyone" means anyone who can read the project. The MCP tools above are
read-only.

## Where output is stored

- **Output** is stored with the run in the Aurora database: the last 64 KiB of
  standard output and error together, with `output_cut` set when there was more.
  It is therefore in every backup. Runs and their output are kept; retention
  does not remove them.
- **The copy** of the revision is a temporary git worktree of the project's
  repository, under `validation/<run id>` in the data folder. It is removed
  after the run, or at the next start if the server stopped first. Whatever the
  command writes elsewhere stays.
- **Events** (`validation_run.queued`, `.started`, `.finished`) carry no command
  and no output.

## A sample policy for a Rust project

This is an example to copy and adjust, for a Cargo workspace laid out like
Aurora's. **Aurora does not apply it.** It compiles on every change, tests the
changed crate on every change, and runs the whole suite when an initiative is
completed.

Every run starts from a fresh copy, so without a shared build folder every run
compiles from nothing. Set `CARGO_TARGET_DIR` to an absolute folder on the
server, outside the repository, in each definition; replace `/srv/aurora-build`
below (on Windows, for example `D:/aurora-build`).

Create each definition with `POST /api/v1/projects/{key}/test-definitions`:

```json
{"name": "compile", "command": ["cargo", "build", "--all-targets"],
 "env": {"CARGO_TARGET_DIR": "/srv/aurora-build"},
 "timeout_seconds": 1800, "cost_class": "cheap"}
```

```json
{"name": "test-store", "command": ["cargo", "test", "-p", "aurora-store"],
 "env": {"CARGO_TARGET_DIR": "/srv/aurora-build"},
 "timeout_seconds": 1800, "areas": ["crates/aurora-store"]}
```

```json
{"name": "test-exec", "command": ["cargo", "test", "-p", "aurora-exec"],
 "env": {"CARGO_TARGET_DIR": "/srv/aurora-build"},
 "timeout_seconds": 1800, "areas": ["crates/aurora-exec"]}
```

```json
{"name": "test-server", "command": ["cargo", "test", "-p", "aurora"],
 "env": {"CARGO_TARGET_DIR": "/srv/aurora-build"},
 "timeout_seconds": 3600, "areas": ["crates/aurora"]}
```

```json
{"name": "test-all", "command": ["cargo", "test", "--workspace"],
 "env": {"CARGO_TARGET_DIR": "/srv/aurora-build"},
 "timeout_seconds": 7200, "cost_class": "expensive"}
```

Then create a workflow with `POST /api/v1/projects/{key}/workflows` and turn it
on with `POST .../workflows/checks/enable`:

```json
{"definition": {"name": "checks", "links": [
  {"key": "compile", "on": "change.revision_added",
   "action": {"kind": "require_tests", "definitions": ["compile"]}},
  {"key": "all", "on": "initiative.completed",
   "action": {"kind": "require_tests", "definitions": ["test-all"]}},
  {"key": "store", "on": "change.revision_added",
   "action": {"kind": "require_tests", "definitions": ["test-store"],
              "area": "crates/aurora-store"}},
  {"key": "exec", "on": "change.revision_added",
   "action": {"kind": "require_tests", "definitions": ["test-exec"],
              "area": "crates/aurora-exec"}},
  {"key": "server", "on": "change.revision_added",
   "action": {"kind": "require_tests", "definitions": ["test-server"],
              "area": "crates/aurora"}}
]}}
```

A change under `crates/aurora-store` now runs `compile` and `test-store`. A
change outside the three areas runs only `compile`; add definitions and areas
for the other crates if they need their own tests. Tests of crates that depend
on a changed one wait for `test-all`.
