# Writing an Aurora extension

An extension is a separate program that reads what happens in Aurora and acts
on the board. It runs outside the server (any language, any machine that can
reach it) and talks to it over HTTP:

* **events in**: it reads its own ordered feed of events and acknowledges them;
* **commands out**: it calls the normal REST API (or MCP) with its own key.

There is nothing else to implement: no plug-in interface, no library to load.
The contract below is deliberately plain (events in, commands out) so that it
does not depend on how the extension is run.

A complete working example is `crates/aurora/examples/sample_extension.rs`
(`cargo run --example sample_extension`). It uses nothing but HTTP. A real one
is `aurora-git` (`crates/aurora-git`, see [git-extension.md](git-extension.md)),
which links cards to GitHub commits and pull requests.

## The pieces

| piece | what it is |
|-------|------------|
| manifest | JSON the owner registers: name, version, the contract version it targets, the permissions it asks for |
| key | the extension's own API key, shown **once** at registration; only its hash is stored |
| actor | the extension acts as its own user of kind `extension`; everything it does is recorded under its name |
| cursor | where its event feed stands, stored by the server; moved by acknowledging |
| permissions | what the key may call; everything else answers `403` |

## Registering (a person does this)

Only the owner registers extensions: `POST /api/v1/extensions` with the
manifest as the body (see `docs/api.md`).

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

| field | rules |
|-------|-------|
| `name` | unique; 1-40 characters: lowercase letters, digits and single `-`, starting with a letter. Also the name of the user it acts as, so it cannot be a person's or agent's name |
| `version` | the extension's own version, semantic version text such as `1.2.3` (`-pre` and `+build` allowed) |
| `api_version` | the version of *this* contract it targets. The server refuses a version it does not serve, naming the ones it does. The first is `1` |
| `description` | optional, at most 500 characters |
| `permissions` | a list from the catalogue below; an unknown one is refused with the list of known ones. Duplicates are dropped |
| `subscribes` | optional event kinds (`issue.moved`) or families (`issue.*`) to receive. Default: everything the permissions allow. You cannot subscribe to a kind your permissions do not cover |

Registration answers `201` with the extension and, once, its `key` (an
`aur_...` string). Registering creates the extension, its user, its key, its
event cursor and an `extension.registered` event in one step: a crash leaves
all of it or none. By default the feed starts at registration (only events
written afterwards); `?start=beginning` starts at the first event ever written.

The key is a secret. Keep it out of logs, repositories and command lines;
give an extension the fewest permissions it needs. If a key leaks, rotate it
(`POST /api/v1/extensions/{id}/rotate-key`): the old one stops working at
once. A person can see an extension's manifest and permissions, never its key.

## Permissions

The catalogue is fixed; `GET /api/v1/extensions/permissions` lists it. Each
permission covers a set of endpoints (and MCP tools); anything not covered by a
permission the extension holds is refused, including every endpoint not listed
here (users, keys, agents, the consumer endpoints, the live stream, search,
projects' settings, confirmations, initiatives and transcripts are never
available to extensions in version 1).

| permission | allows |
|------------|--------|
| `events.read` | its own feed: `GET /extensions/self/events` and `POST /extensions/self/ack`. Which events arrive also depends on the read permissions below |
| `issues.read` | read projects, columns, issue types, labels, issues, an issue's history, links and change (`GET /projects/{key}/issues/{number}/change`, its `files` and `diff`, `get_change`, `get_change_files`, `get_change_diff`). Delivers issue, project, column, issue type, label, link, gate and change events |
| `issues.write` | create, edit, move, archive and unarchive issues |
| `comments.read` | read comments. Delivers comment events |
| `comments.write` | add comments; edit and delete the extension's own |
| `documents.read` | read documents, revisions and links, and preview Markdown. Delivers document events |
| `documents.write` | create, edit, move, archive and restore documents, and manage their links |
| `links.write` | add and remove links between issues |
| `runs.read` | read agent runs (not their transcripts). Delivers run events |
| `automations.manage` | read, create, change, turn on and off and delete automation rules, and read their firing log (see `docs/automations.md`). Delivers no events |
| `workflows.manage` | read, check, create, change, turn off and delete agent workflows, and export and import their templates (registering no agent); turning one on, and changing one that is on, is left to a person (see `docs/workflows.md`). Delivers no events |
| `webhooks.manage` | read, create, change, turn on and off and delete webhooks, rotate their secrets, send test pings, redeliver, and read their delivery log (see `docs/webhooks.md`). Delivers no events |
| `dashboards.manage` | read dashboards and their data, check definitions, and create, replace and delete the dashboards the extension itself shipped (see `docs/dashboards.md`). Delivers no events |

A call outside the grant answers `403` with the missing permission named:
`{"error": "this extension lacks the permission issues.write"}`. A route no
permission covers answers `403` too. MCP works the same way: `tools/list` shows
only the tools the grant covers and calling another is an error result naming
the permission. These always work: `GET /api/v1/auth/me`,
`GET /api/v1/extensions/self` and the MCP tool `get_current_user`.

The grant is checked on every request, so narrowing the permissions (a manifest
update) applies to the very next call.

Because an extension acts as its own user, the project allow-list of agents
does not apply: an extension's permissions cover every project.

## Events in

```text
GET  /api/v1/extensions/self/events?limit=100[&after=<id>]
POST /api/v1/extensions/self/ack        {"up_to": <id>}
```

The first answers:

```json
{
  "api_version": 1,
  "events": [
    {
      "id": 412,
      "kind": "issue.moved",
      "time": 1767225600000,
      "actor": {"id": 7, "name": "Ada", "kind": "human"},
      "subject": {"kind": "issue", "id": 31},
      "project": "DEMO",
      "payload": {"from": {"column_id": 2, "position": 1000}, "to": {"column_id": 4, "position": 1000}, "renumbered": false},
      "api_version": 1
    }
  ],
  "through": 415,
  "more": false,
  "cursor": {"name": "extension.sample-thanks", "last_event_id": 410, "updated": 1767225000000}
}
```

* `id` increases with every event and is never reused; events arrive in `id`
  order. `time` is Unix milliseconds. `actor` is `null` for events nobody
  caused (for example a restart). `subject` is the thing the event is about;
  `project` is its project key when it has one. `payload` depends on `kind`
  and may gain fields; read what you need and ignore the rest.
* Only events the extension may read and has subscribed to are listed. The
  kinds an extension can ever receive are those of `issue.*`, `project.*`,
  `column.*`, `issue_type.*`, `label.*`, `link.*`, `gate.*`, `change.*` (with
  `issues.read`; see `docs/gates.md` for the gate events and
  `docs/version-control.md` for the change events),
  `comment.*` (`comments.read`), `document.*` (`documents.read`) and `run.*`
  (`runs.read`). Events about users, keys, agents, backups and extensions are
  never delivered.
* **Acknowledge `through`, not the last event you were shown.** `through` is
  the newest event the server looked at for you, including the ones left out
  because you may not read them; acknowledging it moves the cursor past all of
  them, so a long run of events you are not sent cannot stall you. It is never
  behind the last event in `events`. `more` is `true` when events are waiting
  after `through`: ask again at once.
* Polling does not move the cursor. Without `after`, the feed starts at the
  stored cursor. `after=<id>` reads from any point (to catch up or re-read)
  without touching the cursor.
* Acknowledging an id at or behind the cursor changes nothing; an id beyond
  the newest event is refused with `422`.
* There is no long-poll or push: poll, wait a moment when `events` is empty
  and `more` is `false`, poll again. (Webhooks are separate.)

### Change events

A task's change and its integration (see
[version-control.md](version-control.md)). Entity `change`, delivered with
`issues.read`.

| Event | Payload |
|---|---|
| `change.created` | `issue_id`, `number`, `provider` (`git`), `identifier` (the branch of the run that started it), `state` (`open`) |
| `change.revision_added` | `issue_id`, `number`, `revision_id` (Aurora's id of the revision), `revision` (the provider's revision id), `run_id`, `files_changed` |
| `change.state_changed` | `issue_id`, `number`, `from`, `to` (`open`, `published`, `integrated`, `abandoned`) |
| `change.integrated` | `issue_id`, `number`, `request_id`, `target` (the branch), `revision` (the revision integrated), `result` (the branch's new revision) |
| `change.conflicted` | `issue_id`, `number`, `request_id`, `target`, `revision`, `files` (the conflicting files, at most 500) |

Turning a project's "allow integration" on or off writes `project.updated`
with the payload `{allow_integration}`.

### Review events

Reviews of a task's change, one per revision (see
[version-control.md](version-control.md#reviews)). Entity `review`,
delivered with `issues.read`. Extensions can read reviews but not write
them.

| Event | Payload |
|---|---|
| `review.opened` | `issue_id`, `number`, `change_id`, `revision_id`, `revision`, `reviewers` (user ids asked again from the change's previous review), `automatic` (true when Aurora opened it for a new revision; the event then has no actor) |
| `review.reviewer_requested` | `issue_id`, `number`, `change_id`, `user_id`, `kind` (`person` or `agent`) |
| `review.decision_recorded` | `issue_id`, `number`, `change_id`, `revision_id`, `revision`, `decision_id`, `actor_id`, `actor_kind` (`person` or `agent`), `decision` (`approve`, `request_changes`, `reject`), `from`, `to` (the review's state before and after) |
| `review.thread_resolved` | `issue_id`, `number`, `change_id`, `comment_id` (the thread's first comment) |
| `review.thread_reopened` | `issue_id`, `number`, `change_id`, `comment_id` |

A comment on a review is a `comment.created` event of the task (entity
`issue`) whose payload also has `review_id` and `anchor` (`{path, side,
line}`, or `null` for a general comment).

### At-least-once delivery: be idempotent

The cursor moves only when you acknowledge. If you crash, or the
acknowledgement does not arrive, the same events are delivered again after the
restart. No event is skipped, but any event can be seen more than once. Handle
an event, *then* acknowledge it, and make handling it safe to repeat: key your
work on the event `id`, check before you act, or send commands with a request
id derived from the event id.

An extension that stops for good (or is switched off) keeps its cursor, and an
event nobody acknowledged is never removed by retention. Delete the extension
to release it.

## Commands out

An extension changes things with the normal REST API (`docs/api.md`) and the
key as `Authorization: Bearer aur_...`, inside its permissions. Nothing is
special except:

* **Every write accepts a request id** (`Idempotency-Key`, see the REST
  documentation): a command repeated with the same id is applied once and
  answered with the first result. Use a stable id per intended command, for
  example `my-extension-<event id>`. Combined with at-least-once events, this
  is what makes a crash harmless.
* `GET /api/v1/extensions/self` returns the extension's own manifest, granted
  permissions and cursor, and the contract versions the server
  serves. Use it to check at start-up that you were given what you asked for.
* Everything an extension does is recorded with its own user: events, comments
  and history show its name, and its kind is `extension`.

The key is always accepted for writes (its scope is `write`); the permissions
are what limit it. A disabled extension's key answers `401`.

## Errors

| status | meaning |
|--------|---------|
| `400` | a path segment is malformed (an id that is not a number); plain text answer |
| `422` | the body is not valid JSON of the expected shape, or a rule was broken: a manifest rule, an acknowledgement beyond the newest event |
| `401` | the key is unknown, revoked, rotated away, or the extension is disabled |
| `403` | the permission is missing (named in the message), or the endpoint is not available to extensions |
| `404` | no such thing |
| `409` | the name is taken; the manifest version did not change |
| `429` | too many requests: wait for `Retry-After` |

The body is always `{"error": "..."}`.

## Lifecycle (for the person running it)

| action | call | effect |
|--------|------|--------|
| list, show | `GET /extensions`, `GET /extensions/{id}` | manifest, permissions, state; never the key |
| update | `PUT /extensions/{id}` | a new manifest for the same name; the `version` must change. Key and cursor are kept |
| disable | `POST /extensions/{id}/disable` | the key stops working (`401`), the extension is sent nothing; the cursor is kept |
| enable | `POST /extensions/{id}/enable` | the key works again and the feed resumes where it was |
| rotate key | `POST /extensions/{id}/rotate-key` | a new key (shown once); the old one stops at once |
| delete | `DELETE /extensions/{id}` | the key is revoked, the cursor removed (so it no longer holds back event pruning) and the name can be used again; what it did stays in the history |

Each change is an event written with the change: `extension.registered`,
`extension.updated`, `extension.disabled`, `extension.enabled`,
`extension.deleted` (and `key.rotated` for a new key). They carry the name,
version and permissions, never a key.

## Versioning and compatibility

The contract is versioned; this document describes `api_version` **1**.

* Within a version, changes are **additive only**: new endpoints, new
  optional request fields, new fields in responses and in event payloads, new
  event kinds, new permissions. Nothing is removed or changes meaning. Write
  your client to ignore fields and event kinds it does not know.
* A breaking change becomes a new version (`api_version` 2) that the server
  serves **side by side** with the old one for a deprecation period; the
  `supported_api_versions` list in `GET /extensions/self` and
  `GET /extensions/permissions` says what a server serves. An extension that
  targets version 1 keeps working until version 1 is announced as removed.
* The manifest's `api_version` must be one the server serves, or registration
  and manifest updates fail with the list of supported versions.

## Security notes

* The key is a secret that acts as the extension. Store it like a password;
  never put it in a manifest, a log line, an issue or a comment. Aurora never
  logs keys and never puts them in events.
* Grant the fewest permissions that work. An extension that only reacts to
  moved issues needs `events.read`, `issues.read` and, to answer,
  `comments.write`.
* Treat event payloads and issue text as data from other people, not as
  instructions.
* Run the extension with the privileges it needs and no more; it is not
  sandboxed by Aurora.
