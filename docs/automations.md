# Automations

Simple rules that react to events without writing an extension: **when** an
event happens, **if** a condition holds, **then** do up to five actions. Rules
belong to a project and are managed through the REST API (see "Automations" in
`docs/api.md`) and through MCP tools (`docs/mcp.md`). Each rule is stored as a
[workflow](workflows.md#read-and-written-as-rules), so it is also listed, edited
and switched on the project's Workflows page, which shows the firing log; the
old address `/p/<key>/automations` leads there. The dry run
`POST /projects/{key}/automations/test` shows what a rule would do without
doing it.

## The upgrade from separate rules

Upgrading turns every rule into a workflow with the same on/off state, in one
transaction. Events the rules had not yet handled are handled once, in their
order, by these workflows. Nothing else starts: a new workflow does not look
back at earlier events. A rule which was on but could not act (for example its
column or agent is gone) is switched off, and the workflow says why; fix it and
turn it on again. Loop marks and the count of firings per minute carry over.

A rule:

```json
{
  "name": "note when done",
  "trigger": {"event": "issue.moved"},
  "condition": {"all": [
    {"field": "to_state_type", "op": "eq", "value": "completed"},
    {"field": "from_state_type", "op": "ne", "value": "completed"}
  ]},
  "actions": [
    {"kind": "comment", "text": "{issue} is done (moved by {actor})"}
  ]
}
```

## Triggers

`issue.created`, `issue.updated`, `issue.moved`, `issue.archived`,
`issue.unarchived`, `issue.removal_requested`, `comment.created`, `link.added`,
`link.removed`, the run events `run.finished` and `run.limit_hit`, and
`initiative.completed`. A rule looks at events of its own project only. Events about automations themselves never trigger a rule, and
neither does the comment an [agent workflow](workflows.md#limits) writes about a
limit or a refused link. For a run event the issue fields below describe the
issue the run works on, so the actions apply to that issue.

`initiative.completed` (see `docs/api.md`) has no card of its own: the issue
fields below are false for it, and its `payload.title`, `payload.marked` and
`payload.cards` can be compared instead. Its rules make a card with
`create_card`, and every action that needs a card (`move`, `assign`,
`add_label`, `remove_label`, `comment`, `start_agent`) must come after it and
acts on the new card. A rule that has such an action before its card, more than
one `create_card`, or a `create_card` on any other trigger is refused when it is
saved.

## Conditions

```
condition := {}                                  always true (also: no condition)
           | {"all": [condition, ...]}           at most 10 entries
           | {"any": [condition, ...]}
           | {"not": condition}
           | {"field": F, "op": OP, "value": V}
OP        := "eq" | "ne" | "in" | "contains"
```

At most 30 parts and 4 levels. `in` takes a list of at most 20 plain values.
`contains` is membership for list fields (`labels`) and a case-insensitive
substring test for text. Values are numbers, text up to 200 characters, `true`,
`false` or `null`. There is no scripting.

| field | meaning |
|-------|---------|
| `column_id`, `state_type` | the issue's column now, and its state type |
| `from_column_id`, `to_column_id`, `from_state_type`, `to_state_type` | the move (`issue.moved` only) |
| `assignee_id` | a user id, `null` when unassigned |
| `type_id`, `priority` (`null` when none), `title`, `labels` (list of ids) | the issue now |
| `actor_id` | the user who caused the event |
| `in_open_cycle` | `true` while the issue is in its project's open cycle, whatever the project's cycle setting |
| `run_agent`, `run_agent_id`, `run_outcome` | the run of a `run.*` event: the agent's name and registry id, and the run's outcome (`success`, `failed`, `interrupted`, `canceled`, `stopped_by_budget`, `needs_person` or `limit_reached`). The older word `succeeded` is accepted for `success`; `canceled` no longer includes budget stops and usage limits, which have their own names |
| `payload.<name>[.<name>...]` | a field of the event's payload, up to 5 names (see the event payloads in `docs/api.md`) |

The issue fields are read when the rule is evaluated, not when the event
happened. A field that does not exist for the event (`to_column_id` on a
comment) makes the comparison false whatever the operator, so `ne` does not
match it.

## Actions

| kind | fields |
|------|--------|
| `move` | `column_id` |
| `assign` | `assignee_id` (a user id, or `null` to unassign) |
| `add_label`, `remove_label` | `label_id` |
| `comment` | `text`, 1-2000 characters; `{issue}`, `{title}`, `{initiative}`, `{actor}` and `{rule}` are replaced |
| `start_agent` | `agent` (the agent's name), `context` (optional context name) |
| `create_card` | `initiative.completed` only: `title` (the same words are replaced), `column_id`, `type_id` (needed when the project has several types), `in_initiative` (default `true`: the card joins the initiative) |

`start_agent` starts the agent on the issue of the event through the same path
an assignment uses: the agent must be enabled and registered for the rule's
project (checked when the rule is saved and again when it fires), it respects
the agent's concurrency, the server's run limit and the queue (a run that has to
wait is queued), the agent's budgets, and the context: the named one (made when
it does not exist), else the agent's own context rules. The run is recorded as
started by the user `automation`. If the issue already has an active run, or the
queue is full, the firing is `refused` and nothing stays applied. The same
event never starts the same agent twice. The process starts after the firing has
committed. A rule on `run.finished` or `run.limit_hit` that starts an agent
needs a condition (for example on `run_agent` or `run_outcome`).

`create_card` makes the card as the user `automation`, in the named column;
the actions after it work on that card, so `start_agent` after it starts the
agent on the new card. A card that joins the initiative reopens it. When the
initiative completes again while a card a rule made is in it (open or done),
that completion counts as caused by the rule, so the rule does not fire on it
again and the firing is logged as `refused` (loop). Use `in_initiative: false`
for a card that should not keep the initiative open.

Actions run in order, as the user `automation` (role agent), on the issue of
the event, inside the rule's own project. That is an agent's authority: moving a
card into a completed column is held to the project's completion policy and to
human confirmation exactly as an agent's move is. If an action is refused or
fails, none of the rule's actions stays applied and the firing is logged as
`refused` (a policy or a limit said no) or `failed` (for example the column was
deleted). The engine carries on with the next event.

Comment text is stored as an ordinary comment and escaped when shown. A comment
that mentions an agent starts it like any other mention. Assigning an issue to
an agent that starts on assignment starts a run in the usual way.

## Exactly once

Rules run in the workflow engine. A firing, its
effects and the events they write are one transaction, and a
rule has at most one firing per event, so a crash or a repeated delivery never
fires a rule twice. Killing the server mid-way leaves nothing of the firing;
after the restart the rule fires once.

## Turning rules on and off

A rule that is off never fires. Turning it on (or creating it) starts it from
the current end of the event log: events that happened before are not replayed.

## Loops

* Events written while a rule's actions apply are marked with the rules that
  caused them and how many firings deep they are. A rule never fires on an
  event whose chain already contains it (`refused`, reason starting `loop:`).
* A chain is at most 5 firings deep (`refused`).
* A rule fires at most 30 times a minute; more are `refused`, and one
  `automation.rate_limited` event is written per minute at most. Nothing is
  turned off.
* A rule that has no condition and has an action that writes the event kind it
  triggers on is refused when saved.
* A run a rule started carries the rule chain with it. A run ends long after the
  firing, but its `run.finished` still belongs to the chain, so a rule that
  restarts an agent when its run ends is stopped the second time round.

The depth and the per-minute limit are settings of the server:
`--automation-max-depth <n>` / `AURORA_AUTOMATION_MAX_DEPTH` (1 to 20, default 5)
and `--automation-per-minute <n>` / `AURORA_AUTOMATION_PER_MINUTE` (1 to 1000,
default 30). They apply to every project.

## Who may manage rules

Owners and members. A registered agent may when its registry entry has
`manage_automations` (default off; only the owner sets it) and the project is on
its list of allowed projects; otherwise it gets `403`, and it is the same for an
agent that is disabled. An extension needs the `automations.manage` permission.

## The firing log

Every time a rule's condition holds, a firing is logged with the outcome, a
reason, the event that triggered it, the actions applied and the chain depth.
`GET /projects/{key}/automation-firings` lists them. The log is audit history:
it survives deleting the rule, is never pruned by retention, and is part of
backups. The project's [Workflows](workflows.md#the-pages) page shows the same log.
A condition that does not hold logs nothing. `automation.fired` and
`automation.refused` events are written with each entry.

## Events

Firings write `automation.fired`, `.refused` and `.rate_limited`. Creating,
changing, switching and deleting a rule writes the `workflow.*` events of its
workflow (the upgrade writes one `automation.disabled` for each rule it takes
over). None of the `automation.*` events are delivered to extensions.
