# Automations

Simple rules that react to events without writing an extension: **when** an
event happens, **if** a condition holds, **then** do up to five actions. Rules
belong to a project and are managed through the REST API (see "Automations" in
`docs/api.md`).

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
`issue.unarchived`, `comment.created`, `link.added`, `link.removed`. A rule
looks at events of its own project only. Events about automations themselves
never trigger a rule.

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
| `comment` | `text`, 1-2000 characters; `{issue}`, `{title}`, `{actor}` and `{rule}` are replaced |

Actions run in order, as the user `automation` (role agent), on the issue of
the event, inside the rule's own project. That is an agent's authority: moving a
card into a completed column is held to the project's completion policy and to
human confirmation exactly as an agent's move is. If an action is refused or
fails, none of the rule's actions stays applied and the firing is logged as
`refused` (a policy or a limit said no) or `failed` (for example the column was
deleted). The consumer carries on with the next event.

Comment text is stored as an ordinary comment and escaped when shown. A comment
that mentions an agent starts it like any other mention. Assigning an issue to
an agent that starts on assignment starts a run in the usual way.

## Exactly once

The server runs one internal consumer (cursor `automations`). A firing, its
effects, the events they write and the cursor move are one transaction, and a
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

The depth and rate limits are fixed at these defaults in this version.

## The firing log

Every time a rule's condition holds, a firing is logged with the outcome, a
reason, the event that triggered it, the actions applied and the chain depth.
`GET /projects/{key}/automation-firings` lists them. The log is audit history:
it survives deleting the rule, is never pruned by retention, and is part of
backups. A condition that does not hold logs nothing. `automation.fired` and
`automation.refused` events are written with each entry.

## Events

`automation.created`, `.updated`, `.enabled`, `.disabled`, `.deleted`,
`.fired`, `.refused` and `.rate_limited`. They are not delivered to extensions.
