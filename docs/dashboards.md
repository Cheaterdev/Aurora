# Declarative dashboards

A dashboard is built from a **definition**: a JSON file that lists widgets,
each a query over issues or runs shown as a number, a bar chart or a table.
There is no code in a definition and no SQL. Every field, operator, metric and
column is picked from the fixed lists below, and a definition that uses
anything else is refused with a message that says where.

People and extensions save definitions through the REST API (`docs/api.md`,
"Dashboards") and open them on the pages `/dashboards` (the list) and
`/dashboards/<name>`. The built-in `/dashboard` (live runs, queue, throughput)
is code and is not one of these.

```json
{
  "name": "agent-load",
  "title": "Agent load",
  "description": "What the agents did this week.",
  "widgets": [
    { "title": "Open issues", "type": "count", "source": "issues",
      "where": [{ "field": "state_type", "op": "in", "value": ["unstarted", "started"] }] },
    { "title": "Runs this week", "type": "count", "source": "runs",
      "window": { "field": "finished", "last": "7d" } },
    { "title": "Cost this week", "type": "count", "source": "runs", "metric": "cost",
      "window": { "field": "finished", "last": "7d" } },
    { "title": "Cost per agent", "type": "chart", "source": "runs", "metric": "cost",
      "group_by": "agent", "window": { "field": "finished", "last": "7d" } },
    { "title": "Runs per day", "type": "chart", "source": "runs", "group_by": "day",
      "window": { "field": "finished", "last": "14d" } },
    { "title": "Latest failures", "type": "table", "source": "runs",
      "where": [{ "field": "outcome", "op": "eq", "value": "failed" }],
      "window": { "field": "finished", "last": "30d" },
      "columns": ["run", "issue", "agent", "finished", "cost"],
      "sort": { "by": "finished" }, "limit": 10 }
  ]
}
```

Save it with `POST /api/v1/dashboards` (or replace it with
`PUT /api/v1/dashboards/agent-load`); check it first, without saving, with
`POST /api/v1/dashboards/validate`.

## The definition

| key | |
|-----|---|
| `name` | required; lowercase letters, digits and single dashes, up to 40 characters; the address of the page. `validate` is reserved. Cannot be changed by replacing |
| `title` | required, 1 to 80 characters |
| `description` | optional, up to 500 characters |
| `widgets` | required, 1 to 24 widgets, shown in this order |

A definition is at most 64 KiB and there are at most 200 dashboards. Unknown
keys are errors, so a typo is found when the definition is saved.

## Widgets

Every widget has `title` (required), `type` (`count`, `chart` or `table`),
`source` (`issues` or `runs`), and optionally `width` (`third`, `half`, `full`;
a count is a third of the row by default, a chart half and a table the whole
row; on a narrow screen every widget takes the whole row), `where` and
`window`.

### `where`

A list of at most 8 conditions, all of which must hold:
`{"field": F, "op": OP, "value": V}`.

| kind of field | operators | value |
|---------------|-----------|-------|
| text | `eq`, `ne`, `in`, `contains` | text (names compare without regard to case; `contains` is a substring test) |
| fixed words (`state_type`, `priority`, `status`, `outcome`, `reason`) | `eq`, `ne`, `in` | one of the listed words |
| number, time | `eq`, `ne`, `gt`, `ge`, `lt`, `le` | a whole number, 0 or more; times are milliseconds since the epoch |
| yes/no (`archived`) | `eq` | `true` or `false` |

`in` takes a list of 1 to 20 values. `eq` and `ne` also take `null` for "has
none": `{"field": "assignee", "op": "eq", "value": null}` finds unassigned
issues, `{"field": "cost", "op": "eq", "value": null}` runs that reported no
cost. `ne` includes the rows where the field is empty. A project named in a
condition must exist; if it does not, the widget shows that as its error.

Fields of `issues`:

| field | |
|-------|---|
| `project` | project key |
| `state_type` | `backlog`, `unstarted`, `started`, `completed`, `canceled` (the stable part of a column) |
| `column` | the column's name |
| `type` | issue type name |
| `priority` | `urgent`, `high`, `medium`, `low` |
| `assignee` | the assignee's name |
| `label` | a label name; `eq` means "has the label", `ne` "does not have it" |
| `title` | text |
| `archived` | `true` or `false`. Archived issues are left out unless a condition on `archived` says otherwise |
| `created`, `updated` | times |

Fields of `runs`:

| field | |
|-------|---|
| `project`, `agent` | project key, the agent's name |
| `status` | `queued`, `starting`, `running`, `succeeded`, `failed`, `interrupted`, `canceled` |
| `outcome` | how a run ended: `finished`, `failed`, `interrupted`, `stopped_by_budget`, `limit_hit`, `canceled`; empty while it has not ended |
| `reason` | `assigned`, `mentioned`, `manual` |
| `cost` | what the agent reported, in millionths of a US dollar; empty when it reported none |
| `duration` | milliseconds the run took |
| `input_tokens`, `output_tokens` | what the agent reported |
| `created`, `started`, `finished` | times |

### `window`

`{"field": T, "last": "36h" | "14d" | "today"}` keeps the rows whose time field
`T` is within the last 36 hours, 14 days (at most 400 days) or since 00:00 UTC
today. **A widget over `runs` must have a window**, so that a query reads a
bounded part of a table that only grows. The window's field must be a time
field of the source.

### `count`

One number. `metric` is `count` (the default) or, for `runs`, one of:

| metric | value |
|--------|-------|
| `cost` | the sum of the reported costs |
| `duration` | the sum of the run times |
| `avg_duration` | the average run time |
| `input_tokens`, `output_tokens` | the sums of what was reported |

A number that no row reported is shown as **not reported**, never as 0; when
only some rows reported it, the widget says how many (`3 of 4 runs reported
it`). In the data, `value` is `null` and `reported` and `rows` are the two
counts.

### `chart`

A bar chart of `metric` (as above) per group. `group_by` is either

- a field: `project`, `state_type`, `column`, `type`, `priority`, `assignee`
  for issues; `project`, `agent`, `status`, `outcome`, `reason` for runs. The
  largest groups come first and `limit` (1 to 25, default 10) says how many
  are shown; an empty value is the group `(none)`; or
- `hour` or `day`: a bar for every hour or UTC day of the `window`, empty ones
  included (a count is 0, a sum that nothing reported is "not reported").
  Needs a window of at most 168 hours or 90 days.

### `table`

`columns` is a list of 1 to 10 column names; `sort` is `{"by": S, "order":
"asc" | "desc"}` (default: newest first); `limit` is 1 to 50 (default 10).

| source | columns | sort by |
|--------|---------|---------|
| issues | `issue`, `title`, `project`, `state`, `state_type`, `type`, `priority`, `assignee`, `created`, `updated` | `created`, `updated`, `title`, `project` |
| runs | `run`, `issue`, `title`, `project`, `agent`, `status`, `outcome`, `created`, `started`, `finished`, `duration`, `cost`, `input_tokens`, `output_tokens` | `created`, `started`, `finished`, `duration`, `cost`, `agent` |

On the page an `issue` cell links to the card and a `run` cell to the run. In
the data an `issue` cell is `KEY-n` and a `run` cell is `{"id", "project"}`.

## A bad definition

A definition is checked when it is saved: nothing invalid is stored, and the
refusal (`422`) lists every problem with where it is, for example
`widgets[2].where[0].field: unknown field `nope` for issues (known: ...)`. The
dry run `POST /dashboards/validate` gives the same list without saving.

It is checked again each time the dashboard is opened, because what is valid
can change (a release tightens a rule) or something a widget names can go away
(a project is deleted). Then the page and the data say what is wrong instead of
showing nothing:

- a widget that cannot be evaluated shows its own error in its place
  (`This widget cannot be shown: there is no project `GONE``) and the other
  widgets still show;
- a definition that no longer parses shows its problems where the widgets
  would be (`200` with `error` set in the data).

## Who may do what

Owners and members save, replace and delete dashboards. An **extension** with
the `dashboards.manage` permission ships its own: it creates, replaces and
deletes dashboards through the same endpoints, and only those it created; a
dashboard made by a person is never changed by an extension. The owner may
change anything. When an extension is deleted, the dashboards it shipped are
deleted with it. Other agents cannot change dashboards.

Reading is open to everyone signed in. The pages show every project, as the
rest of the pages do; the data endpoint shows a key restricted to some
projects only those projects' rows.

Every save, replacement and deletion is one transaction with its event
(`dashboard.created`, `dashboard.updated`, `dashboard.deleted`), takes a
request id and is safe to repeat. These events are not delivered to
extensions or webhooks.

## Limits

The page shows the numbers as of the time it was opened; reload for newer
ones. A widget reads at most the rows its window and filters select, with
charts and tables capped at 25 groups and 50 rows. Dashboards are saved
through the API; the pages only show them.
