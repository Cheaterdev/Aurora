# Importing a project

`aurora import` loads one project from an **import bundle**: a single JSON file.
`aurora import-plan` writes such a file from an It's a Plan server.

```text
aurora import <bundle.json> [--db <path>] [--map-users <file.json>] [--dry-run]
                            [--into-existing] [--no-backup] [--backup-dir <path>]
aurora import --verify <bundle.json> [--db <path>]
```

## Reading a project from It's a Plan

`aurora import-plan` reads one project from an It's a Plan server over its REST
API and writes the bundle. It sends only `GET` requests and changes nothing
there.

```text
aurora import-plan --url <base> --token-env <VAR> --project <KEY> --out <bundle.json>
                   [--allow-http] [--import-now <flags of aurora import>]
```

- `--url` is the address of the **API**, which is not always the address of the
  web page: `curl <base>/projects` with the key must answer with JSON. A path
  prefix such as `https://tracker.example.com/api` is kept.
- `--token-env` names the environment variable that holds your API key (create
  one in the account settings there). The key is sent as `x-api-key`, and is not
  stored, logged or printed. If the project's own text contains it, it is
  removed from the bundle.
- `--project` is the project key, or `team.KEY` if several teams use the key.
- Plain `http` is refused for any other machine than this one unless
  `--allow-http` is given.
- The bundle holds the project's whole text: keep it as private as the project.

### The whole procedure

```powershell
# PowerShell. In a POSIX shell: read -rs TRACKER_KEY; export TRACKER_KEY
$secret = Read-Host "API key" -AsSecureString
$env:TRACKER_KEY = [Net.NetworkCredential]::new('', $secret).Password

# 1. Read. The Aurora server may keep running.
aurora import-plan --url <base> --token-env TRACKER_KEY --project <KEY> --out bundle.json

# 2. Stop the Aurora server, then see what an import would do.
aurora import bundle.json --db <path> --map-users users.json --dry-run

# 3. Import (takes a backup first).
aurora import bundle.json --db <path> --map-users users.json

# 4. Compare. Exit code 0: the counts match.
aurora import --verify bundle.json --db <path>
```

Afterwards remove the key from the shell (`Remove-Item Env:TRACKER_KEY`, or
`unset TRACKER_KEY`). Write `users.json` (see below) before the first real import: an object that has
not changed is skipped by later runs, so a mapping added afterwards does not
reach it. The dry run lists every name that still needs one. Leave
`--map-users` out if you want none. Avoid editing the old project while it is
being read, since an issue changed at that moment can be missed. `--import-now`
joins steps 1 and 3 and takes the same flags (`--db`, `--map-users`,
`--dry-run`, ...); the server must then be stopped from the start.

### What the reading reports

- A table of each kind **read** from the server and **written** to the bundle.
  Compare "read" with what the old project shows; `--verify` only compares the
  bundle with Aurora.
- **Not imported**, with counts: project description, column WIP limits, label
  groups, start and due dates, estimates, logged time, cycle memberships,
  delegates, checklists, custom field values, watchers, reactions, initiative
  owners, priorities and start dates, private documents (Aurora would show them
  to everyone), archived documents, attachment files (only name, size and
  address are kept, and images in texts keep pointing at the old server), links
  to other projects, and what is never read (document history and comments,
  initiative comments and files, issue history, roles, saved views, dashboards,
  note boards, automations, webhooks, agents).
- **Changed to fit**: texts longer than Aurora allows are cut and end in
  `[cut by the importer]` (titles in `…`); issues and documents nested deeper
  than eight levels move up; repeated names get a number; a link of another kind
  than `blocks` or `relates` becomes `relates`; an unknown initiative status
  becomes `planned`.

A rate-limit answer (`429` with `Retry-After`) is waited out, up to two minutes
at a time; a large project can therefore take a while, since every issue needs
three requests. Any other failure stops the run, names the request and writes
no bundle. One answer may be at most 16 MiB and all together 256 MiB.

## Running an import

The command works on the data file itself, so stop the server first; it refuses
while a server holds the file. The data file must exist (start Aurora once to
create it).

1. `--dry-run` does the whole import, prints the report and undoes it. (Opening
   the data file still applies pending schema migrations, as a server start
   does.)
2. Without it, a verified backup is taken first (`--no-backup` skips it,
   `--backup-dir` says where) and the project is written in one transaction: if
   anything is refused, nothing is imported and the message names the object.
3. `--verify` compares the issues, links, comments and documents of the bundle
   with the database and lists missing issue numbers. Exit code 0: they match,
   2: they differ, 1: the comparison could not be made.

The report counts the objects of each kind that were created, updated and
skipped, lists the source users without a mapping and the issues left without an
assignee, and lists under "Not imported" everything the bundle holds that Aurora
does not keep.

## Running it again

Aurora remembers which row each bundle object became (table `import_source`, per
project key and `source`), so a second run never creates a second copy.

- Issues, comments, documents and initiatives are updated only when the bundle's
  `updated` time is newer than the one imported last; otherwise they are
  skipped. An update replaces what was changed in Aurora in the meantime.
- Columns, issue types and labels are never changed once imported.
- Links are matched by kind and the two issue numbers. Links, document links,
  comments and documents missing from a newer bundle are not removed.
- An object deleted in Aurora is created again if the bundle still has it and it
  is looked at: always for issues, comments, documents, initiatives, columns,
  types, labels and links between issues. A removed document link returns only
  when its document is updated.

## Keys, existing projects and users

Issues keep their numbers; new issues continue after the highest one.

Each initiative of the bundle becomes a **top card** with its name and text; the
target date and a pause are written into the text, and a text too long for a
card is cut. Its issues become the card's subtasks, unless they already have a
parent or are too deep, and its documents are linked to the card. Top cards are
numbered from 100000, so that they never take the number of an issue the source
creates later. A newer initiative changes the card's title and text, not its
column, which follows the subtasks. The report counts them as `top_card`.

If the
project key exists under another name the import is refused unless
`--into-existing` is given. Importing into an existing project adopts columns,
types and labels of the same name, and is refused when an issue
number is already taken by an issue that did not come from this source.

`--map-users` names a JSON object from source user (name or email, exactly as in
the bundle) to Aurora user name:

```json
{ "Ada Source": "ada", "grace@example.com": "grace" }
```

Users are never created from the bundle, and no passwords or keys are imported.
A comment by an unmapped author is written by the agent user `import` (created on
first use, without a key) and starts with `[imported] <name>:`. An unmapped
assignee is left empty; on an update the current assignee is kept. Documents,
initiatives and issues are recorded as written by `import`.

## Events

The imported objects get the usual events, each with `"origin": "imported"` in
its payload, followed by one `import.finished` event with the counts. The agent
runner, automations and webhooks ignore events so marked; a webhook subscribed
to `import.finished` does receive that one. Extensions that read the event log
see every event and should check the field themselves.

## Bundle format

Times are Unix milliseconds. Every `id` is a text chosen by the source and unique
within its list; `source` and the ids must stay the same from one export to the
next. Unknown fields are refused. Fields marked * are required.

| Object | Fields |
|---|---|
| top level | `format`* (`"aurora-import"`), `version`* (`1`), `source`*, `project`*, `columns`*, `types`*, `labels`, `initiatives`, `issues`, `links`, `comments`, `documents`, `attachments` |
| `project` | `key`*, `name`*, `description` (not kept) |
| `columns[]` (board order) | `id`*, `name`*, `state_type`* (`backlog`, `unstarted`, `started`, `completed`, `canceled`), `wip_limit` (not kept) |
| `types[]` | `id`*, `name`* |
| `labels[]` | `id`*, `name`*, `color` (`#rrggbb`), `group` (not kept) |
| `initiatives[]` | `id`*, `name`*, `description`, `status` (`planned`, `active`, `paused`, `completed`, `canceled`), `target_date` (`YYYY-MM-DD`), `created`*, `updated`* |
| `issues[]` | `id`*, `number`*, `title`*, `description` (markdown), `type`* (type id), `column`* (column id), `labels` (label ids), `assignee` (name or email), `priority` (`urgent`, `high`, `medium`, `low`), `parent` (issue number), `initiative` (id), `created`*, `updated`*, `archived`, and `start_date`, `due_date`, `estimate_points`, `estimate_minutes` (not kept) |
| `links[]` | `kind`* (`blocks`: `from` blocks `to`; `relates`; `duplicates`: `from` is a duplicate of `to`), `from`*, `to`* (issue numbers) |
| `comments[]` | `id`*, `issue`* (number), `author`* (name or email), `body`*, `created`*, `updated`, `reply_to` (comment id) |
| `documents[]` | `id`*, `title`*, `markdown`, `parent` (document id), `created`*, `updated`*, `issues` (numbers), `initiatives` (ids) |
| `attachments[]` | `name`*, `issue` (number), `size` (bytes), `url`. Reported only: no file is downloaded or stored |

Replies nest one level in Aurora: a reply to a reply is moved under the top
comment. A comment longer than Aurora allows is cut; both are listed in the
report. A `blocks` link that would close a cycle is left out and listed. Any
other limit (title or description length, nesting depth, duplicate initiative
name) refuses the whole import.

### Example

```json
{
  "format": "aurora-import",
  "version": 1,
  "source": "old-tracker",
  "project": { "key": "DEMO", "name": "Demo" },
  "columns": [{ "id": "c1", "name": "To do", "state_type": "unstarted" }],
  "types": [{ "id": "t1", "name": "Task" }],
  "issues": [
    { "id": "i1", "number": 7, "title": "First", "type": "t1", "column": "c1",
      "created": 1700000000000, "updated": 1700000000000 }
  ]
}
```
