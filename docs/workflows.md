# Agent workflows

An agent workflow says which agents of a project do what, and in which order.
It is saved data in the Aurora database (so backups include it), read and
written as one document over the REST API and MCP.

**The engine that runs workflows is not finished and is off by default.** Without
`AURORA_WORKFLOW_ENGINE=1` turning a workflow on changes nothing else. See
[The engine](#the-engine) for what it does and does not do yet.

It is not the dependency graph, which shows which issues block which.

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
      "batch": { "mode": "count", "count": 5, "failed_link": "again" } }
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
| `budget` | At least one of `max_runs_per_day`, `max_cost_micros_per_day`, `max_runs_per_workflow_run`, `max_cost_micros_per_workflow_run` (cost in millionths of a dollar). | required |
| `caps` | Most cards and links that nodes may create, per run and per day (0-10000). | 10, 50, 20, 100 |
| `nodes` | 1-30 roles. | required |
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
| `rights` | Any of `read`, `comment`, `move`, `create_cards`, `delegate`, `manage_contexts`, `manage_automations`, `manage_workflows`. The last three need the same setting on the agent. | `["read"]` |
| `scope` | `{projects, labels, cards}` narrowing what the node sees: project keys on the agent's list, label ids and issue numbers of this project. An empty list does not narrow. | no narrowing |
| `batch` | `{mode: none, count or window, count, window_seconds, failed_link}`. `count` needs `count`, `window` needs `window_seconds` (at most 7 days); `failed_link` names a link from this node. | `none` |

### Links

| Field | Meaning | Default |
|---|---|---|
| `key` | Unique among the links. | required |
| `from` | Node whose work the event belongs to. Absent: any event of the project. | none |
| `on` | Event kind, the same list as [automation triggers](automations.md). A label being added is `issue.updated` with a condition. | required |
| `condition` | The [automation condition grammar](automations.md). | `{}` (always) |
| `action` | `{"kind": "start_node"}`, `{"kind": "delegate"}`, `{"kind": "create_card", "title", "column_id", "description"?}`, `{"kind": "comment", "text"}`, `{"kind": "move", "column_id"}`. | required |
| `to` | Target node; required by `start_node` and `delegate`. | none |
| `requires_confirmation` | A person must confirm before the link acts. | false |
| `round_limit` | Rounds allowed through this link (1-1000). | none |
| `settle_seconds` | How long the link waits before it acts (0-86400). | 120 |

The whole definition is at most 128 KiB.

## The engine

Start the server with `AURORA_WORKFLOW_ENGINE=1`. It is still off by default:
the engine is unfinished, and not every loop can be traced to its start (see
[Limits](#limits)).

- It reads the event log with its own cursor, and never acts on events written
  before the workflow was last turned on.
- A link with `from` matches the end of a run that node started, or something the
  node's agent did on a card whose latest run of the workflow is that node's.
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
  that already has an active run refuses the start.
- The run records the workflow, version, node, link and round.
- Not supported yet, and refused with a reason: actions other than `start_node`,
  `requires_confirmation`, and batching nodes. A node's `rights` and `scope` do
  not yet narrow its run: it has the agent's own.
- Each decision is a `workflow.fired`, `workflow.skipped` or `workflow.refused`
  event. A stop at a limit is a `workflow.refused` event with the state
  `stopped_limit`.

### Limits

Limits are checked when a link is about to act, against the workflow as it is
then. A run records its round: the links followed to reach it, itself included.

- An event is traced to the workflow run that caused it: the run of a `run.*`
  event; otherwise, unless a person did it, the run the acting agent had going,
  or the card's latest run of the workflow if no person has changed or commented
  on the card since that run was created. What a person does starts afresh.
- A link is followed at most `round_limit` times (its own, else the workflow's)
  on one such path. With neither, the limit is the largest of 10 and any
  `round_limit` in the workflow.
- `max_runs_per_day` and `max_cost_micros_per_day` count the workflow's runs
  created in the last 24 hours; the `per_workflow_run` limits count the runs
  that grew out of the same first match. Costs are what agents have reported so
  far, so a run still going, or one that reports none, adds nothing.
- At a limit only that path stops: the firing is `stopped_limit`, and the card
  gets one comment per limit, written by the automation user and mentioning a
  person assigned to the card. The comment sets off no link. Raise the limit to
  allow later matches; the stopped firing is not retried.
- **Not traced:** work that leaves the card and the agent's run, such as an
  automation that makes a new card, starts a new path. Only the daily budgets
  stop a loop of that kind.

## What is refused

Every problem is reported with its path, such as `nodes[1].agent`:

- an unknown agent, or one not registered for the project;
- an unknown or archived context (see `create_context`);
- rights or a scope wider than the agent's own;
- a node that no chain of links starting at a link without `from` reaches;
- a link to or from an unknown node, or an action that needs `to` without it;
- a cycle in which no link has a `round_limit`, when the workflow has none
  either. A link without `from` on a `run.*` event that starts a run counts as
  a cycle;
- a missing budget, duplicate keys, an unknown event, a bad condition, a column
  of another project and exceeded size limits.

A definition is checked when it is saved and again when it is turned on, because
agents and columns can change in between.

## Versions, on and off

A new workflow is off, at version 1. Every edit that changes the definition
raises the version; an edit names the version it started from and is refused
(`409`) if the workflow has changed since. Turning a workflow on or off keeps the
version.

## Who may do what

| | Person (owner, member) | Agent with `manage_workflows`, its projects | Extension with `workflows.manage` |
|---|---|---|---|
| read, check | yes | yes | yes |
| create | yes | yes | yes |
| edit or delete while off | yes | yes | yes |
| edit or delete while on | yes | no | no |
| turn on | yes | no | no |
| turn off | yes | yes | yes |

Turning a workflow on authorises its agents, so it is left to a person. Everyone
else gets `403`. The MCP tools are not available to extensions.

## Events

`workflow.created`, `workflow.updated`, `workflow.enabled`,
`workflow.disabled` and `workflow.deleted`, each written in the same
transaction as the change, with the name, whether it is on, the version, the
nodes (key, agent, rights, length of the message) and the number of links. The
message text is never in the log. Webhooks do not send these events.
