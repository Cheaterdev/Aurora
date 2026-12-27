# Agent workflows

An agent workflow says which agents of a project do what, and in which order.
It is saved data in the Aurora database (so backups include it), read and
written as one document over the REST API and MCP.

**The part of the engine that runs agent steps is not finished and is off by
default.** The links of nodes act only when the server is started with
`AURORA_WORKFLOW_ENGINE=1`. [Action blocks](#action-blocks) run either way. See
[The engine](#the-engine) for what it does and [Known gaps](#known-gaps) for
what it does not do or has not been tested for.

It is not the dependency graph, which shows which issues block which.

## The pages

Each project has a **Workflows** page (`/p/{key}/workflows`), for people. It
lists the workflows with their on/off switch and pause. **New workflow** offers
the shipped templates, an empty canvas and a file to import. A template then
opens a page that asks which agent does each role.

Below the list, **Rule firing log** holds what the project's
[automation rules](automations.md#the-firing-log) did; it is there once a rule
has fired.

A workflow's own page shows the on/off switch, who paused it and why, a link
that downloads it as a [template](#templates), the canvas of its nodes and
links, the fields of the workflow, of each node and of each link, and, folded
away under **Advanced**, the definition as text.

- The fields and the picture are drawn from the text, and a changed field is
  written into the text. With the script every change is checked at once;
  without it, press **Check**. Checking saves nothing.
- A link's or block's [condition](automations.md#conditions) is set under
  **Only if** without writing JSON: lines of field, comparison and value, joined
  by **All of these** or **Any of these**, each negated with **Not**. Each line
  is a label that opens to its fields. **+ Condition** adds one (at most 10) and
  **Remove** takes one away. What follows a step that finished asks
  **Succeeds**, **Fails** or **Either** instead of a line for the run outcome,
  unless the condition uses the outcome in another way. Columns, labels, types,
  people, states, priorities and run outcomes are picked by name. For **is one of**, separate the entries with
  commas (ids where the list shows names). For a field of the event, type its
  name; its value is read as a number, `true`, `false` or `null` when it looks
  like one, and `"5"` in quotes stays text. A condition nested more deeply is
  shown in words and changed under **Edit as text**.
- Every problem is listed with its path, as under
  [What is refused](#what-is-refused).
- **Save** applies the same checks, versions and permissions as the API. A
  definition with problems is not saved.
- If the text and a field were both changed since the last check, the post is
  refused so that neither is lost.
- The import page takes a template file, chosen, dropped or pasted, and asks for
  an agent per role. For an [update](#updates) it shows the differences and
  applies them only when confirmed.

### The canvas

Each node is a card with its role, key, agent and rights. Each link is an arrow
labelled with its trigger, action and condition in words; links between the same
two nodes bend apart, and a link from a node to itself loops. The events that
start a node are shown above its card. A label with no room at its arrow is
joined to it by a dotted line.

Each [action block](#action-blocks) is a card too, with its link key and what it
does. A first block has its event above it; a block after another has an arrow
from that one. A link that leads nowhere starts at an element named **Any
project event**.

- Drag a card to place it, or focus it and use the arrow keys (with Shift,
  further). This needs the script, as do panning and zooming.
- Drag the background to pan, or focus the canvas and use the arrow keys. Zoom
  with **Zoom in** and **Zoom out**, the `+` and `-` keys, or Ctrl and the
  wheel. **Fit to view** (or `0`) shows everything.
- **Automatic layout** drops the stored positions: nodes are placed in rows by
  their distance from the links that start the workflow, as are nodes that were
  never moved.

### Positions

Positions are kept with the workflow when it is saved, apart from the
definition. The API returns them as `layout` (node key, or `block:` and the key
of an action block, to `[x, y]`; the empty key is the start element) once there
are any; it does not take them, and templates
do not carry them. A workflow saved without them works as before.

Moving cards does not change what the workflow does: the version stays, and so
do pauses, the plan's validation and the engine's held and waiting work. It is
recorded as a `workflow.arranged` event. Who may do it is as for an edit: an
agent may not while the workflow is on. A save that also changes the definition
is refused as a whole when it started from an old version; between two saves
that only move cards, the later one wins. Renaming a node in its fields keeps its
position; renaming it in the text does not.

### Changing nodes and links

- A new workflow from **Blank** is empty. Name it above the canvas. A rule that
  needs no agent is one action block; a step is for work by an agent.
- Add a step from the **Step** menu, or double-click the background.
- Add an action block from the **Action** menu: move the card, comment, create a
  card, assign, add or remove a label, start an agent or send a webhook. It starts on "card
  moved"; change the event and the rest in its fields.
- Connect two blocks, so that one [follows](#blocks-after-blocks) the other, by
  dragging from the dot under the first to the second, or with `L` on the first
  and Enter on the second. **After block** in a block's fields does the same;
  emptying it gives the block an event again. Nodes and blocks do not connect.
  Deleting a block joins its follower to what it followed.
- Link by dragging from the dot under a node to another node. By keyboard, press
  `L` on a node (or on **Any project event**), go to the target and press Enter;
  `L` and then Enter on the same node makes a loop. By touch, select a node,
  press **Link from selected** and tap the target. Escape cancels. **Draw link**
  under the canvas does the same from two lists.
- Selecting a node or a link, by click or Enter, shows its fields in the side
  panel (below the canvas on a narrow window). The workflow's name and limits are
  under **Settings**. The panel starts with what the item does; every other setting
  is one line with its value, opened by a click. Its **⋯** menu holds the rest:
  name and role, order, what a link connects, its key, another action, deleting.
  A problem is said at its field, and its line is open. Changing a key renames it:
  the links from and to a renamed node, and a node's link for failed items,
  follow. Renaming in the text changes only what is typed.
- The Delete key, **Delete step and its links**, **Delete action** and
  **Delete link** ask first and then remove.
- `L` and the Delete key also work on the title of the selected node's fields,
  where Enter on a card leaves the focus (a link's title takes Delete only), and
  not while typing in a field.
- **Undo** and **Redo** (Ctrl+Z, Ctrl+Y or Ctrl+Shift+Z) cover changes of the
  draft and of positions since the page was loaded. Saving or leaving the page
  ends the history.
- **Move earlier** and **Move later** change the order of the nodes in the
  definition, which orders automatically placed nodes at the same distance.
- A node or link with a problem is marked in the canvas, and its fields list
  what is wrong.

Each of these changes the text of the draft and saves nothing. Without the
script all fields are shown, the buttons under the canvas and in the fields work
by posting the page, and deleting does not ask.

## The definition

```json
{
  "name": "build",
  "description": "Build, then check",
  "round_limit": 3,
  "budget": { "max_runs_per_day": 20 },
  "caps": { "cards_per_run": 10, "cards_per_day": 50,
            "links_per_run": 20, "links_per_day": 100 },
  "nodes": [
    { "key": "build", "role": "Builder", "agent": "builder-bot",
      "context": "main", "message": "Build the card.",
      "rights": ["read", "comment", "move"] },
    { "key": "check", "role": "Validator", "agent": "check-bot",
      "batch": { "mode": "count", "count": 5, "window_seconds": 3600,
                 "cap": 10, "failed_link": "again" } }
  ],
  "links": [
    { "key": "start", "on": "issue.created",
      "action": { "kind": "start_node" }, "to": "build" },
    { "key": "built", "from": "build", "on": "run.finished",
      "condition": { "field": "run_outcome", "op": "eq", "value": "succeeded" },
      "action": { "kind": "start_node" }, "to": "check" },
    { "key": "again", "from": "check", "on": "run.finished",
      "action": { "kind": "start_node" }, "to": "build",
      "requires_confirmation": true }
  ]
}
```

| Field | Meaning | Default |
|---|---|---|
| `name` | Unique in the project ignoring case, 1-80 characters, no `/` or `\`, not `validate`. | required |
| `description` | At most 1000 characters. | empty |
| `round_limit` | Rounds allowed for every cycle whose links set no limit (1-1000). | none |
| `budget` | Required when there are nodes, or an [action block](#action-blocks) can start a run. At least one of `max_runs_per_day`, `max_cost_micros_per_day`, `max_runs_per_workflow_run`, `max_cost_micros_per_workflow_run` (cost in millionths of a dollar). | none |
| `caps` | Most cards and links that nodes may create, per run and per day (0-10000). | 10, 50, 20, 100 |
| `hold_label` | Id of a label of the project. A card carrying it is [held](#held-cards). | none |
| `burst` | `{changes, window_seconds}`: this many changes by people to the board within this time [pause](#automatic-pauses) the workflow (`changes` 1-1000, `window_seconds` 1-86400). | 10, 300 |
| `plan_document` | Id of a document of the project the workflow works from. A person's edit of it [pauses](#automatic-pauses) the workflow. | none |
| `plan_label` | Id of a label of the project. With `plan_document`, which it needs, it names the workflow's [plan](#the-plan). | none |
| `nodes` | At most 30 roles. Without any, the workflow needs a link. | empty |
| `links` | At most 60. | empty |

### Nodes

| Field | Meaning | Default |
|---|---|---|
| `key` | Unique, 1-40 of `a-z 0-9 - _`. | required |
| `role` | What the node is for, kept apart from the agent that fills it. | required |
| `agent` | Name of a registered agent of this project. | required |
| `context` | Name of a context of that agent. | none |
| `create_context` | The context may be missing now and is to be made on first use. A `single` agent that already has another context cannot. | false |
| `message` | First-message layer, at most 8000 characters, checked like a prompt template. | empty |
| `rights` | Any of `read`, `comment`, `move`, `create_cards`, `delegate`, `manage_contexts`, `manage_automations`, `manage_workflows`, `triage`, `removal_review`, `plan_ideas` (see [Planning ideas](#planning-ideas)). The three `manage_` rights need the same setting on the agent. | `["read"]` |
| `scope` | `{projects, labels, cards}` narrowing what the node sees: project keys on the agent's list, label ids and issue numbers of this project. An empty list does not narrow. | no narrowing |
| `batch` | `{mode: none, count or window, count, window_seconds, cap, failed_link}`: see [Batching](#batching). `count` needs `count`, `window` needs `window_seconds` (at most 7 days), and either may also have the other. `cap` is the most items in one batch (1-100, not below `count`; without it 20, or `count` if higher, never above 100). `failed_link` names a link from this node. | `none` |
| `validator` | This node [checks the plan](#the-validator). At most one. | false |

### Links

| Field | Meaning | Default |
|---|---|---|
| `key` | Unique among the links. | required |
| `from` | Node whose work the event belongs to. Absent: any event of the project. | none |
| `on` | Event kind, the same list as [automation triggers](automations.md) (`initiative.completed` has [its own rules](#completed-initiatives)), or `initiative.approved` or `idea.approved` ([Planning ideas](#planning-ideas)). A label being added is `issue.updated` with a condition. | required, but with `after` |
| `after` | Key of the [action block](#blocks-after-blocks) this one follows, instead of `on`. | none |
| `condition` | The [automation condition grammar](automations.md). | `{}` (always) |
| `action` | `{"kind": "start_node"}`, `{"kind": "delegate"}`, `{"kind": "create_card", "title", "column_id", "description"?, "type_id"?, "in_initiative"?}`, `{"kind": "comment", "text"}`, `{"kind": "move", "column_id"}`, and in [action blocks](#action-blocks) only `{"kind": "assign", "assignee_id"}`, `{"kind": "add_label", "label_id"}`, `{"kind": "remove_label", "label_id"}`, `{"kind": "start_agent", "agent", "context"?, "message"?}`, `{"kind": "ask_team", "agent", "question"}`, `{"kind": "send_webhook", "webhook"}`, `{"kind": "run_test", "definition"}`, `{"kind": "require_tests", "definitions", "replace"?, "postpone_to"?, "area"?, "issue"?}` ([Requiring tests](#requiring-tests)). | required |
| `to` | Target node; required by `start_node` and `delegate`. | none |
| `requires_confirmation` | A person must confirm before the link acts. | false |
| `round_limit` | Rounds allowed through this link (1-1000). | none |
| `settle_seconds` | How long the link waits before it acts (0-86400). | 120 |

The whole definition is at most 128 KiB.

## Action blocks

A link with neither `from` nor `to`, and an action other than `start_node` or
`delegate`, is an action block: after its trigger and condition it does one
thing, and no node is needed for it.

```json
{ "name": "rules",
  "links": [ { "key": "note", "on": "issue.moved",
               "condition": { "field": "to_state_type", "op": "eq", "value": "completed" },
               "action": { "kind": "comment", "text": "{issue} is done (moved by {actor})" },
               "settle_seconds": 0 } ] }
```

| Action | What it does |
|---|---|
| `move` | Moves the card to the end of `column_id`, under the completion policy. |
| `comment` | Adds `text`. |
| `create_card` | Makes a card in `column_id` of the type `type_id`, else of the event card's type (`type_id` is needed on `initiative.completed` when the project has several types). On `initiative.completed` it joins the initiative unless `in_initiative` is `false`. |
| `assign` | Assigns the card to `assignee_id`, a user; `null` (which must be written) unassigns. |
| `add_label`, `remove_label` | Adds or removes `label_id`, keeping the other labels. |
| `start_agent` | [Starts a run](#starting-an-agent) of `agent` on the card. |
| `ask_team` | [Asks](#asking-a-team) the team of `agent` for advice on the card. |
| `send_webhook` | [Sends](#sending-a-webhook) the card and the trigger to the webhook `webhook`. |
| `run_test` | [Runs](#running-a-test) the test definition `definition` on the card's revision and goes on by how it ends. |
| `require_tests` | [Says](#requiring-tests) which tests are due. It does not act by itself. |
| `refuse_move` | [Refuses](#refusing-a-move) a move before it happens. It does not act by itself. |

- It runs whether or not `AURORA_WORKFLOW_ENGINE` is set.
- It acts as the user `automation`, with an agent's authority, as an
  [automation](automations.md) does.
- In a comment and in a new card's title, `{issue}`, `{title}`, `{initiative}`,
  `{actor}` and `{rule}` (the workflow's name) are replaced. A new card's
  description is as written, but for `{{initiative.name}}`.
- `settle_seconds` (120 unless set), `requires_confirmation`, `round_limit`,
  pause, the held label, the creation caps and the plan check (for a block
  that would start a run) apply as for any link.
- One block has one action, applied in the firing's transaction: once, also when
  the event is delivered twice or the server is killed. To do several things in
  order, [chain blocks](#blocks-after-blocks). Blocks on the same trigger are
  separate firings, so a move or an assignment by one makes the others that wait
  on the card stale.
- A workflow of blocks only needs no `budget`, unless a block can start a run by
  assigning an agent or mentioning one. If placeholders bring a mention into a
  workflow without a budget, the firing is `refused`.
- A run a block sets off (by an assignment, a mention, or an automation
  answering it) counts in the workflow's budgets and is on its path. It has no
  node, so nothing narrows its rights.
- A block without a condition that writes the event it reacts to is refused, as
  is one on a `run.*` event that starts a run without a round limit. Other
  loops, those through automation rules included, end at the
  [round limit](#limits).
- The [canvas](#changing-nodes-and-links) adds, edits and connects blocks, and
  [templates](#templates) carry them.

### Dry run

**What would this do** tries the action blocks and changes nothing: no firing,
no event, no run, no delivery. A saved workflow with a block has a **Dry run**
button, which opens `/p/{key}/workflows/{name}/test`: give an issue number (the
issue as it is now, taken as if each block's event had just happened to it) or,
folded away, an event number from `GET /api/v1/events`. `POST /projects/{key}/workflow-dry-run`
([API](api.md#post-apiv1projectskeyworkflow-dry-run)) does the same, also for a
definition that is not saved.

For each block with a trigger it says whether the event is of that kind, whether
the condition holds, whether the card carries the hold label, and what the block
and those after it would do, with comment text and new titles as they would be
written. What is only decided when a firing is due is not tried: pause, round
limits, budgets, creation caps, the completion policy, the plan check, the limits
of a [taken over rule](#blocks-that-took-over-a-rule) and whether a webhook is
switched on. The agent steps of the workflow are not tried at all.

### Asking a team

```json
{ "kind": "ask_team", "agent": "security", "question": "Is {issue} safe to release?" }
```

The block writes the question on the card and the team answers under it, with the
limits of [a person's question](agents.md#asking-a-team-why): the run only reads,
and a team that did not work on the card may only propose tasks. `{issue}` and
the other names of a comment are replaced. Neither the question, the run nor the
answer sets any link off.

- `agent` is a team by name, registered for the project; `@card` is not taken.
- The workflow needs a `budget`, and the run counts against it. Blocks applied
  together start one run: one `ask_team` or one `start_agent`.
- While the workflow is paused, a question that has to wait in the queue waits.
- The workflow page shows such a block but cannot add one yet: write it through
  the [API](api.md) or MCP.

### Starting an agent

```json
{ "name": "review",
  "budget": { "max_runs_per_day": 10 },
  "links": [ { "key": "review", "on": "issue.moved",
               "condition": { "field": "to_state_type", "op": "eq", "value": "completed" },
               "action": { "kind": "start_agent", "agent": "review-bot",
                           "message": "Review what was done on {{issue.title}}." } } ] }
```

- `agent` must be registered for the project. `context`, if given, is an active
  context of that agent or a new name, made on first use; an archived one is
  refused, as is a new one for a `single` agent that already has another.
  `message` is the run's first-message layer, as a
  node's `message` is; `{issue}` and the other one-brace names are not replaced.
- The workflow needs a `budget`, also when it has no node. The block counts as
  one run against it, together with any run the blocks applied with it start.
- The run starts as a node's does: the agent's queue and budgets, area holds and
  gates apply, and a card with an active run refuses the block. An event that
  already started a run of that agent refuses it too.
- The run is a run of the workflow, with the link and round but no node, so no
  node's rights or scope narrow it. A block that answers a limited run (the end
  of a node's run, say) starts a run held to that run's limits.
- The blocks applied together can start only one agent this way. A block that
  waits or asks has a firing of its own and can start another.
- On a `run.*` event the block needs a round limit. After a completed initiative
  it starts the agent on the card made [before it](#blocks-after-blocks).

### Sending a webhook

```json
{ "name": "notify",
  "links": [ { "key": "tell", "on": "run.finished", "round_limit": 3,
               "action": { "kind": "send_webhook", "webhook": "ci" } } ] }
```

- `webhook` is the name of a [webhook](webhooks.md) of the project, ignoring
  case. The definition holds no URL or secret. A webhook with no event kinds is
  one that only workflows send to.
- **Only the owner** can save a definition with this block, however it is saved
  (create, edit, template import or update). Agents cannot, also with
  `manage_workflows`, and neither can members or extensions.
- The delivery is written in the firing's transaction, once, and sent like any
  other: the same signature, retries, log and rules for private addresses
  ([Webhooks](webhooks.md#what-a-workflow-sends) has the payload).
- A firing is `refused` when the webhook is switched off or gone. A delivery
  already waiting when it is switched off stays until it is turned on again or
  is given up after 24 hours.
- Renaming a webhook writes the new name into every block that names it, in
  workflows that are on or off, also for firings still pending or waiting for a
  person. Each such workflow gets a new version and a `workflow.updated` event;
  nothing else of it changes. Whoever may rename webhooks may do this, also
  without the right to manage workflows.
- Deleting a webhook does not change the workflows that name it: they are
  refused until edited.
- It starts no run, so it needs no budget. It cannot follow a completed
  initiative, which has no card.

### Running a test

```json
{ "name": "check",
  "links": [
    { "key": "test", "on": "change.revision_added",
      "action": { "kind": "run_test", "definition": "unit" } },
    { "key": "good", "after": "test", "branch": "pass",
      "action": { "kind": "comment", "text": "{issue} passed" } },
    { "key": "bad", "after": "test", "branch": "fail",
      "action": { "kind": "comment", "text": "{issue} failed" } } ] }
```

- The block queues a [validation run](validation.md) of the definition, on the
  revision the event is about (`change.revision_added` on this card), else the
  card's newest. It is refused when the card has no revision, the project no
  repository, or the queue is full; no branch is taken then.
- A block after it has a `branch`, `pass` or `fail`, at most one of each, and
  either may be left out. **`inconclusive` takes the `fail` side**, also for a
  run a server stop ended: only a passed run takes `pass`.
- A branch is a firing of its own, so it may wait, ask for confirmation and have
  a `round_limit`. It is skipped as stale when the card was moved, reassigned or
  archived while the test ran, or has a newer revision than the tested one.
- Nothing is followed when the workflow is off as the run ends, or was turned
  off and on since. A paused workflow records the branch and holds it.
- The run is one per definition, revision and trigger `workflow`, shared by all
  workflows. Triggered again for the same revision, the block takes the branch
  of the run there is, also of an inconclusive one. Starting the test again by
  hand does not count for the block.
- **Only the owner** can save, change, turn on or resume a workflow that holds
  this block, however it is done (create, edit, template import or update), and
  confirm a link that runs one. Turning off, deleting and pausing such a
  workflow are the owner's too; it can still pause
  [by itself](#automatic-pauses). Whoever can cause its event, by moving a card
  say, causes the test to run, as with the [validation policy](validation.md).
- Renaming a definition writes the new name into every block that names it. A
  definition that a workflow names, on or off, cannot be removed.
- It cannot follow a completed initiative. It starts no agent run, so it needs
  no budget.

### Requiring tests

A `require_tests` block makes up the [validation policy](validation.md#policy).
It is never fired: when its event happens, Aurora reads all such blocks of the
workflows that are on and queues what they require, with their
[levels and inheritance](validation.md#levels-and-inheritance).

```json
{ "name": "checks",
  "links": [
    { "key": "compile", "on": "change.revision_added",
      "action": { "kind": "require_tests", "definitions": ["compile"] } },
    { "key": "store", "on": "change.revision_added",
      "action": { "kind": "require_tests", "definitions": ["test-store"],
                  "area": "crates/aurora-store" } },
    { "key": "all", "on": "initiative.completed",
      "action": { "kind": "require_tests", "definitions": ["test-all"] } } ] }
```

| `on` | Trigger of the policy |
|---|---|
| `change.revision_added` | `revision` |
| `issue.completed` (a card enters a completed column) | `task_completion` |
| `initiative.completed`, with the same batch and covered tasks | `initiative_completion` |
| `validation.requested` (**Run now** with what is listed by hand) | `manual` |

| Field of the action | Meaning | Default |
|---|---|---|
| `definitions` | Names of test definitions. Empty only with `replace`, to switch the event off | empty |
| `replace` | Drop what broader levels give for the event | `false` |
| `postpone_to` | [Wait for a later trigger](validation.md#levels-and-inheritance) | none |
| `area` | A path or `@name` | the project |
| `issue` | The number of one task; not with `area` | the project |

- The block takes nothing else: no `condition`, `from`, `to`, settle time,
  confirmation or round limit, and no block follows it.
- Within one workflow a later block about the same definition and scope wins.
  Between workflows, running a definition wins over postponing it.
- The workflows are read together, except those
  [from before the upgrade](validation.md#upgrading-from-validation-rules).
- A pause and the hold label do **not** stop these checks. Turning the workflow
  off does; events from before it was turned on are not replayed.
- **Only the owner** can save, change, turn on, turn off or delete a workflow
  with this block.
- The [state of a task](validation.md#the-state-of-a-task), **Validation
  first**, the effective policy shown for a task and what agents are told are
  made of these blocks.
- The canvas editor adds it from the **Action** menu and has a field for each
  row of the table above; the tests are ticked from the project's definitions.
  A template keeps `area` and cannot carry `issue`.

### Refusing a move

A `refuse_move` block is a rule asked before a card enters a column. It is never
fired: the move itself reads it, in the transaction that would write the move.

```json
{ "name": "guard",
  "links": [ { "key": "urgent", "on": "issue.moving",
               "condition": { "all": [
                 { "field": "to_state_type", "op": "eq", "value": "completed" },
                 { "field": "priority", "op": "eq", "value": "urgent" } ] },
               "action": { "kind": "refuse_move",
                           "message": "urgent work is closed in review" } } ] }
```

- While the [condition](automations.md#conditions) holds, the move is refused,
  for people and agents alike, over the pages, REST and MCP, and also when a
  workflow link, an automation or Aurora itself makes it. Creating a card in a
  column is a move into it. Changing a card's place within its column is not.
- `{}` always holds: no card moves or is created at all.
- The condition may use `column_id` and `state_type` (where the card is going),
  `from_column_id`, `from_state_type` (`null` for a new card), `to_column_id`,
  `to_state_type`, `actor_id` (who moves) and the card's `assignee_id`,
  `type_id`, `priority`, `title` and `labels` as they are when it moves. It can
  be no narrower than those fields: whoever may change them may change the
  answer.
- It fails closed: a rule that cannot be read or decided refuses the move.
- `message` is 1-500 characters. The block takes only `on`, `condition` and its
  action, and no block follows it.
- The refusal is `move refused: workflow "guard" (block "urgent"): <message>`
  (`409`), with `refusal.rule` `workflow` and `refusal.blocks` on a move. A
  refused move writes `issue.move_refused` and, for an agent, a comment on the
  card. A refused creation writes nothing.
- A card whose run was interrupted stays where it is when a rule refuses moving
  it back; the run's comment says why.
- A pause and the hold label do **not** lift the rule. Turning the workflow off,
  editing the block or deleting the workflow does, and the `workflow.disabled`,
  `.updated` or `.deleted` event lists the block keys in `removed_move_rules`.
- **Only the owner** can save, change, turn on, turn off, pause or delete a
  workflow with this block.

### Blocks after blocks

A block with `after`, the key of another block, follows it instead of an event.
It has no `on` and no `condition`. At most one block follows each, so a chain is
a straight line.

```json
{ "name": "rules",
  "links": [
    { "key": "note", "on": "issue.moved",
      "condition": { "field": "to_state_type", "op": "eq", "value": "completed" },
      "action": { "kind": "comment", "text": "{issue} is done" } },
    { "key": "unassign", "after": "note",
      "action": { "kind": "assign", "assignee_id": null } } ] }
```

- A following block is applied **with the one before it** when its
  `settle_seconds` is absent or 0 and it has no `requires_confirmation`. Such a
  run is one firing under the first block's key, in one transaction: all of it
  or nothing, also when the server is killed. If one block is refused (a creation
  cap, a completion rule, a limit), nothing of the run is done and the reason is
  recorded on the firing. A move that needs a person's confirmation then marks
  the card ready only when it is the only block of the run.
- A following block that **waits or asks** gets a firing of its own, recorded
  when the run before it is applied, and takes the blocks after it along. It is
  checked like any firing: the card may have gone stale meanwhile. What was
  applied before stays.
- [Round limits](#limits) count firings: set `round_limit` on the first block of
  a run; a block applied with the one before it takes none. Budgets and creation
  caps count what the whole run does.
- A run budget must cover every agent run that the blocks applied together would
  start: each new assignment of an agent, each agent a comment mentions and a
  `start_agent` block. If it
  does not, none of them is applied and the firing is `stopped_limit`. A block
  that waits or asks is counted when its own firing is due. Cost budgets stop
  only a firing that comes after the money is spent.
- The loop checks look at the whole chain: a first block without a condition is
  refused when any block of the chain writes its event.
- Refused: an `after` that names no block or goes round in a circle. A chain on
  `initiative.completed` starts with `create_card`; the blocks after it act on
  the new card (the latest one), may not wait or ask for confirmation, and may
  not send a webhook.

### Blocks that took over a rule

Every [automation rule](automations.md) is a workflow which does what the rule
does and is marked as having taken over the rule: the upgrade converts the rules
there were ([how](automations.md#the-upgrade-from-separate-rules)), and a rule
made later is stored the same way. See
[Read and written as rules](#read-and-written-as-rules).

The workflow is on or off as the rule is and has one action block per action,
each after the one before. It has the rule's name, with `/` and `\` replaced by
`-` and a number added when the name is taken (`{rule}` in its texts still says
the rule's name). Two starts of the same agent become one.

Until its definition is edited, such a workflow acts as the rule did:

- it needs no `budget`, and has no round limits and no creation caps;
- a due block acts on what matched, even when the card has since been moved,
  reassigned, archived or closed, and is not paused by a burst of changes;
- it does not follow its own link in a chain: the chain is the firings of such
  workflows each writing the event of the next, the end of a run one of them
  started, and the completion of an initiative one of them made a card in;
- a refused action leaves no comment or confirmation mark on the card;
- a start of an agent that another block already made for the same event counts
  as done;
- it also sees planning cards and plan check runs;
- answering the work of another workflow, what it sets off (runs included)
  stays that workflow's, under its limits;
- what one event set off acts before the next event is judged, so a condition
  sees the changes of earlier firings, also when several events are waiting. A
  paused workflow's firings wait and hold nothing up.

An edit ends this: the definition then needs a budget and the rules of this
page apply. The server's two rule limits ([Loops](automations.md#loops)) stay
also after edits: a firing whose chain is already 5 deep, and a link's firing
after 30 in a minute, are `refused`, without a comment on the card. The second
also writes a `workflow.rate_limited` event (`name`, `link`, `per_minute`), at
most one a minute per workflow, in place of `automation.rate_limited`.

### Read and written as rules

The automation operations of the REST API and MCP (list, read, create, change,
on, off, delete, dry run, firing log) work on the workflows that stand for a
rule, with the answers and refusals rules give.

- A rule keeps its id, and a new one gets an id no rule has had. What the
  workflow does is added to the same [firing log](automations.md#the-firing-log),
  with its `automation.fired`, `.refused` and `.rate_limited` events, as long as
  the workflow is listed as a rule. Changes to the rule itself are recorded as
  `workflow.*` events, not `automation.*`.
- A workflow edited as a workflow stays listed while a rule still says all of
  it: one straight run of at most 5 action blocks on a rule's event, the first
  with no settle time, and no budget, caps, description, hold label or plan.
  Otherwise it is not listed and writes no more to the log. Changing it, or
  switching it, as a rule makes it act as a rule again.
- Rule operations need the rights rules need (for an agent,
  `manage_automations`; it may turn a rule on). A pause set on the Workflows
  page stays, and a paused rule cannot be deleted.
- Changing, switching, pausing, resuming or deleting such a workflow as a
  workflow needs the rule right too: `manage_workflows` (for an extension,
  `workflows.manage`) alone is refused.

Known differences from rules: the logged chain depth counts a run started by an
assignment or mention as a step, and the reason given for two agents in one rule
is worded differently.

## Completed initiatives

A link `"on": "initiative.completed"` follows an initiative whose last open card
has been completed. The event has no card, so the link makes one: it has no
`from`, its action is `create_card`, it names a `to` node (without one it is an
[action block](#action-blocks), which only makes the card), and its condition may
compare `payload.title`, `payload.marked` and `payload.cards` but no field of a
card.

```json
{ "links": [ { "key": "test-it", "on": "initiative.completed",
               "action": { "kind": "create_card", "title": "Test the initiative",
                           "column_id": 3 },
               "to": "tester" } ] }
```

- When the firing is due it makes the card in the initiative and starts `to` on
  it, in one transaction. The card is the firing's card from then on.
- The firing is skipped as stale when the initiative is gone or is no longer
  complete by then.
- The link is the authority: the node does not need the `create_cards` right.
  The node must not batch and its scope must not be limited to cards or labels;
  such a link is refused.
- Pause, the round limit, the run budgets, the creation caps and
  `requires_confirmation` all apply, in that order of asking. A firing that is
  refused or stops at a limit has no card to comment on, so nothing is
  commented: the [activity](#what-shows-where-a-run-came-from) names the
  initiative in place of a card, and the notification tells the people.
- A workflow whose [plan](#the-plan) has not been checked refuses the firing
  with "the plan of the workflow has not been checked". The plan check runs on a
  card and this card does not exist yet; check the plan first.
- **Loops.** The new card is in the initiative, and its `issue.created` is on
  the path of the link. If the work on it completes the initiative again (a card
  is reopened or added and then completed), the completion is traced back to
  this link and counts as another round. The round limit therefore ends a
  complete, reopen, complete cycle, the same way it ends other cycles; without a
  `round_limit` anywhere in the workflow the limit is 10. Give the link a `round_limit` to stop sooner. A
  person completing the initiative starts a new path.

## Planning ideas

A link `"on": "initiative.approved"` starts a planner for the project's sketch
[initiatives](api.md#initiatives) once they are approved.
`"on": "idea.approved"` is the same link under its older name, so existing
workflows work unchanged. It has no `from` and no condition, its action is
`start_node`, and its node has the right `plan_ideas`, does not batch and names
no context.

An [idea](api.md#ideas) is an initiative in its sketch stage, and what follows
calls both an idea. A sketch made as an initiative becomes an idea, with a
number, when it is approved while a workflow with this link is on. Turning such
a workflow on does the same for sketches that are already approved, unchanged
since, `planned` and without cards. For one with cards, use **Plan again**.

```json
{ "nodes": [ { "key": "plan", "role": "Planner", "agent": "plan-bot",
               "rights": ["read", "plan_ideas"] } ],
  "links": [ { "key": "approved", "on": "idea.approved",
               "action": { "kind": "start_node" }, "to": "plan" } ] }
```

- The link is followed whenever an idea comes to wait for its planner: it was
  approved, its last open question was answered, a proposal failed the check or
  was refused, or a planned idea was edited. If the idea no longer waits when the
  firing is due, nothing starts.
- A run needs a card. Each idea gets one **planning card** ("Plan idea n: ..."),
  made in the name of the person whose action first set the link off, and reused
  for every later run. No other link sees what happens to it. A new firing waits
  while the card has an active run.
- The agent keeps one context per idea, named `idea-KEY-n`. An agent with a
  single context uses that one for every idea.
- The first message is the node's `message`, then the idea (initiative id,
  version, text,
  requirements), what was wrong with the last proposal, what changed since the
  planned version, the project's unfinished cards, the teams that can take a
  task (every task of a proposal names one), the discovery report of this
  version (or the request to record one first) and how to answer. The
  project's rules come with the [first-message template](agents.md).
- Before it proposes, the run records a **discovery report** with
  `record_idea_discovery`: related functionality that already exists,
  feasibility, dependencies, alternatives, risks, open questions and a rough
  size. One per version of the idea, never changed; a new version needs a new
  one. Every reader of the project sees it on the initiative's page and over the
  API.
- The run asks with `ask_idea_questions` or proposes with
  `propose_idea_breakdown` ([MCP](mcp.md)), or with the
  [initiative's API calls](api.md#planning-an-initiative). Other agents cannot,
  and no agent can accept or refuse. Accepting adds the cards to the initiative.
- A proposal flags **possible duplicates**: a new task whose title is the same
  as, or shares most of its significant words with, an existing card of the
  project, and an idea nothing was delivered for yet whose title repeats the
  name of an initiative that is no idea, or of a delivered idea's. The matching
  compares words only. The flags are shown on
  the proposal for the person who decides and fail nothing.
- Settle time, limits, budgets, confirmation and pauses apply as for any link.
  The idea's own limit of three failed proposals per version applies too.
- A run the link started that fails, is interrupted or canceled, or ends without
  asking or proposing while the idea still waits is recorded on the idea as
  `planner_attention` (the run, what happened, the run's reason) with an
  `idea.planner_needs_attention` event, and shown on the initiative's page and
  in the initiatives list. It is not started again by itself. The owner or an approver uses
  **Plan again** on the page or [over the API](api.md#ideas), which the link
  follows like an approval. A run that proposed is not recorded, also when its
  proposal failed the check: that sends the idea back and the link follows on
  its own.
- Turning on a workflow with a planner link asks it to plan every idea of the
  project that already waits (`idea.planning_requested`), since the engine reads
  only the events after it was turned on.
- After delivery an idea gets an **evaluation note** comparing the outcome with
  its requirements ([API](api.md#post-apiv1projectskeyideasnumberevaluation)).
  A run whose node has `plan_ideas` may propose one with `evaluate_idea`; it
  counts once the owner or an approver confirms it. The owner or an approver may
  also write one on the initiative's page, which is confirmed at once.

## The plan

A workflow with `plan_label` and `plan_document` has a plan: the cards of the
project that carry the label and are not archived, and the planning document.
Reading one workflow (REST and MCP `get_workflow`) shows it as `plan`:
`version`, a hash, and `cards`, their keys.

The version differs whenever one of these does:

- which cards are in the plan, and each one's title, description and state
  type;
- the blocking links to or from those cards, and the state type and archiving of
  the cards at both ends, inside the plan or not;
- the planning document's title, text and archiving;
- which label and document the workflow names.

Comments, other labels, assignees and the order of cards leave it as it is. A
plan put back as it was has its earlier version again.

A person who has looked at the plan can accept it as validated:
`POST /api/v1/projects/{key}/workflows/{name}/plan/accept` with the `version`
they read (see the [API](api.md)). `plan.validated` then shows that version, who
accepted it and when. It stays when the plan changes, so a `version` other than
`validated.version` is a plan nobody has accepted. Accepting is a
`workflow.plan_accepted` event; it does not resume a paused workflow.

### The validator

One node with `"validator": true` checks the plan for the engine, so a stronger
agent can be chosen for it. The workflow needs a plan, the node's `rights` are
`read` and at most `comment`, it does not batch, and no link leads to or from
it.

```json
{ "key": "check-plan", "role": "Plan validator", "agent": "check-bot",
  "validator": true }
```

- When a due link would hand out work (`start_node`, `delegate`, or a comment
  that mentions an agent) and `version` is not `validated.version`, the engine
  starts the validator instead, on that link's card (a `workflow.plan_check`
  event). Until that run has ended the workflow decides no firing; further
  events join the pending ones. A check that cannot start (its agent is off,
  the card has an active run) refuses the link.
- The validator's first message is the node's `message` followed by the version,
  the planning document, the plan's cards, what to look for, and how to answer.
  The last non-empty line of its final answer is the verdict: `PLAN_OK`, or
  `NEEDS_REPLAN: <reasons>` with the reasons on that one line.
- `PLAN_OK` from a successful run records the version the check was given as
  validated, by the validator's user (`workflow.plan_validated`). The held
  firings are then decided as usual. A plan that changed meanwhile is checked
  again.
- `NEEDS_REPLAN` pauses the workflow (`automatic` is `plan_check`) with the
  reasons, comments them on the plan cards they name by key, else on the card
  the check ran on, and notifies every enabled owner and member. These comments
  set off no link, and `@` is taken out of the reasons. A workflow that a person
  or the workflow itself has paused keeps that pause (`workflow.replan_needed`);
  an [agent's pause](#pausing) becomes this one. The planning document gets no
  comment: documents have none.
- A run that ends any other way, one without a verdict included, pauses the
  workflow the same way. An interrupted run, as after a server restart, is
  asked again, and so is one canceled while the workflow is paused.
- After a resume the next due link asks again, unless a person has accepted the
  version.
- What the workflow itself changes asks for no new check: when its runs, runs
  they hand on, or its links' board actions change a plan whose validated (or
  being checked) version was current, that version follows the plan. Everyone
  else's changes ask again.
- The check's run counts in the budgets per day and sets no link off. It is not
  a step of the card.

A run of a workflow records `plan_version`, the validated version when it was
started (for the validator's run, whose `link` is empty, the version it checks).
It is part of `workflow_step` and shown on the run's page. Without a validator
nothing is held back for an unvalidated plan. A check on a timer is not
supported yet.

## The engine

Start the server with `AURORA_WORKFLOW_ENGINE=1` to follow the links of nodes;
with any other value, or none, only [action blocks](#action-blocks) run, and
links that start agent steps do nothing: no batching, planner or plan check
timing of theirs runs either, except what a block itself asks for. The setting
stays off by default: agent steps are unfinished, and not every loop can be
traced to its start (see [Limits](#limits) and [Known gaps](#known-gaps)). With
it off, [automatic pauses](#automatic-pauses) apply to workflows that have a
block.

- It reads the event log with its own cursor, and never acts on events written
  before the workflow was last turned on.
- A link with `from` matches the end of a run that node started, or something the
  node's agent did on a card whose latest run of the workflow is that node's. A
  run handed on to another agent is not a node's work.
- A match waits `settle_seconds`. Further matches of the same link on the same
  card join it; the due time does not move.
- When due, the engine looks at the board as it is. Nothing happens, and the
  reason is recorded, if the workflow is off, the card was archived, moved
  (closing is a move) or reassigned, the condition no longer holds, a person has
  closed the card since the newest matched event, or, for a run event, the card
  has a newer run or a person has closed it (also while the run was going).
- `start_node` starts the node's agent with the node's context and its `message`
  (the `workflow.message` template variable; put in front of a template that does
  not use it). The usual queue, budgets of the agent and area holds apply. A card
  that already has an active run refuses the start, except of a
  [triage](#triage) node, which waits.
- The run records the workflow, version, node, link and round.
- **What a node's run starts from.** Like [any run of the
  card](agents.md#continuing-earlier-work), from the newest revision of the
  card's open change, so it has the commits of the step before it, whichever
  agent made them. Its first message names that revision, the agent and run that
  made it, and the workflow step that started this run. Only commits are handed
  on: files a successful step left uncommitted stay in its working copy. A card
  with no open change starts from the base branch. The same holds between this
  server and workers; a commit made on another machine must be where the next
  one can fetch it, else the run fails (see the link above).
- The other actions change the board as the agent of the link's node (`to`, else
  `from`), with the rules for agents: see [Board actions](#board-actions). A link
  with neither is an [action block](#action-blocks).
- A link with `requires_confirmation` waits for a person: see
  [Confirmation](#confirmation).
- A `start_node` link to a batching node adds to its next batch instead: see
  [Batching](#batching).
- A node's `rights` and `scope` limit its run and the engine's actions: see
  [Rights and scope](#rights-and-scope).
- Each decision is a `workflow.fired`, `workflow.skipped`, `workflow.refused` or
  `workflow.waiting` event. A stop at a limit is a `workflow.refused` event with
  the state `stopped_limit`.

### Batching

A node whose `batch.mode` is `count` or `window` takes several results in one
run.

- A due `start_node` firing that passes the checks (the board, the node's scope,
  the limits, a confirmation) waits for the batch. It stays `pending` with the
  reason "waiting for a batch" (a `workflow.batched` event), stored in the
  database, so a restart keeps it. Later matches of the link on the card join
  the waiting item, unless a person confirmed it: then they make another.
- A batch starts when `count` items are waiting, or when `window_seconds` have
  passed since the oldest began to wait and at least one is there. Without a
  window, fewer than `count` items wait without a time limit.
- While a batch run of the node is queued or going, new results wait for the next
  batch. A batch takes the oldest items, never more than the cap.
- Each item is checked again when the batch is about to start. One that no longer
  passes (say its card was closed, moved, reassigned or held) leaves the batch
  and is recorded like any firing that did not act. A [plan
  check](#the-validator) is asked for here.
- One run starts, on the card of the oldest item that has no active run; while
  every card has one, the batch waits. Its first message is the node's `message`
  followed by each item's card, commit and handoff. The commit is the newest one
  recorded by the run whose end set the item off (else by the card's latest run
  with a working copy); the handoff is that agent's last comment on the card
  (else any agent's), cut if long.
- Every item's firing becomes `fired` with that run, which counts once in the
  budgets and takes the highest round of its items.
- The first message ends by asking for one line per item, as the last lines of
  the final answer: `ITEM <number>: DONE` or `ITEM <number>: FAILED <why>`. The
  number is the item's in that message.
- When the run has ended, each item is marked done or failed, in its firing's
  reason and as a `workflow.item_done` or `workflow.item_failed` event. A failed
  line wins over a done line for the same item. An item without a line is failed,
  and so is every item of a run that did not succeed (canceled and interrupted
  ones included), whatever it printed. Items are marked when the engine reads
  the run's end.
- Each failed item goes back along `failed_link`, on its own card: a firing of
  that link, decided like any other when due, so its condition, settle time,
  limits and confirmation apply, and a card closed during the batch run is left
  alone. Card and run fields of its condition mean the item's card and the batch
  run. The link's `on` is ignored: only a failed item follows it. Without a
  `failed_link`, a failed item is only marked.
- A done item is only marked. The run's own end is an event of the card it runs
  on only: the node's other links match it there if that card's item is done, and
  match nothing if it failed. What the node's agent does during the run matches
  as usual.
- `delegate` links to a batching node are refused.
- Turning the workflow off ends the waiting items as `skipped_stale`; removing
  the node's batching starts them one by one.

### Pausing

A workflow that is on can be paused, with a reason, and resumed:
`POST /api/v1/projects/{key}/workflows/{name}/pause` and `.../resume` (see the
[API](api.md)). Reading the workflow shows who paused it, when and why. The pause
is stored in the database, so it survives a restart.

- A person may pause and resume. An agent with `manage_workflows` in its
  projects may pause, and may resume only a pause an agent made, its own or
  another agent's (a node's run also needs that right). Resuming a person's pause
  or an [automatic](#automatic-pauses) one is `403`. Extensions may do neither.
  Only the owner may pause a workflow that [runs a test](#running-a-test).
- People stay in charge: when a person pauses a workflow an agent has paused, or
  the workflow then pauses itself, the pause takes the new author (none for an
  automatic one), reason and time, so no agent can end it. It still holds, and a
  resume still lists, everything since the agent's pause began.
- While paused the engine decides no firing of the workflow, so it starts no run
  and creates, moves, delegates and comments nothing. Events are still matched:
  those of the same link and card join one pending firing, also for a link with
  no settle time. A confirmed firing waits too.
- Runs that are going finish. With `stop_runs`, which only a person may send,
  they are canceled like any canceled run.
- Queued runs of the workflow, and runs its work hands on meanwhile (see
  [Rights and scope](#rights-and-scope)), stay `queued`. The pause does not
  count towards the longest queue wait. Such a run is the card's active run
  until it is canceled or the workflow is resumed.
- Resume answers with the held firings and runs, and with what changed since the
  pause began: the changes of cards (created, edited, moved, archived or
  unarchived) and of the plan document, by anyone, the newest 200. Each firing is
  then decided like any due firing, against the board as it is: a card closed,
  moved or reassigned since the newest matched event is skipped. One whose settle
  time has not passed waits it out.
- Pausing a paused workflow otherwise changes nothing. Turning it off keeps the
  pause, and a paused workflow cannot be deleted (`409`).
- Events: `workflow.paused` and `workflow.resumed`.

### Automatic pauses

A workflow that is on pauses itself when:

- **people are busy:** `burst.changes` changes by people to the cards of the
  project (created, edited, moved, archived or unarchived) fall within
  `burst.window_seconds`. Comments, links and documents do not count;
- **the plan changes:** a person edits or restores a revision of
  `plan_document`;
- **a card in flight is taken away:** a person moves it into a completed or
  canceled column, or changes its assignee, while a run of the workflow on it is
  queued or going. A pending firing is not in flight: it goes stale as usual.
  Held cards are ignored, and archiving counts only towards a burst.

Only what people do counts, not what agents, automations, extensions or imports
do. The engine notices as it reads the event log; with `AURORA_WORKFLOW_ENGINE`
unset it looks only at workflows that have an [action block](#action-blocks).
The change that sets a pause off is held like any later one.

The pause is like one a person makes, except that it has no author. Its reason
starts with `automatic:` and says what happened; the `workflow.paused` event also
has `automatic` (`burst`, `plan_document`, `card_closed`, `card_canceled` or
`card_reassigned`) and `changes`, the ids of the events behind it. Every enabled
owner and member is notified. Runs that are going are not canceled.

A workflow that a person or the workflow itself has paused is not paused again:
its reason stays and nobody is told twice (a [plan check](#the-validator) that
fails still tells people). An agent's pause is [taken over](#pausing), and
people are told. After a resume only newer changes count. Only a person may
resume an automatic pause.

A [plan check](#the-validator) pauses too, with `automatic` set to
`plan_check`.

### Held cards

With `hold_label` set, a card carrying that label is held: the workflow ignores
it until the label is removed.

- Events on a held card match no link. They are not kept: release does not
  replay them. Removing the label is itself an `issue.updated` event, matched as
  usual.
- A firing that falls due while its card is held, a confirmed one included, ends
  as `skipped_stale` ("the card is held"). One that falls due after release is
  decided like any other.
- Queued runs of the workflow on the card, and runs its work hands on there, stay
  `queued` and do not expire. Runs that are going finish.
- Other workflows are not affected unless they choose the same label.
- Anyone who may edit the card's labels can hold or release it. A node's run may
  not (see [Rights and scope](#rights-and-scope)).
- If the label is deleted, nothing is held, and the workflow refuses to act until
  its definition is corrected.

### Confirmation

When a link with `requires_confirmation` is due and would act, it becomes
`waiting` instead. Every enabled owner and member gets a notification, and the
card's page shows what the link wants to do, with **Confirm** and **Reject**
buttons. Over the API, with the firing id from the notification (`firing_id`):

| Method | Path under `/api/v1` | Effect |
|---|---|---|
| POST | `/projects/{key}/workflows/firings/{id}/confirm` | The link may act. |
| POST | `/projects/{key}/workflows/firings/{id}/reject` | Nothing is done: the path stops. |

- Only a person may answer: agents and extensions get `403`. There are no
  per-project memberships, so any owner or member may. A firing of another
  project is `404`.
- Both answer `200` with `{id, workflow, link, issue, action, state, reason}`. A
  firing that is not waiting is `409`. A repeated request id gets the first
  answer and changes nothing.
- Confirming makes the firing `pending` (a `workflow.confirmed` event). The
  engine then decides it like any due firing, with the same checks of the board,
  the condition and the limits: if the card was closed, moved or reassigned since
  the matched event, it ends as `skipped_stale`. Otherwise it acts once. With the
  engine off, the firing of a node's link stays pending until the engine runs; a
  block's is decided.
- Rejecting ends it as `rejected` (a `workflow.rejected` event). Later events
  are decided, and asked about, again.
- One question per link and card: a newer waiting firing makes the older one
  `skipped_stale`. Later events never join a confirmed firing.
- A waiting firing has no time limit. One whose workflow was turned off or whose
  card changed is only found stale after it is confirmed.

### Rights and scope

The key of a run a node started may do only what the node allows, on every API
and MCP call. This takes away from the agent's own permissions and never adds to
them. The node counts as it was when the run was set off **and** as it is now: a
right removed during the run is gone at once, one added does not count, and when
the workflow or the node is deleted the run may only ask who it is
(`GET /api/v1/auth/me`, `get_current_user`).

| Right | Calls it allows |
|---|---|
| `read` | Reading projects, cards, comments, documents, search, events and runs. Without it nothing can be read. |
| `comment` | Adding, editing and deleting comments. A move with a `note` needs it too. |
| `move` | Moving a card. |
| `create_cards` | Creating a card. |
| `delegate` | Changing a card's assignee, and nothing else in the same call. Also needed for a new card with an assignee, and for a comment, note or description that mentions an agent. |
| `triage` | The [triage](#triage) call on a card, which edits, links, creates and moves what its outcome says. Only for the project's triage agent, and not for a node with a card or label scope. |
| `removal_review` | The `review` step of a card's [removal](#removal-review), which only attaches options. Not for a node with a card or label scope. |
| `manage_automations`, `manage_workflows`, `manage_contexts` | The calls on automations, workflows and contexts (reading those of automations and workflows included). |

Every other call is refused, whatever the rights: editing a card's title,
description or labels, links (both outside the triage call), archiving, writing documents or areas, webhooks,
keys, agents, projects, dashboards.

- `scope.projects` leaves only those of the agent's projects.
- With `scope.cards` or `scope.labels` set, the run may read the project's set-up
  (the project, its columns, issue types and labels) and call on single cards in
  the scope: read one and its comments, comment, move, delegate. A card must
  satisfy every list that is set. Lists, search, events, documents, runs and
  creating cards are refused, and an answer about a card leaves out its links,
  children, parent and documents. Text of comments and descriptions is shown as
  written, even where it names other cards.
- A refused call is `403` (over MCP a tool error starting `403:`) naming the
  workflow, the node and the missing right or the scope. It is recorded as a
  `run.access_refused` event on the run, once per run and reason.
- The engine does not act on a card outside the node's scope, a start included:
  the firing is `refused`, and the card gets that comment. A node with a card or
  label scope creates no cards.
- A run that this run sets off itself, by a mention or an assignment (which needs
  `delegate`), keeps this node's limits, whichever agent it is, its own
  included, and hands them on in turn. The node counts as it was when that run
  was set off, no wider than the run that set it off was then, and as it is now.
  When the workflow or the node is deleted, such a run may only ask who it is.
- The same holds for a run an automation starts, by `start_agent`, an assignment
  or a mention, in answer to something this run did, to the end of this run, or
  to a board action of the workflow.
- Such runs are runs of the workflow: they record the node, link and round of the
  run that set them off, count against the budgets, and what they do is on its
  path, so the round limits hold. A link with `from` matches their end, or what
  their agent does, only if the node's agent ran them.
- A run started by a workflow link has the limits of the link's node only. A run
  a person starts by hand, mention or assignment included, is not limited unless
  an automation answering a limited run started it.

### Board actions

- What follows is for links with a node; see [action blocks](#action-blocks) for
  the others.
- The node needs the right for the action: `create_cards` for `create_card`,
  `delegate`, `comment` or `move`. It must hold it both when the event is matched
  and when the firing is due; otherwise the firing is `refused`, naming the node
  and the right, and the card gets that comment. A node without `rights` has only
  `read`, so it takes no board action. `start_node` needs none.
- `create_card` makes a card in `column_id` with the link's title and
  description, as written, and the type of the card whose event matched. The new
  card shows "Created by workflow X, node Y" on its page.
- `delegate` assigns the card to the node's agent, which starts it the way any
  assignment does, with the ordinary first message.
- `comment` adds the link's text. A mention in it works as usual.
- A run started by what a board action wrote (by the delegation, a mention, or
  an automation answering it) is the workflow's run: it records the workflow,
  version, node, link and round, budgets count it, and what its agent does is on
  the same path. A link with `from` matches the end of such a run only if the
  node's agent ran it.
- `move` moves the card to the end of `column_id`. The completion policy applies;
  a card that needs a person's confirmation is marked ready for them.
- A refused action is `refused` with the reason and is not retried. The card gets
  one comment per reason (for a confirmation, the usual refusal comment, once
  while the card waits). The workflow's own comment sets off no link and no
  automation rule; the usual refusal comment is not covered by this. Later
  events are decided again.
- A board action that changes the card's column or assignee makes other firings
  still waiting on that card stale.
- `caps.cards_per_run` limits the cards created on one path that grew out of the
  same first match, `caps.cards_per_day` those of the workflow in the last 24
  hours. The link caps are not enforced yet.

### What shows where a run came from

- The run page says "Started by workflow X: node Y via link Z (round n)".
- The card's page says "Workflow X: at node Y (run N)" for each workflow that
  started a run on it, taken from the latest such run, queued or finished. A
  board action starts no run itself, so it does not move this.
- The API has the same: `workflow_step` on a run and `workflow_steps` on a
  single issue (see the [API](api.md)).
- A deleted workflow keeps its node, link and round; only its name is gone.
- What the links did, and why they did not act, is the workflow's activity:
  `GET /api/v1/projects/{key}/workflows/{name}/activity` or the
  `list_workflow_activity` tool, for whoever may read the workflow. A firing on
  a [completed initiative](#completed-initiatives) has no card yet, so its
  `issue` reads `initiative <name>` until it has made one.

### Limits

Limits are checked when a link is about to act, against the workflow as it is
then. A run records its round: the links followed to reach it, itself included.

- An event a board action wrote is on that action's path, whichever workflow
  reads it, so two workflows cannot feed each other without end.
- Any other event is traced to what caused it: the run of a `run.*` event;
  otherwise, unless a person did it, the runs the acting agent had going (the one
  on this card, else any of them, so a card it just made is on the path too), or,
  with none, the card's latest workflow run if no person has changed or commented
  on the card since that run was created; and the latest board action on the card
  with no person's change or comment after it. The longest of these paths counts,
  whichever workflow it started in. What a person does starts afresh.
- A link is followed at most `round_limit` times (its own, else the workflow's)
  on one such path. With neither, the limit is the largest of 10 and any
  `round_limit` in the workflow. Board actions have round limits but no run
  budgets, except those that start a run: `delegate`, and a `comment` that
  mentions an agent. A run still to be started counts already.
- A run budget must cover every run a board action would start, such as one for
  each agent its comment mentions. If it does not, nothing is written and the
  firing is `stopped_limit`. A new card's description starts no run by
  mentioning an agent.
- `max_runs_per_day` and `max_cost_micros_per_day` count the workflow's runs
  created in the last 24 hours; the `per_workflow_run` limits count the runs
  that grew out of the same first match. Costs are what agents have reported so
  far, so a run still going, or one that reports none, adds nothing.
- At a limit only that path stops: the firing is `stopped_limit`, and the card
  gets one comment per limit, written by the automation user and mentioning a
  person assigned to the card. The comment sets off no link and no automation
  rule, so nothing in the server starts a run in answer to it. Raise the limit
  to allow later matches; the stopped firing is not retried. See
  [Waiting for a person](#waiting-for-a-person).
- A hand-on is not a link: it adds no round, and no budget refuses it. The
  budgets count its run, so they stop the next link that would start one. Agents
  that only hand a card to each other, with no link between, are stopped by their
  own budgets and queues, not by the workflow.
- **Not traced:** work that leaves the card and is neither a run's nor an
  automation's, such as an extension or a webhook receiver answering with a key
  of its own by making a new card, starts a new path, so no round limit stops a
  loop of that kind. A daily budget stops it only where it starts the workflow's
  runs, and a creation cap only where the workflow itself creates the cards:
  cards an agent creates are not counted.

### Waiting for a person

A stop at a limit leaves a marker on the card, "Waiting for a person: <limit>",
and gives every enabled owner and member a notification (kind `workflow_limit`,
with the `firing_id`). The card also shows a "Waiting for a person" chip on its
page, on the board and in an initiative's list of issues; search results do not.
The chip on the board and in the list names each workflow and limit in its
tooltip and for screen readers. While a card has a marker for a workflow and limit,
further stops for the same two add neither a marker nor a notification.

The marker stays until one of these:

- a person changes the workflow's definition, to raise the limit. Later matching
  events are decided against the new limits; the stopped firing is not retried.
  Every open marker of that workflow goes, whatever was changed. An edit by an
  agent or extension leaves them, and so does turning the workflow off or on;
- the workflow is deleted;
- a person dismisses it, with **Dismiss** on the card's page or
  `POST /api/v1/projects/{key}/workflows/firings/{id}/dismiss` (a
  `workflow.dismissed` event). A later stop marks the card and notifies again.

Only a person may dismiss: agents and extensions get `403`. A firing of another
project is `404`, one without an open marker `409`. The call answers `200` with
`{id, workflow, link, issue, action, state, reason}` and takes a request id.

## Known gaps

Agent steps are off unless `AURORA_WORKFLOW_ENGINE=1` is set. These are open.

**What it does not do**

- `caps.links_per_run` and `caps.links_per_day` are accepted and not enforced.
  No board action makes a card link, and a node's run may make one only through
  the [triage](#triage) call, which these caps do not count.
- No budget refuses a hand-on, and agents that only hand a card to each other are
  not stopped by the workflow. A handed-on assignment counts only once its run
  exists, so a link acting in that short gap can miss it.
- Some loops are not traced: see [Limits](#limits).
- Automation rules ignore only the comments about limits and refused links. They
  can still answer the confirmation refusal comment and the plan check's
  comments, and no budget refuses a run started that way.
- A pause stops the engine, not the agents: a run that is going can still move or
  create cards with its own rights, and runs the engine cannot trace to the
  workflow still start.
- There is no timed plan check, and the planning document gets no comment.
- Batching: a done item on another card than the run's is only marked, an agent
  that gets a card back is not told why in its first message, and failed items
  are not sent back if the workflow is off when the engine reads the run's end.
- Removal review: if the card is moved or reassigned while the review waits, no
  review starts; a run that ends without a report leaves the request open; and a
  choice to wait for or stop the card's runs, made while the review runs,
  includes the review.
- In the activity, a firing that further events joined after a rename shows the
  old name beside the newer version, and `run_id` is set only for `start_node`
  links and `start_agent` blocks.
- The pages have no pause or resume button, and the on/off switch drops unsaved
  changes.

**Idea planning**

- The initiative's page shows the proposal with accept and refuse, the difference after
  an edit, the open questions with an answer form and the question about a
  dropped idea's open cards (see [Ideas](api.md#ideas)). Proposing and asking
  have no form there; they are in the API and MCP only.
- A planner run that ends while no workflow is on is not recorded on the idea:
  the engine skips the events of that time. Turning a planner workflow on plans
  the waiting ideas again anyway. Editing a workflow that is on so that it gains
  a planner link does not.
- Plan again has no MCP tool.
- No link starts a run when an idea is delivered: an agent proposes an
  evaluation only from a run some other link started.
- A planning card is never moved or closed, automation rules can act on it, and
  when it cannot be made (no person caused the event, or the board refuses the
  card) nothing is recorded.
- Changed tasks skip the readiness checks; only new tasks are tried against
  them.
- New tasks can depend only on other new tasks of the same proposal, not on
  existing cards.

**What no test covers**

- Planning again through a planner run after a refusal or an edit of a planned
  idea; a planner node's key making REST calls; an agent with a single context.
- No test uses a real agent program; the process tests use a stand-in.
- A label scope refusing the engine's board actions (a card scope is tested).
- A server kill during a refused board action, during a plan check, while batch
  items are marked, or around the runs automations start for a node run.
- In the activity over the API: the states other than `fired` and
  `stopped_limit`, and a call by a node's run.
- `workflow_step` in the MCP run tools.
- An automation answering a board action, and the per-workflow-run budgets
  counting handed-on runs.
- The plan validator through the real runner, and the workflow's own changes
  asking for no new check.
- `stop_runs` ending a live agent process.
- A failed batch item whose link meets a pause, a confirmation or a limit.
- Template updates over the API or MCP, and the starter's chain from planner to
  tester.

## What is refused

Every problem is reported with its path, such as `nodes[1].agent`:

- an unknown agent, or one not registered for the project;
- an unknown or archived context (see `create_context`);
- rights or a scope wider than the agent's own;
- a node, other than the validator, that no chain of links starting at a link
  without `from` reaches;
- a second validator, a validator without a plan, with other rights than `read`
  and `comment`, with batching, or with a link to or from it;
- a link to or from an unknown node, or an action that needs `to` without it;
- a cycle in which no link has a `round_limit`, when the workflow has none
  either. A link without `from` on a `run.*` event that starts a run counts as
  a cycle;
- a link on `initiative.completed` with a `from`, an action other than
  `create_card`, no `to` or a condition on a card's field;
- `assign`, a label action or `start_agent` on a link with a `from` or `to`, a
  block that would trigger itself, a workflow with no node and no link;
- two `start_agent` blocks applied together;
- a missing budget, duplicate keys, an unknown event, a bad condition, a column
  of another project and exceeded size limits.

A definition is checked when it is saved and again when it is turned on, because
agents and columns can change in between.

## Versions, on and off

A new workflow is off, at version 1. Every edit that changes the definition
raises the version; an edit names the version it started from and is refused
(`409`) if the workflow has changed since. Turning a workflow on or off keeps the
version.

Before [action blocks](#action-blocks), a link with neither `from` nor `to` that
moved, commented or created a card was refused when due. The upgrade that brought
them switches off each workflow that was on and has such a link, so that it does
not start acting by itself. The workflow says why (`off_reason`, also on the
pages) until a person turns it on again; then the link acts. What those links had
matched and not yet done is skipped. Workflows made or turned on after the
upgrade are not touched.

Before action blocks ran with the engine off, a server without
`AURORA_WORKFLOW_ENGINE=1` did nothing for them. The first start after that
upgrade, without the setting, switches off each workflow that is on and has an
action block, with the reason in `off_reason`, and skips what blocks had matched
and not done. With the setting they were acting already and are left alone.

## Templates

A workflow can be taken to another project as a template: one JSON file.

`GET /api/v1/projects/{key}/workflows/{name}/template` (MCP
`export_workflow_template`) writes it. The query may set `name`, `version`
(1-1000000000) and `description`; otherwise they are the workflow's own. Over
MCP the name is `template_name`.

```json
{
  "format": "aurora.workflow-template",
  "format_version": 1,
  "name": "build",
  "version": 2,
  "description": "Build, then check",
  "roles": ["Builder", "Validator"],
  "workflow": { "budget": {}, "nodes": [], "links": [] }
}
```

`workflow` is the definition without its name, description and `plan_document`.
Nodes have their `role` and no `agent`. What names something of the project is
written as a reference:

| In the definition | In the file |
|---|---|
| a column id | `{"$column": {"state_type": "started", "nth": 0}}`: the first column of that state type, counting from 0 in board order |
| a label id | `{"$label": "name"}` |
| an issue type id | `{"$type": "name"}` |
| `run_agent`, `run_agent_id`, `assignee_id` or `actor_id` naming an agent, in a condition or an action block, and a `start_agent` block's `agent` | `{"$agent": "role"}`, `{"$agent_id": "role"}`, `{"$agent_user": "role"}` |
| the project in a node's `scope.projects` | `"$own"` |

An agent that only an action block starts or assigns gets a role of its own,
`Agent of <link key>`, which the import maps like any other. A `start_agent`
block with a `context` cannot be exported, nor a block that assigns a person.

A `send_webhook` block's webhook is written as `{"$webhook": "name"}`, and the
file lists the names in `webhooks`. The import says which webhook of the project
takes each one, as `"webhooks": {"name in the file": "name here"}`, and is
refused with the unmapped names and the project's webhooks otherwise. An update
keeps the webhook a block already has.

The export reads no keys, agent settings, runs or activity. Text shaped like an
Aurora API key is replaced by `aur_[redacted]`; **other secrets typed into a
message, a comment or a title are not recognised**, and text is otherwise copied
as written, issue keys and mentions included, so read a file before sharing it.
The export is refused, naming the place, for a card or another project in a
scope, a condition naming a person or an agent that fills no node, and a number
compared with a `payload.` field.

`POST /api/v1/projects/{key}/workflow-templates/import` (MCP
`import_workflow_template`) saves the file as a workflow of a project (or
[updates](#updates) one):

```json
{ "template": {}, "name": "build", "plan_document": 7,
  "roles": { "Builder": "builder-bot",
             "Validator": { "create": { "name": "check-bot", "command": "agent" } } } }
```

- `roles` gives every role of the nodes and blocks (ignoring case) an agent of the project,
  or registers one: `create` takes the fields of
  [registering an agent](api.md), adds the project to its list, and is the
  owner's alone. Nodes with the same role get the same agent.
- With a role left out the import is refused, listing the unmapped roles and the
  project's agents.
- A column is the `nth` of its state type, or the last one when there are fewer.
  Labels and issue types are found by name; a missing one refuses the import.
- A node with a `context` gets `create_context: true`.
- `plan_document` is required when the template has a `plan_label`.
- `name` defaults to the template's, and must be free in the project.

It answers `201` with `{workflow, template, template_version, created_agents,
update}`, `update` being `null`. The workflow is new, off, at version 1, checked
like any other, and the project's own: editing it changes no other workflow and
no template file. A refused import registers no agent.

### Updates

The project remembers the template name and version each imported workflow came
from, and the file. Importing a file of the same template name (ignoring case)
with a **higher version** than a workflow of the project took does not make
another workflow. It answers `200`, writes nothing and offers the update:

```json
{ "workflow": {}, "template": "build", "template_version": 2,
  "created_agents": [],
  "update": { "from_version": 1, "applied": false, "workflow_version": 3,
              "edited_here": true, "unmapped_roles": ["Tester"],
              "differences": [
                { "path": "workflow.nodes[check].message",
                  "before": "", "after": "Check twice." } ] } }
```

- `differences` compares the newer file with the one imported before; nodes and
  links are matched by `key` (a change of order alone is not shown), and `null`
  stands for absent.
- `edited_here` says the workflow was edited in the project since it took the
  earlier file. **Applying replaces those edits**; they are not merged and not
  listed.
- Send the same import with `update` set to `workflow_version` to apply it. The
  definition is replaced by the file's, under the rules of an edit: refused
  (`409`) if the workflow changed since, and only a person may update a workflow
  that is on. It keeps its name, whether it is on, and its planning document
  unless `plan_document` is given. It answers `200` with `applied: true`.
- A role the workflow already has keeps its agent (the first such node's) unless
  `roles` says otherwise; new roles (`unmapped_roles`) need one.
- When several workflows can take the update, `name` chooses one. A `name` that
  none of them has makes a separate new workflow.
- The same or an older version is an ordinary import.

### The starter template

Aurora ships three templates: give `"starter"`, `"batch-check"` or
`"card-webhook"` as `template` (the last two are described
[below](#the-batch-check-template)). The starter's roles are
Coordinator, Planner, Splitter, Dispatcher, Builder, Validator and Tester. Moving
a card into an unstarted column starts the planner, and each successful run
starts the next role. A later Aurora with a higher version of it offers the
update as above.

#### Triage

The node `triage` (role Coordinator, context `triage`) works on cards that wait
in the wanted column of the [intake gate](api.md#intake-gate). It starts when a
card is created there or moved there, after the link's settle time (120 seconds);
a card moved on meanwhile is left alone. It starts again when a person
[changes the text](api.md#triage-again) of a card it has worked on.

- While the triage agent has a run going on a waiting card, the card shows
  "Being triaged".
- A link to a node with the `triage` right does not start on a card that has an
  active run: it waits for that run to end.
- If a person changes the text while the node works, its outcome is refused and
  the new text is triaged next.
- A card that waits [too long](api.md#cards-that-wait-too-long) notifies
  people, whether or not a workflow is on.

- Set the gate's `triage_agent_id` to the agent that fills the role. Without
  that, the agent cannot triage.
- Its first message is the node's `message`, edited per project like any other.
  It states the checks (`{{project.readiness_checks}}`), the project's rules
  (`{{project.rules}}`) and how to report.
- It reports one outcome with `triage_issue`: ready, questions, split,
  duplicate, backlog or reject, always with a reason (see the
  [API](api.md)). The card's original text is kept.

### The card-webhook template

It needs no agent: one [action block](#action-blocks) sends a webhook whenever a
card moves. An import names which of the project's webhooks takes the place of
`card-events`.

### The batch-check template

Use it to run the project's full checks once after a batch of work instead of
after every card. Import it with `"template": "batch-check"` and one role,
`Tester`, mapped to the agent you choose; it is saved turned off, and you turn
it on. Nothing starts until you do.

It has one node, `tester` (rights read, comment and create_cards), and one link
on `initiative.completed` that waits 60 seconds, then makes the card "Batch
check: <initiative name>" in the first unstarted column, in the initiative, and
starts the tester on it. (A link's card title and description may contain
`{{initiative.name}}`.) The node's message tells the agent to run the full
checks once, report what it ran in one comment on the card, create one card per
failure in the same initiative with the failing output, and fix nothing.

- **Rounds.** The failure cards are in the initiative, so when they and the
  check card are finished the initiative completes again and a new batch check
  is made: only because work was added. The template's `round_limit` is 3; the
  next completion is stopped and the people of the project are notified, so a
  person decides. Edit the workflow's `round_limit` to change it.
- The run budgets are 10 runs a day and 6 per workflow run.
- Choose an agent with the rights it needs to run your checks; the template
  does not give it any.

To keep agents from running the long suites on every card, put text like this in
the project's rules (the `{{project.rules}}` of every first message):

```text
Run only the quick checks of what you changed: formatting, the linter and the
tests of the crate or page you touched. Do not run the whole test suite or other
long checks on a card; the batch check runs them once when the initiative is
completed. If a long check fails later, a card is made for it.
```

## Removal review

The node `removal-review` (role Planner, context `removal-review`) starts when a
[removal request](api.md#removal-gate) is recorded, after the link's settle time
(120 seconds). A request decided meanwhile starts nothing. While the card has a
run in flight the review waits for it to end; if the card is moved or
reassigned meanwhile, the link is skipped and the request waits for a person.

- Its first message is the node's `message`, edited per project like any other.
  `{{removal.facts}}` gives the request, the linked cards, documents and
  initiative, the runs in flight and ended, and the plan version.
- It reports with `review_removal`: the options that hold for the card, each
  stored with the cards and links it would change, and the one it recommends
  with the reason. An option that does not hold refuses the call. The review
  adds the warnings to the options and writes a comment on the card for the
  person.
- If it cannot assess the request, it says so with `cannot_assess` and the
  reason, and the request goes back to people. A run that ends without either
  report leaves the request open; people are reminded of it.
- Nothing is carried out until a person chooses. The node's rights cover no
  move or archive, so those calls are refused.

## Who may do what

| | Person (owner, member) | Agent with `manage_workflows`, its projects | Extension with `workflows.manage` |
|---|---|---|---|
| read, check, export a template | yes | yes | yes |
| create, import a template | yes | yes | yes |
| register an agent in an import | owner only | no | no |
| edit or delete while off | yes | yes | yes |
| edit or delete while on | yes | no | no |
| turn on | yes | no | no |
| turn off | yes | yes | yes |
| pause | yes | yes | no |
| resume an agent's pause | yes | yes | no |
| resume a person's or an automatic pause | yes | no | no |
| cancel its runs with a pause | yes | no | no |
| accept its plan | yes | no | no |

Turning a workflow on authorises its agents, so it is left to a person. Everyone
else gets `403`. The MCP tools are not available to extensions.

## Events

`workflow.created`, `workflow.updated`, `workflow.enabled`,
`workflow.disabled` and `workflow.deleted` (for pauses see
[Pausing](#pausing)), each written in the same
transaction as the change, with the name, whether it is on, the version, the
nodes (key, agent, rights, length of the message) and the number of links. The
message text is never in the log. `workflow.arranged` carries only the name and
the number of stored positions. Webhooks do not send these events.
