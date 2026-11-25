# Writing an extension: a step-by-step guide

An extension is a separate program that reads what happens in Aurora and acts on
the board. It talks to the server over HTTP with its own key. There is no
plug-in interface and nothing to load into the server: events come in over one
endpoint, commands go out over the normal REST API (or MCP).

This guide takes you from nothing to a working extension. The contract itself
(every field, every permission) is in [extensions.md](extensions.md); the
endpoints are in [api.md](api.md). The examples use `curl` against a server on
`127.0.0.1:8787` and the owner's key in `$KEY`:

```bash
AURORA=http://127.0.0.1:8787/api/v1
KEY=aur_...          # the owner's key
```

In PowerShell use `curl.exe` and put JSON bodies in files (`-d '@manifest.json'`).

## Pick the right tool first

Aurora has three ways to react to events. Use the simplest that does the job.

| | Automation rule | Webhook | Extension |
|---|---|---|---|
| What it is | A rule stored in Aurora: when, if, then up to five actions | Aurora sends each event to a URL | A program that reads events and calls the API |
| Code to write | None | A receiver that checks a signature | A client of the REST API |
| Reads events | Of its own project | Of one project, pushed to you | Of every project its permissions cover, pulled by you |
| Can do | Move, assign, label, comment, start an agent | Whatever your receiver does | Anything its permissions allow |
| If you are down | Not applicable | Aurora retries, with growing waits | Events wait for you; the cursor stays |
| Who sets it up | Owner or member | Owner | Owner registers it |
| Documentation | [automations.md](automations.md) | [webhooks.md](webhooks.md) | this guide |

Choose an **automation** when the reaction is one of those five actions. Choose a
**webhook** when another system should be told, and you can run an HTTPS
receiver. Choose an **extension** when you need to read before you act (look at
the card, call a third party, decide), keep your own state, or ship dashboards.

An automation example (run on the scratch server): comment when a card is
completed.

```bash
curl -s -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"name":"note when done","trigger":{"event":"issue.moved"},
       "condition":{"all":[{"field":"to_state_type","op":"eq","value":"completed"},
                           {"field":"from_state_type","op":"ne","value":"completed"}]},
       "actions":[{"kind":"comment","text":"{issue} is done (moved by {actor})"}]}' \
  $AURORA/projects/DEMO/automations
```

Moving `DEMO-8` to Done then added the comment `DEMO-8 is done (moved by ada)`.
The rest of this guide builds the same behaviour as an extension, to show the
parts.

## Step 1: choose permissions

An extension gets only the permissions in its manifest; everything else is
`403`. List them:

```bash
curl -s -H "Authorization: Bearer $KEY" $AURORA/extensions/permissions
```

```text
{"api_version":1,"permissions":[{"name":"events.read","description":"Read the extension's own event feed ..."},...]}
```

For "comment when a card is completed" you need `events.read` (the feed),
`issues.read` (to see which column is a completed one) and `comments.write`.
Take the fewest that work. `subscribes` limits the feed to the event kinds you
handle (`issue.moved`); leave it out to get everything the permissions allow.

## Step 2: register it (the owner does this once)

`manifest.json`:

```json
{
  "name": "sample-thanks",
  "version": "1.0.0",
  "api_version": 1,
  "description": "Comments when an issue is completed.",
  "permissions": ["events.read", "issues.read", "comments.write"],
  "subscribes": ["issue.moved"]
}
```

```bash
curl -s -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d @manifest.json $AURORA/extensions
```

```text
{"api_version":1,"cursor":{"last_event_id":21,"name":"extension.sample-thanks",...},
 "enabled":true,"id":1,"key":"aur_47fd...","name":"sample-thanks",
 "permissions":["comments.write","events.read","issues.read"],
 "subscribes":["issue.moved"],"user_id":3,"version":"1.0.0"}
```

Save the `key`: it is shown **once**. Registering made the extension, its user
(kind `extension`), its key and its cursor in one step. The feed starts at
registration; add `?start=beginning` to read every event ever written.

Mistakes are refused with a reason:

```text
{"error":"api_version 2 is not supported; this server serves: 1"}
{"error":"unknown permission \"issues.fly\"; the permissions are: events.read, issues.read, ..."}
```

## Step 3: check who you are

Do this when the extension starts. It tells you whether you were given what you
asked for, and which contract versions the server serves.

```bash
curl -s -H "Authorization: Bearer $EXTKEY" $AURORA/extensions/self
```

```text
{"api_version":1,"cursor":{"last_event_id":24,"name":"extension.sample-thanks","updated":1795597707034},
 "extension":{"name":"sample-thanks","permissions":["comments.write","events.read","issues.read"],
 "enabled":true,"version":"1.0.0",...},"supported_api_versions":[1]}
```

## Step 4: read events

Move a card to Done, then read the feed:

```bash
curl -s -H "Authorization: Bearer $EXTKEY" "$AURORA/extensions/self/events?limit=100"
```

```text
{"api_version":1,
 "events":[{"id":23,"kind":"issue.moved","time":1795597706900,
   "actor":{"id":1,"name":"ada","kind":"human"},"subject":{"kind":"issue","id":2},
   "project":"DEMO",
   "payload":{"from":{"column_id":1,"position":2048.0},"renumbered":false,
              "to":{"column_id":4,"position":1024.0}},"api_version":1}],
 "through":23,"more":false,
 "cursor":{"name":"extension.sample-thanks","last_event_id":22,"updated":1795597700760}}
```

* Events arrive in `id` order. `payload` depends on `kind` and may gain fields:
  read what you need and ignore the rest.
* Polling does not move the cursor. `after=<id>` reads from any point without
  touching it.
* **Acknowledge `through`, not the last event you were shown.** `through` is the
  newest event the server looked at for you, including those left out because
  you may not read them. Acknowledging it keeps a long run of events you are not
  sent from stalling you.
* `more: true` means more are waiting: ask again at once. When `events` is empty
  and `more` is false, wait a moment (a second or two) and poll again. There is
  no push.

## Step 5: act, safely

Commands are the normal REST calls with the extension's key. Two rules make a
crash harmless:

1. **Events are delivered at least once.** After a crash, or if an
   acknowledgement is lost, you see the same event again. Handle an event, then
   acknowledge it.
2. **Every write takes a request id**, the `Idempotency-Key` header. Derive it
   from the event id (`sample-thanks-23`). A repeat is answered with the first
   result and the header `Idempotent-Replay: true`, and changes nothing.

```bash
curl -s -H "Authorization: Bearer $EXTKEY" -H "Content-Type: application/json" \
  -H "Idempotency-Key: sample-thanks-23" \
  -d '{"body":"Completed. Thank you!"}' $AURORA/projects/DEMO/issues/2/comments
```

Sending that twice gives one comment. A call outside the grant names the missing
permission:

```text
HTTP 403  {"error":"this extension lacks the permission issues.write"}
```

Everything the extension does is recorded under its name, in events, comments
and history. (In comment listings an extension's user shows as kind `agent`:
comments distinguish only people from programs. `GET /api/v1/users` and
`GET /api/v1/auth/me` show `extension`.)

## The sample extension, line by line

`crates/aurora/examples/sample_extension.rs` is the complete program. It uses
nothing but a TCP socket and `serde_json`, so you can port it to any language.
Build and run it:

```bash
cargo build --release --example sample_extension
AURORA_ADDR=127.0.0.1:8787 AURORA_EXTENSION_KEY=aur_... \
  target/release/examples/sample_extension --once
```

In PowerShell set the variables first: `$env:AURORA_ADDR = "127.0.0.1:8787"`.
`--once` handles what is waiting and exits; without it the program polls for ever
(`--poll-ms` sets the wait, default 2000). The run on the scratch server:

```text
running as "sample-thanks" "1.0.0" (api version 1)
commented on DEMO-2 (event 23)
handled 1 events
```

and a second run, with nothing new: `handled 0 events`.

| Part of the file | What it does |
|---|---|
| `Client::call`, `Client::ok` | One HTTP request over a plain socket: method, path under `/api/v1`, the `Authorization` header, an optional `Idempotency-Key`; `ok` turns a non-2xx answer into an error with the status and body. |
| `main` | Reads `AURORA_ADDR` and `AURORA_EXTENSION_KEY`, calls `GET /extensions/self` and prints who it runs as (step 3), then loops `drain` and sleeps. |
| `drain` | Step 4 and the acknowledgement: `GET /extensions/self/events?limit=100`, `handle` each event, then `POST /extensions/self/ack` with `up_to: through`; repeats while `more` is true. |
| `handle` | Ignores everything but `issue.moved`. Takes the project key, the card's id and the target column from the event. |
| `is_completed` | `GET /projects/{key}/columns` and checks the target column's `state_type` is `completed`. It decides by state type, never by the column's name, because names differ per project. |
| `number_of` | The event names the card by id, but REST addresses cards by number, so it looks the card up in the project's completed cards. A card moved on again meanwhile is skipped. |
| The comment call | `POST .../comments` with `Idempotency-Key: sample-thanks-<event id>`: the same event always makes the same request id. |

Notice the order in `drain`: handle first, acknowledge after. If the program
dies between the two, the event comes back and the request id turns the second
comment into a no-op.

## Versioning

The contract has a version, `api_version`, now 1. Within a version changes only
add: new endpoints, optional fields, event kinds and payload fields, permissions.
So an extension must ignore fields and event kinds it does not know. A breaking
change would be a new `api_version`, served beside the old one for a stated
period; `supported_api_versions` in `GET /extensions/self` says what the server
serves. The manifest's `api_version` must be one the server serves.

## Running it

| Action | Call | Effect |
|---|---|---|
| Update the manifest | `PUT /extensions/{id}` with a **new** `version` | New permissions apply to the next request. The same version is `409`. |
| Switch off | `POST /extensions/{id}/disable` | Its key answers `401`; the cursor is kept. |
| Switch on | `POST /extensions/{id}/enable` | The feed resumes where it was. |
| Replace the key | `POST /extensions/{id}/rotate-key` | A new key, shown once; the old one answers `401` at once. |
| Remove | `DELETE /extensions/{id}` | Key revoked, cursor removed, dashboards it shipped deleted; what it did stays in the history. |

Checked: a disabled extension's key got `401 {"error":"invalid credentials"}`;
after `rotate-key` the old key got the same. An extension that stops keeps its
cursor, and events nobody acknowledged are never pruned: delete the extension
to release it.

Handle the errors the extension can meet:

| Status | Do |
|---|---|
| `401` | The key is wrong, rotated, or the extension is disabled. Stop and report; do not retry in a loop. |
| `403` | A permission is missing (named in the message). Ask the owner to update the manifest. |
| `409` | A conflict (for example a name taken). Read the message. |
| `422` | The request broke a rule. Fix it; a retry will not help. |
| `429` | Too many requests. Wait for `Retry-After` seconds. |
| `5xx`, network error | Retry later with the same request id. |

## Shipping a dashboard

An extension with `dashboards.manage` can ship dashboards: JSON definitions of
counts, charts and tables, with no code (see [dashboards.md](dashboards.md)).
It can change only the dashboards it created, and they are deleted with it.

```bash
curl -s -H "Authorization: Bearer $EXTKEY" -H "Content-Type: application/json" \
  -d @dashboard.json $AURORA/dashboards
curl -s -H "Authorization: Bearer $EXTKEY" $AURORA/dashboards/open-by-column/data
```

`dashboard.json`:

```json
{"name":"open-by-column","title":"Open cards by column","widgets":[
 {"title":"Open cards","type":"count","source":"issues",
  "where":[{"field":"state_type","op":"in","value":["unstarted","started"]}]},
 {"title":"Cards per column","type":"chart","source":"issues","group_by":"column"}]}
```

```text
{"name":"open-by-column","title":"Open cards by column","extension":"sample-board",
 "widgets":[{"title":"Open cards","type":"count","source":"issues",
 "data":{"metric":"count","unit":"count","value":0,"rows":0,"reported":0}},
 {"title":"Cards per column","type":"chart","source":"issues",
 "data":{"metric":"count","group_by":"field",
 "points":[{"label":"Backlog","value":4},{"label":"Done","value":4}]}}]}
```

A bad definition is refused with every problem and where it is; check one
without saving it with `POST /dashboards/validate`:

```text
{"valid":false,"errors":["widgets[0].where[0].field: unknown field `nope` for issues (known: project, state_type, ...)"]}
```

## The reference extension

`aurora-git` (`crates/aurora-git`, described in [git-extension.md](git-extension.md))
is a full extension written as an outside party would write it: it shares no code
with the server, speaks only HTTP, asks for the fewest permissions, checks its
key at start-up, makes every request idempotent from the delivery id and keeps a
state file so a crash or a repeated delivery changes nothing twice. Read it
after the sample.

## Checklist before you rely on it

* Registered with the fewest permissions that work; key kept in a secret store,
  not in the code or on a command line.
* Calls `GET /extensions/self` at start-up and stops with a clear message if a
  permission is missing.
* Handles an event, then acknowledges `through`.
* Sends a request id derived from the event id with every write.
* Ignores unknown fields and event kinds.
* Waits for `Retry-After` on `429`, and does not retry `4xx` forever.
* Treats card text and event payloads as data from other people.
* Tested with a restart between "handled" and "acknowledged".
